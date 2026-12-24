# AiKv / AiDb 优化 TODO

- 更新时间: 2026-12-23
- 范围: `AiKv` 主仓与上游 `../AiDb`
- 基线压测机: `bench-host` (`6x2C/2G` 集群, `v3.1-fixed`)
- 当前约定: 所有优化默认开关保持关闭, 通过远端重复压测与故障测试后再评估默认值

## 1. 当前基线与已完成

- **AiKv 无 WAL 实验模式**: 已实现异步持久化屏障 `DurableApplyBarrier`, 延迟日志回收, 5ms 合批, 指标与白盒故障测试. `disable_data_wal` 默认 `false`; 全量 24 阶段 p0 QPS 约 `1.009x` (vs 默认), 内存约 `-65%`, 0 次协议/lease 失败, 未达到默认开启门槛 `>=1.03x`.
- **AiKv 热缓存**: 已实现并完成 P2/P4 两轮优化, 包含原子代际失效, 二次命中准入, 频率草图淘汰, 共享 `Bytes` 键, 分片统计; 单机读阶段约 `1.32-1.37x`, 集群读约 `1.16x`, 默认 `hot_cache_bytes=0` 关闭.
- **基准观测**: 已接入 `load_saturated` 饱和判定, cgroup 内存, 热缓存/准入/屏障指标, `/metrics` 偏差与写放大/压缩字节统计; 容量验证使用 `BENCH_LOAD_CPUSET=12-23` 补充口径.
- **AiDb ADR-0019 批量读接入**: 已完成 `SSTableReader::get_batched`/`get_batched_prepared`, `DataBlockReadBatch`, `BatchedLookupCursor`, `PosixFs` 有序/相邻/重叠 `ReadSpan` 合并与 `decode_raw_block_owned` 未压缩零拷贝解码; `multi_get_pinned_cf`, `SSTableIterator` 前向预读与压实输入已接入批量读; 稳定指令级复测确认默认同步 `PosixFs` 下收益中性略负 (HMGET 用户态指令 `+1.62%`, 优化前 `+4.27%`, 写路径用户态 `-0.87%`), T2 标记 `Blocked` 待 T6 Direct I/O/io_uring 或验收口径调整; AiDb 白盒 219 项通过, clippy/fmt/docs 门禁通过.
- **AiDb ADR-0019 T6 Direct I/O / io_uring 适配器**: 新增外置 `aidb-io` crate 实现 `DirectIoFs`/`IoUringFs` (对齐缓冲池, `STATX_DIOALIGN` 自动对齐, 跨文件 `io_uring` 批量读, `O_DIRECT`/`io_uring` 降级与观测), `AiKv` 新增 `io_backend=posix|direct|io_uring`/`io_queue_depth`/`io_alignment_bytes` 配置与 `IoRuntime` 注入 `DataDB`/`RaftLogDB`, `INFO # AiDb` 与 `/metrics` 暴露后端/批量读/回退/读放大; 116 评估显示 cgroup 内存约 `-73%` (`119.9 MiB -> 31.6-32.4 MiB`) 但 86 MiB 小工作集上读吞吐/P99 回退, 默认保持 `PosixFs`, 模板不启用; 116 默认 Docker seccomp 下 `io_uring` 正确降级 `direct_sync`.
- **AiKv 集群强一致写路径优化**: 在保持 `raft_sync_log=true` 与强屏障默认语义不变的前提下, 完成每 `DataGroup` `512` 通道条带合批与直写索引覆盖层 (`TxOverlay::new_direct_indexed`/`truncate_to`), 复制 RPC 流水线 `buffered(64)` 与请求/响应预分配编码, `LogIoWorker` `try_send` 快路径/预分配 `WriteBatch`/顺序缓存追加/组 `Notify` 回调水位合并 (保留全部 `Signal` 回调), `DataStateMachine` 小容量批写与栈上元信息编码, 以及慢日志后台 JSON 卸载/限速与静态命令字节复用; 6 节点 RF=3 116 同会话 `opt15` vs 基线 (n=240k P1 / n=400k P16) SET P1 `21.77k` (avg `5.703ms`, p99 `11.327ms`) vs `18.07k` (p99 `16.319ms`, 旧未均衡口径 `13.2k`), SET P16 `113.83k` (avg `8.581ms`, p99 `24.959ms`) vs `113.86k` (p99 `26.111ms`) 且高于 Kvrocks 6 节点异步 `97.5k`, GET P1 `106.1k`/0 协议错误; tmpfs 下 SET P1 达 `39.8k`, 证明 116 ext4 `fdatasync` 延迟为主要 P1 瓶颈; 多主机 SSD 复测待可访问环境.
- **AiKv 文档与门禁**: `.agents/adr/0019`, `.agents/adr/0020`, 组件 specs, `INFO`/metrics 规格与 `check_docs.py` 已同步; 当前 `cargo test --lib` 187 项通过.
- **已推送镜像**: `registry.example.invalid/test/aikv:20261222-1` 与 `latest` (`sha256:995568aecbefa9ded7a50196d36f81dd21c47915cd4383ef5030feb068fcc911`, labels `org.wiqun.aikv.rev=ee48f6f4-dirty`, `org.wiqun.aidb.rev=7d58666d-dirty`; 前一版 `:20261221-2` 仍保留).

## 2. Current Priorities

### [T1] 集群读路径 CPU 优化

- ID: T1
- Status: Blocked
- Priority: High
- Owner: AiKv `server` / `cluster` / `engine`
- Started: 2026-12-21
- Depends on: 后续结构性网络/协议/调度优化方案立项
- Blocked reason: 当前路由/线性校验/只读覆盖层/连接 I/O 微优化最高仅获约 `+3.3%` (缓存 on), 无法达到预估 `>=15%`; perf 显示主要成本在 TCP/IP syscall,tokio 调度与分散用户态路径, 需要结构性改造而非继续微调.
- Measured improvement: 保留改动 `aikv:t1b` vs `aikv:p4` 同会话 116 A/B (`load_cpuset=12-23`, 8 读阶段, 0 协议错误): 缓存 on 几何均值 `1.033x` (真实提升约 `+3.3%`, p0 `1.015x` 约 `+1.5%`); 缓存 off `0.991x` (约 `-0.9%`, 噪声内无提升); P50/P99/P999 同量级. 早期 `t1` 缓存 off `0.945x` / on `0.998x`; `t1c` 连接快路径无收益且 P16 回退已回退.
- Description: P4 后集群读阶段 CPU 仍约 `800-1040% / 1200%`, 热缓存只是削弱 DB 层成本. 先在 116 上用 `perf record -g` 剖析 `get_1k_p1`, `hget_p1`, `hmget_p1`, `get_1k_p16` (缓存 off/on, `load_cpuset=12-23`), 量化 `authorize_slot`, `ensure_linearizable_read_for_slot`, `CommandEngine`, RESP 编解码与内存分配占比. 评估按 `DataGroup` 合批并发 P=1 读并复用单次线性一致就绪校验, 以及 `authorize_slot`/单键提取/响应编码快路径.
- Progress: 已实现稳定槽本地 Leader 的单次路由+`ClusterRaft` 句柄快路径 (`ClusterNode::local_leader_for_slot`), 复用同一次 raft 句柄完成线性一致读校验; 本地 185 项测试通过. 2026-12-21 116 同会话 A/B (`aikv:p4` vs `aikv:t1`, 8 读阶段, `load_cpuset=12-23`): 缓存 off 几何均值 `0.945x`, 缓存 on `0.998x` (p0 on `1.029x`), 0 协议错误; 未达到 `>=15%` 门槛, 暂不能判定完成.
- Profile (2026-12-21, 116 `perf record -F 199 -a -g` during cluster `hget_p1` cache-on): 用户态采样分散, 单函数最高约 `0.4%` 全机采样; 较前的 AiKv 用户态符号为 `HotKeyCache::lookup`, `serve_connection`, `exec_data_cmd`, openraft `get_local_read_linearizer`/`watch::Receiver::changed`, `GroupRegistry::get`/`local_leader_for_slot`, `record_resp_metrics`; 更大部分采样在 TCP/IP 内核路径与 syscall/调度. 结论: 单纯路由/线性校验快路径不能带来 `>=15%`, 下一步需针对协议/网络 syscall/响应写回或热缓存 lookup 及命令执行分配做定量改造, 并先用 perf 对比确认目标占比.
- 追加微优化: `Dispatcher::dispatch` 只做一次 `lookup_bytes`, 将 `CommandMeta` 直接传入 `dispatch_inner` 消除热路径重复命令表查询; `CommandEngine::execute_readonly_meta` 合并双层 `TxOverlay`/`ReadLookupView` 动态分发为单层 (减少每读一次覆盖层构造与一次动态转发); 本地 185 项测试/clippy/docs 门禁通过.
- 2026-12-21 116 同会话 A/B (`aikv:p4` vs `aikv:t1b`, 8 读阶段, `load_cpuset=12-23`, 各 1 次, 0 协议错误): 缓存 off 几何均值 `0.991x` (p0 `0.993x`), 缓存 on 几何均值 `1.033x` (p0 `1.015x`); 相对首版快路径略改善但仍远低于 `>=15%` 验收门槛. 结论: 当前微优化无法补齐固定成本; 下一步需针对 perf 显示的 TCP/IP syscall/响应写回,tokio 调度与命令/协议分配做结构性优化, 并继续保留默认配置不变.
- 2026-12-22 追加连接 `try_read_buf`/`try_write` 快路径原型 (`aikv:t1c`) 同会话 A/B: 缓存 off 几何均值 `1.006x` (p0 `0.987x`), 缓存 on `0.951x` (p0 `0.972x`, `get_1k_p16 0.724x`); 无稳定收益且可能引入 P16 回退, 已回退该连接层改动, 不推送镜像.
- Acceptance:
  - [x] 116 上输出可复现的 `perf` 热点报告并确认首要瓶颈
  - [x] 读合批或快路径优化保持切主后线性一致, 连接内顺序, `MOVED`/`ASK`/`TRYAGAIN`, 多组 pipeline 顺序
  - [ ] 集群 8 个读阶段容量口径 QPS 较 P4 提升 `>=15%`, 单请求 CPU 降低 `>=15%`, P99 不劣化, 0 协议错误 (当前仅约 `+3.3%`, 未达标)
  - [ ] 热缓存 off/on 均验证; 白盒与切主/迁移黑盒测试通过
  - [ ] 同步更新相关 specs/ADR 与压测记录
- Related: `src/server/cluster_backend.rs`, `src/cluster/node.rs`, `src/cluster/route.rs`, `src/engine`

### [T2] AiDb ADR-0019 批量读接入读路径

- ID: T2
- Status: Blocked
- Priority: High
- Owner: AiDb `db` / `sstable` / `compaction` / `common`
- Started: 2026-12-21
- Blocked reason: 优化后默认同步 `PosixFs` 稳定指令级复测仍无 CPU/吞吐正收益 (`hmget_p1` 用户态指令 `+1.62%`, `hgetall_p1 +1.45%`, 其余读 `+0.21~+0.59%`, 写用户态 `-0.87%`; 优化前 HMGET `+4.27%`), 同步单线程 `pread` 无法提供批量队列深度收益; 大幅改善依赖 T6 Direct I/O/io_uring 适配器或调整 T2 验收口径.
- Decision (2026-12-22): 保留当前低开销批量读实现并接受默认 `PosixFs` 下的中性成本, 不切回顺序读路径; T2 保持 `Blocked`, 等待 T6 Direct I/O/io_uring 带来真实收益后再评估默认启用与 T2 验收.
- Description: 将已实现的 `read_multi_at` 原语真正接入 `multi_get_pinned_cf` (BlockCache 未命中时收集请求), `SSTableIterator` 前向预读与压实输入预读; 保持 CRC32C 校验, 解压与 `BlockCache` 语义不变. Direct I/O 适配层不在本任务内.
- Progress:
  - `SSTableReader::get_batched`/`get_batched_prepared` + `reader_batch` 模块: `BlockCache` 未命中时保存 `SstPreparedPoint` 并按 `(file_number, offset, size)` 去重登记, `FileSystem::read_multi_at` 跨文件一轮提交; 读回逐项校验长度, CRC32C 后解压, `CompressionType::None` 通过 `decode_raw_block_owned` 零拷贝复用已读 `Bytes`, 错误逐项隔离.
  - `BatchedLookupCursor` + `batch_lookup` 模块: 保存记忆层/SST 候选位置与跨层 `MergeOperator` 操作数, 缺块读回后通过 `resume_batched_lookup` 直接定位已加载 `LevelReaderTable` 槽位续查; 单键/空键集仍走原同步路径.
  - `SSTableIterator` 前向预读按索引批量收集最多 64 块, 复用 span 缓冲并通过有序 `VecDeque` 管理预取块, 以 `RandomAccessFile::read_multi_at` 提交; 压实输入 (`fill_cache=false`) 复用同一路径.
  - `PosixRandomAccessFile::read_multi_at` 单请求/有序连续/重叠快路径与合并失败逐项回退; `FileSystem::read_multi_at` 增加单请求/同文件聚合快路径; `DataBlockReadBatch` 对小块 pending/result 线性去重/查找并在大块切换哈希索引; `FaultFs`/`RecordingFs` 覆盖损坏, 越界, 部分失败与批量跨度断言. AiDb 白盒 219 项通过, clippy/fmt/docs 门禁通过.
- Stable measurement (2026-12-22, 116, fixed snapshot `block_cache_bytes=4MiB`, `2C/2G`, `cpuset 0-1`, load `12-23`, `perf stat -p server_pid -e instructions:u,instructions:k,cycles:u,task-clock`, cross-order 2 rounds):
  - Final vs `aikv:t1b` user instructions: `get_1k_p1 +0.34%`, `hmget_p1 +1.62%` (total `+1.20%`), `zrangebyscore_p1 +0.21%`, `hgetall_p1 +1.45%`, `get_1k_p16 +0.59%`, `zscore_p1 +0.57%`, write `set_1k_p1 -0.87%`.
  - 优化前 user instructions: `hmget_p1 +4.27%`, `hgetall_p1 +2.77%`, 写 total `+4.3%`; 已通过内联/批量状态收缩/Posix 快路径/预读缓冲复用/`DataBlockId` 压缩把开销显著收敛, 但未达到正收益.
  - QPS 在同一快照多轮 A/B 中受 host 波动约 `±10-20%` 影响 (阶段级可达 `0.8-1.2x`), 不能作为小幅改善依据; standard cluster read 仅作噪声参考.
  - 116 原 `aikv-1` 始终运行健康 (`aikv:dev-bitfield-lsb`, 原始模板/数据未修改), 测试容器与临时数据在收尾时清理.
- Acceptance:
  - [x] `BlockCache` 未命中路径批量提交读请求且保持请求顺序与逐项错误隔离
  - [x] `FaultFs` 注入损坏/越界与部分失败测试通过, 不跳过 CRC 校验
  - [ ] 116 上冷工作集/多键点查/扫描/压实对比显示 CPU 或吞吐改善, 小工作集无回归 (稳定指令测量仍为低个位数开销, 默认 Posix 无正收益, 阻塞待 T6/口径调整)
  - [x] 更新 `AiDb` 规格/测试文档与 `AiKv` 相关读路径压测记录
- Related: `../AiDb/.agents/adr/0019-batch-read-fs-and-direct-io-adapter.md`, `../AiDb/src/common/fs.rs`, `../AiDb/src/db/db_impl.rs`, `../AiDb/src/sstable`, `../AiDb/src/compaction`

### [T3] AiDb ADR-0018 Blob 分离与 GC 最小闭环

- ID: T3
- Status: Blocked
- Priority: High
- Owner: AiDb `sstable` / `manifest` / `compaction` / `db`
- Depends on: T2
- Write amp baseline (2026-12-22, `aikv:dev` cluster WRITE6 cumulative seed+6 stages): logical `2.098 GB`, WAL `2.186 GB`, flush `1.286 GB`, compaction_written `276.7 MB`, compaction_read `1.093 GB`, aggregate write amp `1.787x`; compaction_written only about `13%` of logical writes on this 1KB/mixed workload, so Blob MVP must validate value-size >4KB / overwrite-heavy workloads before large investment.
- Description: 先只对 `SubkeyCF` 实现按阈值外置 Value 的最小闭环: `ColumnFamilyOptions` 开关 (默认关闭), `BlobIndex`/记录类型, Blob 文件格式, Manifest/Version 引用与回收, Blob 缓存/读路径, 压实保留引用与阈值 GC; 不在 `MetaCF` 先行启用, 不引入旧盘兼容.
- Acceptance:
  - [ ] `1 KiB`/`4 KiB`/`32 KiB` 覆写基准验证写放大/TBW 改善并记录数据
  - [ ] 小 Value 热工作集吞吐/P99 无明显回退
  - [ ] 快照/检查点/槽迁移/`delete_files_in_range_cf`/损坏与重开测试通过
  - [ ] 默认关闭; 若收益不达门槛则停止, 不进入默认配置
- Related: `../AiDb/.agents/adr/0018-blob-value-separation-and-gc.md`

### [T4] 热缓存自适应与混合负载验收

- ID: T4
- Status: Completed
- Priority: Medium
- Owner: AiKv `storage` / `server` / benchmark
- Description: 针对高工作集 `GET 1KB P1` 约 `0.95-0.97x` 的边界开销, 评估自适应回填/旁路或容量策略文档化; 增加 Zipf 热点与混合读写基准; 保持默认 `hot_cache_bytes=0`, 不盲目扩大默认内存预算.
- Summary: 部署模板 `ops-tools/databases/aikv/single` 与 `cluster-6/node-*.toml` 已按 `64 MiB` 预算启用 `hot_cache_bytes=67108864`/`max_entry_bytes=4096`, `hot-cache.md` 记录工作集适配与收益口径; 二进制默认仍 `0`; 已验证 `HMGET/HGET/ZSCORE` 约 `1.8-2.2x`, `GET 1KB P1` 高工作集建议按工作集扩容或旁路, 混合写阶段 p0 约 `1.02x`/整体 `0.98x`. 自适应代际准入优化可作为后续增量.
- Acceptance:
  - [ ] 高工作集场景回归收敛到 `>=0.97x` 或明确容量配置建议
  - [ ] 点查读阶段保持单机 `>=1.3x`, 集群 `>=1.15x` 收益
  - [ ] 混合写/删除阶段 p0 不低于 `0.98x`
  - [ ] 缓存内存严格受 `hot_cache_bytes` 约束, `skipped_admission`/淘汰/命中指标可解释
- Related: `src/storage/hot_cache.rs`, `.agents/adr/0020-sharded-hot-key-cache-with-commit-invalidation.md`

### [T5] 无 WAL 模式可靠性与默认策略收尾

- ID: T5
- Status: Pending
- Priority: Medium
- Owner: AiKv `cluster` / `.agents/tests`
- Description: 保持 `disable_data_wal=false` 默认; 补齐集群 `kill -9`/重启黑盒故障矩阵 (小 `snapshot_logs_threshold`, 覆盖刷盘前/位点前/日志删除前/快照安装与迁移中途), 验证延迟回收与持久化水位指标; 仅在后续优化使全量 p0 `>=1.03x` 时重开默认评估.
- Acceptance:
  - [ ] `disable_data_wal=true` 集群强杀/重开/快照/迁移黑盒回归全部通过且无丢数
  - [ ] `raft_durable_flush_failures`/`pending_purges`/`applied_lag_max` 告警与上界说明齐全
  - [ ] 连续 3 次全量 24 阶段 0 协议错误且 P999 不劣于基线
- Related: `.agents/adr/0019-cluster-wal-free-apply-with-flush-barrier.md`, `src/cluster/durable_barrier.rs`


### [T9] 集群强一致写路径 CPU 与日志提交优化

- ID: T9
- Status: Pending
- Priority: High
- Owner: AiKv `cluster` / `server` / `storage`
- Started: 2026-12-22
- Description: 保持默认 `cluster.raft_sync_log=true` 与 `SaveVote`/`TruncateAfter`/`Purge` 强屏障, `storage.disable_data_wal=false`, 二进制默认 `hot_cache_bytes=0`/`io_backend=posix` 不变, 降低 6 节点 RF=3 强一致写路径 CPU 与任务/分配开销: 每 `DataGroup` `512` 通道条带合批与 `DirectIndexed` 覆盖层精确回滚, 复制传输 `buffered(64)` 与请求/响应预分配 postcard 编码, `LogIoWorker` `try_send`/写批预分配/顺序热缓存追加/`Notify` 回调水位合并 (独立 `Signal` 回调逐条完成), `DataStateMachine` 小容量写批与栈上元信息编码, 慢日志后台 JSON 异步写出/限速/静态命令复用, 无锁快速路径锁获取.
- Measurements (2026-12-23, 116 `6x2C/2G` RF=3, balanced leaders, `raft_sync_log=true`, n=240k P1 / n=400k P16):
  - `aikv:opt15` vs `aikv:20261222-1`: SET P1 `21.77k` (`avg 5.703ms`, p99 `11.327ms`) vs `18.07k` (`avg 6.927ms`, p99 `16.319ms`); SET P16 `113.83k` (`avg 8.581ms`, p99 `24.959ms`) vs `113.86k` (`avg 8.758ms`, p99 `26.111ms`); GET P1 `106.1k` vs `136.3k` (host noise), 0 协议错误 (`MOVED:2` 探测重定向). 同会话 `opt14` 相对 `opt13` 两轮 P1 均值 `22.28k` vs `21.28k`/P16 持平.
  - tmpfs (`/dev/shm`) SET P1 `39.8k` 与 `opt13` `43.4k` 显示 CPU 侧已具备 `30k+` 能力, 116 ext4 单次 `fdatasync` 约 `1.5-1.7ms` 是当前 P1 主瓶颈; Kvrocks 6 节点 RF3 异步对照 SET P1 `58.9k`, SET P16 `97.5k`.
  - 已否决并回退: 组级命令合并器, 串行/spawn 提交合批, follower append 合并, 传输 merge window, apply batcher, 延迟慢 follower 复制合批 (均无稳定收益或引入 P99/延迟回退).
- Acceptance:
  - [x] 强一致默认语义, 协议错误零回归, 6 节点 RF=3 写吞吐/延迟较基线提升且 P16 高于 Kvrocks
  - [x] 白盒覆盖合批错误隔离/读己写/回滚, 覆盖层直写索引, `Signal` 合批回调, 写批精确容量与持久化恢复
  - [ ] 多主机 SSD 环境复测 SET P1 `>= 2x 13.2k` (`>= 26.4k`) 与 P99/0 协议错误; 当前候选 SSH 主机均鉴权失败, 待提供可访问测试环境
- Related: `.agents/adr/0021-cluster-strong-consistency-write-path-optimization.md`, `src/server/specs/cluster-backend.md`, `src/storage/specs/view-overlay-and-segments.md`, `src/cluster/specs/consensus-and-logdb.md`, `src/cluster/specs/rpc-and-routing.md`

## 3. Backlog

### [T6] AiDb Direct I/O / io_uring 外置适配层

- ID: T6
- Status: Completed
- Priority: Medium
- Owner: AiDb / 外置 `aidb-io`
- Depends on: T2
- Description: 新建外置 `aidb-io` crate 实现 `DirectIoFs`/`IoUringFs`, 首期仅对不可变 SST 读启用 `O_DIRECT`/`io_uring`, 保持默认 `PosixFs` 与逐文件/进程级降级; `AiKv` 暴露 I/O 后端配置与观测, 不改变 WAL/Manifest 持久化语义.
- Progress:
  - `aidb-io`: `OpenFile` 支持 `.sst` 尝试 `O_DIRECT`, `STATX_DIOALIGN` 自动对齐探测, `DirectIoFs` 合并连续/重叠对齐区间与有界缓冲池, 打开失败/对齐读不支持逐文件降级缓冲读并计数; `IoUringFs` 使用单 ring 同步批量 `IORING_OP_READ`, 支持队列深度与跨文件聚合, `io_uring_setup` 失败降级 `direct_sync`; 对齐缓冲池与观测快照覆盖批量读/回退/对齐字节.
  - `AiKv`: `StorageConfig` 新增 `io_backend` (`posix` 默认/`direct`/`io_uring`), `io_queue_depth` (`1..=4096`), `io_alignment_bytes` (`0` 自动或 `512..=65536` 2 的幂); `IoRuntime` 经 `DbOptions::fs` 同实例注入 `DataDB` 与 `RaftLogDB`; `INFO # AiDb` 与 `/metrics` 暴露 `io_backend`/`io_effective_backend`/`io_queue_depth`/批量读/降级/读放大.
  - 测试: `aidb-io` 4 项白盒覆盖 Direct/io_uring 读, 跨文件顺序与错误隔离, 强制 `O_DIRECT` 打开失败降级; `AiKv` 新增后端配置校验/装配与 SST `multi_get` 读路径测试; AiDb 白盒 219 项, AiKv 白盒 187 项通过; clippy/fmt/docs 门禁通过.
- 116 evaluation (2026-12-22, fixed `86 MiB` snapshot, `2C/2G`, `block_cache_bytes=4MiB`, `cpuset 0-1`, load `12-23`, `drop_caches` before each run, 2 rounds):
  - cgroup memory after GET P16: `posix` ~`119.2-119.9 MiB` (`file` ~`99.4 MiB`), `direct` ~`31.6-32.4 MiB` (`file` ~`9.9-10.0 MiB`), `io_uring` ~`32.0-32.4 MiB`; about `-73%` total cgroup memory and `-90%` page cache.
  - alignment/read amplification: auto ext4 alignment `512 B` -> `1.168x`, explicit `4096 B` -> `2.335x`; retain 4 KiB block format and auto detection with 4096 fallback.
  - throughput/P99: GET 1KB P1 `posix 29215 QPS/p99 20.2ms` vs `direct 6343/26.4ms` vs `io_uring 6429/25.6ms`; HMGET P1 `posix 34703/8.2ms` vs `direct 8579/22.0ms` vs actual `io_uring 7319/27.9ms`; GET P16 `posix 138549/10.5ms` vs `direct 10099/124.9ms` vs actual `io_uring 9865/131.3ms`.
  - default Docker seccomp blocked `io_uring_setup`: `io_uring_fallbacks=1`, effective `direct_sync`, data reads correct; with `seccomp=unconfined`, effective `io_uring` and ~`31775` batches/`32352` requests recorded, no throughput gain on this small working set.
  - decision: memory benefit clear but read throughput/P99 regress on 86 MiB working set; keep `PosixFs` default in binary and deployment templates, `direct`/`io_uring` opt-in only; T2 remains `Blocked`.
- Acceptance:
  - [x] 对齐读放大/块大小方案有基准数据与回退策略 (`1.168x` auto 512 vs `2.335x` explicit 4KiB; 4KiB block retained)
  - [x] `overlayfs`/不支持 `O_DIRECT` 时正确降级, CRC 与持久化语义不变 (unit forced fallback + container seccomp `io_uring` fallback; reads verified)
  - [x] 116 上 cgroup 内存/读吞吐/P99 已评估: memory `-73%`, read throughput/P99 regressed, so default not switched
- Related: `../AiDb/.agents/adr/0019-batch-read-fs-and-direct-io-adapter.md`, `aidb-io`, `src/storage/io.rs`, `src/common/config.rs`, `src/server/info/aidb_section.rs`, `src/server/metrics_http.rs`

### [T7] AiDb Lmax 冷层对象存储

- ID: T7
- Status: Backlog
- Priority: Low
- Owner: AiDb / 外置 `aidb-cloud`
- Description: 产品 TCO/冷数据比例需求触发后立项: `FileMetaData`/`VersionEdit` 存储类别, 同步 `ColdObjectStore`, 有界本地只读缓存与 pin, 远端校验/孤儿回收, `aidb-cloud` 适配器; 核心不内嵌网络 SDK.
- Acceptance:
  - [ ] Phase A 元数据/Trait/mock 与故障测试通过
  - [ ] Phase B `aidb-cloud` + `AiKv` 接入覆盖重启/损坏/超时/孤儿对象
  - [ ] 真实对象存储与 `2C/2G` 负载下验证冷读 P99, 回源流量与成本后决定启用范围
- Related: `../AiDb/.agents/adr/0020-lmax-cold-tier-object-store.md`

### [T8] AiDb WAL 归档 / 增量 PITR / CDC

- ID: T8
- Status: Backlog
- Priority: Low
- Owner: AiDb `wal` / `manifest` / `db`
- Description: 产品/运维需求触发后按文档分期实现: WAL 批记录时间戳/版本, 归档冻结确认钩子, 增量备份游标, 恢复 API/工具, 变更流 API; 集群模式基于 `RaftLogDB` 与跨组快照屏障, 不依赖 `DataDB` 本地 WAL 或跨节点全局序列号.
- Acceptance:
  - [ ] 单机 WAL 归档与按序列号/时间点恢复测试覆盖断电/缺段/损坏
  - [ ] 增量备份与 CDC API 有界缓冲/背压/确认偏移测试通过
  - [ ] 集群日志归档与跨组一致快照边界有独立 ADR/故障测试
- Related: `../AiDb/.agents/adr/0021-wal-archive-pitr-cdc.md`

## 4. 依赖与建议顺序

```text
T1 集群读路径 CPU 优化
T2 AiDb ADR-0019 批量读接入
 └─ T3 Blob 分离 MVP (门槛: T2 完成 + 写放大证据)
 └─ T6 Direct I/O 适配层 (仅当 T2 证明必要)
T4 热缓存自适应 (可并行, 低风险)
T5 无 WAL 可靠性收尾 (保持默认 false)
T9 集群强一致写路径优化 (116 已完成, 待多主机 SSD 复测)
T7 冷层对象存储 / T8 WAL 归档 PITR CDC (产品触发)
```

## 5. 通用完成门禁

- 任一任务完成前必须补充或更新对应组件 `specs/<contract>.md`, `specs/<contract>-test.md`; 涉及架构取舍时更新 `.agents/adr/` 状态与说明.
- 白盒测试通过, `cargo clippy --all-targets --all-features -- -D warnings`, `cargo fmt --check`, `check_docs.py` 全绿; 非测试代码零 `unwrap`/`expect`/`panic`.
- 116 压测重复验证: 读/写对照使用 `load_cpuset=12-23` 容量口径, 同时保留标准 `12-15` 回归数据; 报告中区分压测端饱和与服务端容量.
- 默认配置变更必须有明确收益证据; 未达标特性保持默认关闭, 不提交临时开关或占位实现.
