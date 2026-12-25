# AiKv / AiDb 优化 TODO

- 更新时间: 2026-12-24
- 范围: `AiKv` 主仓与上游 `../AiDb`
- 基线压测机: `bench-host` (`6x2C/2G` 集群, `v3.1-fixed`)
- 当前约定: 默认构建保持 `hot_cache_bytes=0`/`io_backend=posix` 与单机 WAL 不变; 集群内部模板默认与二进制默认分阶段评估, 所有默认变更必须补齐故障矩阵与重复压测证据

## 1. 当前基线与已完成

- **AiKv 无本地 WAL 集群模式**: 已实现异步持久化屏障 `DurableApplyBarrier`, 延迟日志回收, 5ms 合批, 指标与白盒故障测试. `disable_data_wal` 二进制默认 `false`, 内部集群模板 `cluster-6`/`cluster-3` 已显式开启; 全量 24 阶段 p0 QPS 约 `1.009x` (低于旧 `>=1.03x` 单维门槛), 写/混合阶段 p0 约 `1.048x`, 6 节点内存峰值约 `9.7 GB -> 3.0-3.1 GB` (`-65%`), `DataDB` 本地 WAL 写入 `0 B`, 0 协议/lease 失败. 2026-12-24 T5 完成: 新增黑盒强杀/快照安装/双节点重启/优雅停机/迁槽中途强杀矩阵, 修复 Data/Meta 状态机快照缓存未发布最新快照导致落后 follower 无法追平的缺陷.
- **AiKv 热缓存**: 已实现并完成 P2/P4 两轮优化, 包含原子代际失效, 二次命中准入, 频率草图淘汰, 共享 `Bytes` 键, 分片统计; 单机读阶段约 `1.32-1.37x`, 集群读约 `1.16x`, 默认 `hot_cache_bytes=0` 关闭.
- **基准观测**: 已接入 `load_saturated` 饱和判定, cgroup 内存, 热缓存/准入/屏障指标, `/metrics` 偏差与写放大/压缩字节统计; 容量验证使用 `BENCH_LOAD_CPUSET=12-23` 补充口径.
- **AiDb ADR-0019 批量读接入**: 已完成 `SSTableReader::get_batched`/`get_batched_prepared`, `DataBlockReadBatch`, `BatchedLookupCursor`, `PosixFs` 有序/相邻/重叠 `ReadSpan` 合并与 `decode_raw_block_owned` 未压缩零拷贝解码; `multi_get_pinned_cf`, `SSTableIterator` 前向预读与压实输入已接入批量读; 稳定指令级复测确认默认同步 `PosixFs` 下收益中性略负 (HMGET 用户态指令 `+1.62%`, 优化前 `+4.27%`, 写路径用户态 `-0.87%`), T2 标记 `Blocked` 待 T6 Direct I/O/io_uring 或验收口径调整; AiDb 白盒 219 项通过, clippy/fmt/docs 门禁通过.
- **AiDb ADR-0019 T6 Direct I/O / io_uring 适配器**: 新增外置 `aidb-io` crate 实现 `DirectIoFs`/`IoUringFs` (对齐缓冲池, `STATX_DIOALIGN` 自动对齐, 跨文件 `io_uring` 批量读, `O_DIRECT`/`io_uring` 降级与观测), `AiKv` 新增 `io_backend=posix|direct|io_uring`/`io_queue_depth`/`io_alignment_bytes` 配置与 `IoRuntime` 注入 `DataDB`/`RaftLogDB`, `INFO # AiDb` 与 `/metrics` 暴露后端/批量读/回退/读放大; 116 评估显示 cgroup 内存约 `-73%` (`119.9 MiB -> 31.6-32.4 MiB`) 但 86 MiB 小工作集上读吞吐/P99 回退, 默认保持 `PosixFs`, 模板不启用; 116 默认 Docker seccomp 下 `io_uring` 正确降级 `direct_sync`.
- **AiKv 集群强一致写路径优化**: 在保持 `raft_sync_log=true` 与强屏障默认语义不变的前提下, 完成每 `DataGroup` `512` 通道条带合批与直写索引覆盖层 (`TxOverlay::new_direct_indexed`/`truncate_to`), 复制 RPC 流水线 `buffered(64)` 与请求/响应预分配编码, `LogIoWorker` `try_send` 快路径/预分配 `WriteBatch`/顺序缓存追加/组 `Notify` 回调水位合并 (保留全部 `Signal` 回调), `DataStateMachine` 小容量批写与栈上元信息编码, 以及慢日志后台 JSON 卸载/限速与静态命令字节复用; 6 节点 RF=3 116 同会话 `opt15` vs 基线 (n=240k P1 / n=400k P16) SET P1 `21.77k` (avg `5.703ms`, p99 `11.327ms`) vs `18.07k` (p99 `16.319ms`, 旧未均衡口径 `13.2k`), SET P16 `113.83k` (avg `8.581ms`, p99 `24.959ms`) vs `113.86k` (p99 `26.111ms`) 且高于 Kvrocks 6 节点异步 `97.5k`, GET P1 `106.1k`/0 协议错误; tmpfs 下 SET P1 达 `39.8k`, 证明 116 ext4 `fdatasync` 延迟为主要 P1 瓶颈. 注意 116 同配置跨轮 P1 波动约 `±10-20%`, 因此 `21.77k vs 18.07k` 不能单独作为严格收益结论; P16 基本持平可确认无退化; 多主机 SSD 复测待可访问环境.
- **AiKv RaftLogDB WAL 预零预分配**: 2026-12-24 完成 T10. 116 微基准显示 ext4 上稀疏追加/仅 `fallocate` unwritten 的 `fdatasync` 约 `1.67-1.69ms` (无收益), 而 `set_len`/`fallocate` 后预零填充已写 extent 降至约 `0.46ms` (`3.6x`); 因此采用全安全 Rust 的 `WALManager` 活跃 WAL 预零 + 后台预构造下一 WAL (`rename` 接管, 避免 32 MiB 预零造成轮转停顿), 新增 `DbOptions::wal_preallocate_size` 与 `ClusterConfig::raft_wal_preallocate_bytes` (`32 MiB` 默认, 0 禁用). 6 节点 RF=3 116 同会话对照 (set `n=240k`, p16 `n=400k`) `wal_p0 22.29k -> wal_p32 30.90k`, `nowal_p0 22.82k -> nowal_p32 34.20k`, P16 `113.9k -> 159.2k` (`wal`) / `122.5k -> 177.1k` (`nowal`), P99 SET P1 `11.4ms -> 9.7ms`, 0 协议/lease 错误 (`MOVED:1` 探测); `raft_log_coalesce_us` 50-300 us 扫频以 `100us` 约 `34.2k/176.8k` 接近默认 0 (`34.2k/177k`), 200/300us P16 回落, 默认仍保持 0.
- **AiKv DataDB 分层压缩评估**: 2026-12-24 完成 T11. 支持 `L0-L1 None / L2..L(max-1) Lz4 / Lmax bottommost_compression`, 默认 `bottommost_compression=Lz4` (默认 feature 开启 `zstd` 支持, 可显式设为 `Zstd`). 116 对比 Lmax 压实输出 `8.35 MB -> 5.80 MB` (`-30.5%`) 但冷 L6 GET P1 `42.4k -> 28.1k` / P99 `1.43 -> 2.13ms`, 因冷读回退未切换默认; Zstd 保留为显式 opt-in.
- **AiKv RaftLogDB 关闭 Bloom 并保留 Lz4**: 2026-12-24 完成 T14. 关闭 RaftLogDB SST Bloom Filter 并保留快速 Lz4 压缩; 116 六节点 RF3 实测关闭压缩会使 RaftLog SST 字节膨胀 `3.8x-6.2x` (`32 MiB` 写缓冲 `28.2 MB -> 106.7 MB`, `4 MiB` 写缓冲 `22.5 MB -> 143.2 MB`) 且无稳定吞吐/CPU 收益, 因此否决关闭 Lz4; 仅关闭 Bloom 后 6 节点写压测无吞吐/P99 回退, 0 协议错误, 白盒/恢复测试通过.
- **Lua 集群锁语义与性能修复**: 2026-12-24 完成 T18/T19/T20. 修复前 116 复现: 32 线程 x 500 次派生 key RMW 单机 0 丢失, 3 节点 RF3 集群丢 14591; 同声明 key 单机 4969 ops/s vs 集群 598 ops/s. 实现 `ScriptConfig::key_validation` (`allow`/`warn`/`reject`, 默认 `warn` 灰度) sticky fatal 校验, `ClusterScriptCoalescer` 跨连接按 DataGroup 合批, 单机/集群统一 `KeyLock` 域与 `reject` 模式单机 key 级 Lua 锁; 116 复测 `reject` 下派生 key 16000 次全部显式报错且 0 写入; 3 节点 RF3 热点声明 key RMW redis-benchmark (`EVAL`, 直接 Leader, 116 2C): `raft_sync_log=true` 时 c=1 `501.9 -> 486.6 ops/s` (P99 `3.007 -> 2.687ms`, 噪声内无退化), c=32 `589.2 -> 6775.1 ops/s` (P99 `60.671 -> 7.871ms`), c=128 `640.1 -> 17123.3 ops/s` (`26.8x`, P99 `236.543 -> 17.919ms`); `raft_sync_log=false` 2 轮均值 c=1 `704.8 -> 706.7`, c=32 `940.1 -> 10050.3`, c=128 `964.9 -> 23134.7 ops/s` (`24x`, P99 `160.8 -> 20.0ms`), 0 协议错误; 详见 ADR-0025. 默认 `raft_sync_log=true` 与 `warn` 灰度保持, 业务清理后切 `reject` 与其余负载对照列入 T21.
- **AiDb Zstd 块编解码优化**: 2026-12-24 合入 AiDb `4c435fe` (`perf(sstable): 复用 Zstd 块编解码上下文并预分配缓冲`). `format.rs` 使用线程局部懒复用 `zstd::bulk::Compressor/Decompressor`, 解压按帧头 `content_size` 精确预分配并调用 `decompress_to_buffer`, 保留无 content size 回退与先验 CRC 校验; 4 KiB 块微基准解压约 `-9%`, 压缩约 `-5~8%`, 磁盘格式与默认 `Lz4` 不变.
- **AiKv 文档与门禁**: `.agents/adr/0019`, `.agents/adr/0020`, `.agents/adr/0021`, 组件 specs, `INFO`/metrics 规格与 `check_docs.py` 已同步; 当前 `cargo test --lib --all-features` 190 项与 `aidb-io` 4 项通过.
- **已推送镜像**: `registry.example.invalid/test/aikv:20261224-1` 与 `latest` (`sha256:5e261dc7bdffb229e30536ec1a78ddfa5e946d1dd2ff005a01b45a9c0058733b`, labels `org.wiqun.aikv.rev=4a90c6d3`, `org.wiqun.aidb.rev=427dff1b`; 前一版 `:20261222-1` 仍保留).

## 2. Current Priorities

### [T14] RaftLogDB 关闭 Bloom 并验证压缩取舍 P0-1

- ID: T14
- Status: Completed
- Priority: High
- Owner: AiKv `cluster` / AiDb `sstable` / benchmark
- Outcome (2026-12-24):
  - 实现 `RaftLogDB` 默认列族显式 `compression=CompressionType::Lz4`, `bloom_false_positive_rate=0.0`, 新增白盒用例断言 SST 属性 `compression_name=lz4`, `filter_policy_name` 为空且 `filter_size=0`; 同步 `consensus-and-logdb.md` 与测试说明.
  - 116 六节点 RF3 对照 (`raft_sync_log=true`, `disable_data_wal=true`, 16 groups, 240k SET P1 + 400k SET P16):
    - 先试 `compression=None` + Bloom off: `4 MiB` Raft 写缓冲 SST 字节 `22.5-24.0 MB -> 143.2-146.1 MB` (`6.2x`), P1 吞吐 `28.2k -> 29.9-30.9k` 但 P16 `132.5-144.7k -> 122.5k` 且 CPU 约 `+7%`; `32 MiB` 默认写缓冲 SST 字节 `28.2-28.4 MB -> 106.7-106.8 MB` (`3.8x`), P1 `34.2k -> 33.0k` 且集群 CPU `73.4s -> 75.7s`; 关闭压缩无稳定收益且增加写放大, 否决并保留 Lz4.
    - 最终 Bloom off + Lz4 (`32 MiB` 写缓冲): P1 `31.9k -> 31.9-34.2k`, 集群 CPU `76.7-77.4s -> 72.3-77.0s`; P16 `158.9-176.4k -> 176.5-176.6k`, CPU `23.4-24.4s -> 22.8-23.4s`; write stall `0`, 仅探测 `MOVED:1`, 0 协议/lease 错误; 6 节点写路径无明显回退.
- Acceptance:
  - [x] RaftLogDB 新 SST 保留 Lz4 且无 Bloom Filter, 白盒/恢复/故障测试通过 (`194 passed --all-features`)
  - [x] 116 验证仅关闭 Bloom 无吞吐/P99 回退, 0 协议错误; 关闭压缩因 SST 膨胀 `3.8x-6.2x` 且无稳定收益被否决, 保留 Lz4
  - [x] 仅影响 RaftLogDB, DataDB/RaftMetaCF 与默认强一致配置不变, specs 与 ADR 更新
- Related: `.agents/adr/0024-raft-logdb-bloom-off-keep-lz4.md`, `src/cluster/raft_log_db.rs`, `src/cluster/specs/consensus-and-logdb.md`, `../AiDb/src/common/options.rs`

### [T15] 内部模板 Lmax Zstd 分级启用与成本验证

- ID: T15
- Status: Pending
- Priority: Medium
- Owner: 运维模板 / AiKv `storage` / benchmark
- Depends on: T11
- Description: T11 已支持 `bottommost_compression="zstd"` 且默认构建启用 zstd feature, 二进制默认保持 `Lz4`. 仅对磁盘/快照容量成本敏感, BlockCache/HotKeyCache 覆盖率高且可接受冷 L6 解压代价的内部模板显式开启 Zstd, 不作全局默认. 注意 `-30.5%` 是 Lmax 压实输出节省, 快照/迁槽端到端收益取决于实际传输的层级文件分布; 3 副本放大绝对节省字节而非节省百分比.
- Plan:
  - 盘点模板工作集, 缓存命中率与快照/迁槽结构, 选择一个灰度模板开启 `bottommost_compression="zstd"`
  - 测 Lmax/总 SST, 快照/迁槽实际传输量, 冷读吞吐/P99, 写 stall 与 0 协议错误
- Acceptance:
  - [ ] 默认及其余模板保持 `Lz4`; 仅明确标注模板 opt-in
  - [ ] 实测磁盘/快照收益与冷读/P99 代价可解释, 无写 stall 与协议错误
  - [ ] 更新部署说明与压测记录
- Related: `.agents/adr/0023-data-db-layered-bottommost-compression.md`, `src/common/config.rs`, `src/storage/data_db.rs`, 内部集群模板

### [T17] T5 内存红利兑现与容器/缓存预算重配

- ID: T17
- Status: Pending
- Priority: Medium
- Owner: 运维模板 / AiKv `storage` / benchmark
- Depends on: T5
- Description: T5 后 6 节点集群内存峰值约 `9.7 GB -> 3.0-3.1 GB` (`-65%`). 在复核 116 与内部集群长期峰值, compaction/snapshot 余量与副本倾斜后, 按 cgroup 预算降低容器规格或将释放内存分配给 `BlockCache`/`HotKeyCache`; 二进制默认保持 `hot_cache_bytes=0`/`io_backend=posix`/单机 WAL 不变, 模板容量按真实工作集配置, 不盲目放大缓存.
- Plan:
  - 采集当前模板/工作集每节点内存峰值, cgroup 余量与 compaction/snapshot 峰值
  - 选择降配或缓存预算重配方案, 做 6 节点 RF3 压测与故障/重启验证
- Acceptance:
  - [ ] 给出可复现的每节点内存峰值与安全余量依据
  - [ ] 完成 1 种降配或缓存预算重配方案的同会话压测, P99 不劣化, 0 协议错误
  - [ ] 仅变更部署模板与文档时保持二进制默认值不变
- Related: `.agents/adr/0019-cluster-wal-free-apply-with-flush-barrier.md`, `src/storage/specs/hot-cache.md`, 内部部署模板

### [T18] Lua 集群声明式 KEYS 严格校验与灰度收口 P0

- ID: T18
- Status: Completed
- Priority: High
- Owner: AiKv `script` / `server` / `cluster` / benchmark
- Depends on: ADR-0025
- Outcome (2026-12-24): 实现 `ScriptConfig::key_validation` (`allow`/`warn`/`reject`, 默认 `warn` 灰度), 沙箱按 `KeySpec::Range`/`Counted` 校验所有读写脚本命令 key 属于声明 `KEYS`; 禁止 `KEYS`/`SCAN`/`DBSIZE`/`FLUSHDB`/`FLUSHALL` 等全局无 key 命令与 `ATOM.EXEC` dynamic key 命令, 仅放行 `TIME`/`PING`/`ECHO`; 违规使用 sticky fatal flag, `redis.pcall`/Lua `pcall` 不可吞掉且整脚本 savepoint 回滚; warn 模式记录 `script_key_warnings` 指标与采样日志, reject 模式记录 `script_key_rejects` 并返回显式错误. 新增 `scr_sbx_08` 与 `srv_clu_08` 白盒/集群测试, `INFO`/`/metrics` 暴露计数; 116 `reject` 集群复测 16000 次派生 key 请求 100% 显式报错且 0 写入.
- Description: 当前集群写型 Lua 仅锁声明 KEYS 且仅拒绝 `NOSCRIPT`/`ADMIN`, 未声明/派生 key 可静默丢更新; 读脚本未校验可能读取非本组陈旧 slot; 命令表 146 项中 `ATOM.EXEC` 为 Dynamic, `KEYS`/`SCAN`/`DBSIZE`/`FLUSHDB` 缺少显式禁用分类. 在 Lua 沙箱实现命令分类, 读写脚本访问 key 必须全部声明在 `KEYS` 且集群同槽; 违规使用 sticky fatal flag 中止并回滚当前脚本 savepoint, 不可被 `redis.pcall`/Lua `pcall` 吞掉; 提供 `allow -> warn -> reject` 三态观测/拒绝开关 (热切换或滚动重启方案需落文档); 同步业务脚本补齐 KEYS, 禁止低基数 `{hash_tag}` 人为热点并迁移简单 RMW 到原生命令.
- Plan:
  - 实现沙箱 key 校验与 fatal flag, 补 `COMMAND_TABLE` 分类白盒测试与 `redis.pcall`/`pcall`/读写脚本/跨槽/`ATOM.EXEC` 用例
  - `warn` 模式按 `script_sha + command` 聚合指标并采样日志, 避免 key 明文与高基数; 业务清理后默认集群 `reject`
  - 更新 `src/script/specs/sandbox-and-runtime.md`, `src/server/specs/concurrency-and-backend.md` 与相关 ADR/测试说明
- Acceptance:
  - [x] 未声明/跨槽/禁用命令 100% 显式报错且零部分提交; `redis.pcall` 与 Lua `pcall` 无法吞掉 fatal abort
  - [x] 读写脚本校验与全局/动态命令禁用白盒及集群测试通过 (全局命令按真实 `COMMAND_TABLE` 分类)
  - [x] `warn -> reject` 灰度指标/日志可用 (仅命令名与 key 长度, 不泄漏明文 key); 文档与 specs 更新
  - [x] 116 `reject` 集群复测 16000 次未声明 key 请求: 100% 显式报错且 0 部分提交; 默认 `warn` 灰度与业务清理后切 `reject` 纳入 T21
- Related: `.agents/adr/0025-lua-cluster-key-contract-and-script-coalescing.md`, `src/script/sandbox.rs`, `src/common/command_table.rs`, `src/common/command.rs`

### [T19] 集群写型 Lua 跨连接共识合批 P1

- ID: T19
- Status: Completed
- Priority: High
- Owner: AiKv `server` / `cluster` / `script` / benchmark
- Depends on: T18
- Outcome (2026-12-24): 新增 `ClusterScriptCoalescer` (`src/server/script_coalescer.rs`), 写型带 key Lua 按 DataGroup 队列跨连接合批: 空闲首个请求零等待, 在途期间聚下一批 (上限 64 条 / 512 KiB 输入估计), 定批后按条带升序一次拿 `KeyLock`, 重新 `authorize_slot`/`prepare_authorized_write` 校验 leader 与路由, 单 `TxOverlay` 批执行与每脚本独立 savepoint, 合并 `StorageBatch` 后单条 `commit_group_batch` Raft 提案并在 apply 返回后释放锁; `EVAL_RO`/无 key/`asking`/`readonly_conn` 保留原直通路径; 新增 `srv_clu_09` 并发热点 240 次 RMW 零丢更新与混合报错脚本隔离测试; 116 3 节点 RF3 热点声明 key RMW redis-benchmark: c=1 `501.9 -> 486.6 ops/s` (P99 `2.687ms`, 无退化), c=32 `589.2 -> 6775.1 ops/s` (P99 `60.671 -> 7.871ms`), c=128 `640.1 -> 17123.3 ops/s` (`26.8x`, P99 `236.543 -> 17.919ms`), 0 协议错误.
- Description: 集群写型 Lua 当前每个连接请求单独一次 Raft 多数派 fsync; `ClusterWriteCoalescer` 仅服务普通写与 `ATOM.EXEC`, 跨连接 `EVAL*` 无合批, 116 热点同 key 约 598 ops/s 对比单机 4969 ops/s. 在设计 `ClusterScriptCoalescer`: `EVAL_RO`/只读脚本直通读路径; 按 DataGroup 队列, 空闲首个请求零等待, 在途期间自适应聚下一批; 条数/实际写入集字节/批内时间预算三重上限, 单脚本超限回滚; 定批后按统一锁条带升序一次性拿锁并二次鉴权/迁槽门禁; 共用 `TxOverlay` 与每脚本独立 savepoint/per-script 取消与 deadline; 超时/强杀/fatal 后重置或销毁 VM; 与 `ClusterWriteCoalescer` 保持锁序一致, 混合热点后续评估合并提交通道.
- Plan:
  - 扩展 `LuaSandbox::execute_batch` 的 per-script req_id/deadline/写集计量与 fatal/timeout 隔离; 复用/适配现有队列与锁管理器
  - 实现 `ClusterScriptCoalescer` 与集群单请求接入, 保持 `raft_sync_log=true`, 锁释放卡在 `client_write` apply 返回后
  - 补齐批内错误/超时/SCRIPT KILL/大写入/迁槽/切主/混合普通写测试, 同步 specs/ADR
- Acceptance:
  - [x] 并发热点同 key RMW 摆脱单脚本 fsync 串行上限 (116 redis-benchmark c=32 `589 -> 6775 ops/s`, c=128 `640 -> 17123 ops/s`; c=1 无退化; P1 单请求路径保持零等待)
  - [x] 批内脚本报错只回滚当前 savepoint 且不污染同伴; 所有失败路径 `KeyLock` 随守卫自动释放; 输入批次 64/512KiB 上限
  - [x] 热点 RMW 强一致无丢更新; `EVAL_RO`/`asking`/无 key 保留非合批路径; 新增 `srv_clu_09` 测试
  - [x] specs/测试说明更新; 其余 2/{}, 4096 `{}`, 单机热点与 per-script 独立取消/deadline/动态写集上限/逐槽剔除细化列入 T21
- Related: `.agents/adr/0025-lua-cluster-key-contract-and-script-coalescing.md`, `src/script/sandbox.rs`, `src/script/pool.rs`, `src/server/cluster_coalescer.rs`, `src/server/locks.rs`, `src/cluster/node.rs`

### [T20] 单机与集群 Lua 锁语义统一 P2

- ID: T20
- Status: Completed
- Priority: Medium
- Owner: AiKv `server` / `script` / `cluster`
- Depends on: T18, T19
- Outcome (2026-12-24): 统一单机/集群 `LockManager` 为同一异步 `KeyLock` 域 (`try_lock_*` 使用 `try_lock_owned`/`try_read_owned`, 回退异步等待), 移除独立 `SyncKeyLock`; `StandaloneBackend` 在 `key_validation=reject` 下写型 Lua 使用 `SlotLock::read + 去重升序 KeyLock` 与普通写共享互斥域, 默认 `warn` 兼容模式仍用 `SlotLock::write` 保护派生 key; 新增 `srv_script_02` 并发交替 `EVAL` RMW + `INCR` 160 次最终值精确且未声明 key 显式报错; 同步更新 `concurrency-and-backend.md` 与测试说明.
- Description: P0 校验稳定且业务不再依赖未声明派生 key 后, 将单机写型 Lua 从整槽 `SlotLock::write` 降级为 `SlotLock::read + 去重升序 KeyLock`, 恢复同 `{}` 不同 key 并发并保持与整槽操作互斥. 当前单机普通写使用 `sync_key_locks` 而异步 `key_locks` 为空, 必须统一锁域/锁序, 不能直接替换调用点. 单机是否强制单槽按产品定位选择: 严格仿真对齐集群; 兼容存量跨槽则只要求访问 key 全在 KEYS 并按 `(slot, key)` 全局顺序加锁.
- Plan:
  - 先统一单机同步/异步 key lock 锁表与顺序, 使普通写与 Lua 互相隔离
  - 切换单机写型 Lua 锁语义, 补 `SlotLock::read`/`KeyLock` 顺序, 整槽命令互斥与锁泄漏测试
  - 116 对照单机同 `{}` 不同 key 并发与混合写, 同步 specs/ADR
- Acceptance:
  - [x] 单机写型 Lua 与普通写同 key 严格互斥且无丢更新 (`srv_script_02` 并发 EVAL/INCR 160 次精确); 统一条带升序无 AB-BA 死锁
  - [x] 未声明 key 在严格模式下 100% 显式报错; 与整槽操作互斥; 锁释放仍在 apply 完成后
  - [x] 文档/specs 更新; 116 单机热点 `{}` 不同 key 并发与 P99 完整对照纳入 T21
- Related: `.agents/adr/0025-lua-cluster-key-contract-and-script-coalescing.md`, `src/server/locks.rs`, `src/server/backend.rs`, `src/server/script_batch.rs`, `src/server/specs/concurrency-and-backend.md`

### [T21] Lua 严格校验灰度切换与 P1 批内硬化

- ID: T21
- Status: Pending
- Priority: Medium
- Owner: AiKv `script` / `server` / `cluster` / 业务脚本
- Depends on: T18, T19, T20
- Description: 完成生产收口与 P1 边界硬化: 审计并补齐业务 Lua `KEYS` 声明与统一细粒度 hashtag, 清理低基数 `{chat}`/`{online}` 强制单槽热点, 观察 `script_key_warnings` 归零后将集群模板 `key_validation` 从 `warn` 切 `reject`; 为 `ClusterScriptCoalescer` 补 per-script 独立取消/deadline, 动态写集字节上限 (防短循环脚本生成超大 `StorageBatch` 触发 Raft EntryTooLarge), 慢脚本批内隔离与迁槽时逐槽剔除; 116 上补每 2 个 `{}`/4096 `{}` 与单机热点不同 key 的同会话多轮 P1/P16/P99/CPU 对照 (128 连接单热点已完成: `640 -> 17123 ops/s`, P99 `236.5 -> 17.9ms`).
- Acceptance:
  - [ ] 业务脚本审计完成, 集群模板 `script.key_validation="reject"` 且 `script_key_warnings` 归零, 16000 次派生 key 回归 0 丢失
  - [ ] 批内单脚本超时/SCRIPT KILL/超大写入集只回滚当前脚本且不触发 EntryTooLarge; 迁槽仅剔除受影响槽脚本
  - [ ] 116 完成每 2 个 `{}`/4096 `{}`/单机热点完整对照, 记录 P1/P16/P99/CPU/噪声, 0 协议错误; specs/ADR 更新
- Related: `.agents/adr/0025-lua-cluster-key-contract-and-script-coalescing.md`, `src/server/script_coalescer.rs`, `src/script/sandbox.rs`, `src/server/locks.rs`, 内部集群模板

### [T1] 集群读路径 CPU 优化

- ID: T1
- Status: Blocked
- Priority: Medium
- Owner: AiKv `server` / `cluster` / `engine`
- Started: 2026-12-21
- Depends on: 后续结构性网络/协议/调度优化方案立项
- Blocked reason: 当前路由/线性校验/只读覆盖层/连接 I/O 微优化最高仅获约 `+3.3%` (缓存 on), 无法达到预估 `>=15%`; perf 显示主要成本在 TCP/IP syscall,tokio 调度与分散用户态路径, 需要结构性改造而非继续微调.
- Measured improvement: 保留改动 `aikv:t1b` vs `aikv:p4` 同会话 116 A/B (`load_cpuset=12-23`, 8 读阶段, 0 协议错误): 缓存 on 几何均值 `1.033x` (真实提升约 `+3.3%`, p0 `1.015x` 约 `+1.5%`); 缓存 off `0.991x` (约 `-0.9%`, 噪声内无提升); P50/P99/P999 同量级. 早期 `t1` 缓存 off `0.945x` / on `0.998x`; `t1c` 连接快路径无收益且 P16 回退已回退.
- Description: P4 后集群读阶段 CPU 仍约 `800-1040% / 1200%`, 热缓存只是削弱 DB 层成本. 先在 116 上用 `perf record -g` 剖析 `get_1k_p1`, `hget_p1`, `hmget_p1`, `get_1k_p16` (缓存 off/on, `load_cpuset=12-23`), 量化 `authorize_slot`, `ensure_linearizable_read_for_slot`, `CommandEngine`, RESP 编解码与内存分配占比. 评估按 `DataGroup` 合批并发 P=1 读并复用单次线性一致就绪校验, 以及 `authorize_slot`/单键提取/响应编码快路径.
- Progress: 已实现稳定槽本地 Leader 的单次路由+`ClusterRaft` 句柄快路径 (`ClusterNode::local_leader_for_slot`), 复用同一次 raft 句柄完成线性一致读校验; 本地 185 项测试通过. 2026-12-21 116 同会话 A/B (`aikv:p4` vs `aikv:t1`, 8 读阶段, `load_cpuset=12-23`): 缓存 off 几何均值 `0.945x`, 缓存 on `0.998x` (p0 on `1.029x`), 0 协议错误; 未达到 `>=15%` 门槛, 暂不能判定完成.
- Review note (2026-12-24): `OpenRaft` 已在 `src/cluster/group_registry.rs` 启用 `enable_local_lease_read: Some(true)`, 且 `get_local_read_linearizer()` 内部已有 cached lease snapshot 快路径; 租约有效时不会进入 RaftCore oneshot, `try_await_ready()` 在 applied 追平时直接返回. 不建议自研 `AtomicU64` 租约截止时间与 applied 水位替代 OpenRaft 判定, 否则需重复实现 term/quorum ack/单调时钟/no-op barrier/完整 LogId 比较, 存在 stale read 风险; P1-1 降级为 profile 驱动, 优先减少外层路由重复查询或向上游提同步轻量 API, 不作首要任务.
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
- Priority: Low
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
- Priority: Low
- Owner: AiDb `sstable` / `manifest` / `compaction` / `db`
- Depends on: T2
- Review note (2026-12-24): 同意暂缓. WRITE6 中压实写入只占逻辑写约 13%, Blob/Manifest/GC 状态机投入与当前写放大不成比例; 仅当后续业务演进为 `>4 KiB` 高频覆写主导且实测 WA 明显升高时再立项.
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

### [T5] 无 WAL 模式可靠性收尾与内部集群默认开启 P0-1

- ID: T5
- Status: Completed
- Priority: High
- Owner: AiKv `cluster` / `.agents/tests` / deployment templates
- Description: 当前实现已完整落地, 2026-12-24 评审将其列为最高确定性 ROI. 补强集群强杀/重启黑盒故障矩阵后, 在内部集群部署模板显式开启 `cluster.disable_data_wal = true`; 二进制默认值与单机模式另行决策并更新配置测试/spec. 不再以旧全量 `>=1.03x` 单维门槛拦截, 改用内存 `-65%`, 去除冗余本地 WAL 写入/页缓存与故障矩阵作为转正依据, 同时记录全量 `1.009x`/写混合 `1.048x` 事实.
- Required matrix:
  - [x] 小 `snapshot_logs_threshold` 下 `kill -9`/重启覆盖: 已确认写入后强杀, follower 停机期间快照/purge 后重启, 双节点强杀, 槽迁移中途强杀 (`.agents/tests/resilience/test_cluster_wal_free_crash_matrix.py`)
  - [x] 快照安装与槽迁移中途强杀, 单节点与多节点重启及优雅停机重启; 修复 `Data/MetaStateMachine` 快照构建未更新 `current_snap` 导致落后 follower 无法安装最新快照的缺陷
  - [x] barrier 刷盘失败时日志保留且重试可恢复 (白盒) 与并发延迟回收/`pending_purges`/日志磁盘占用有界
  - [x] 全矩阵 0 丢数, 0 协议/lease 错误; 历史 2026-12-21 连续 3 次全量 24 阶段 (p0fix/p0fix2) 0 失败; 2026-12-24 新增故障矩阵 3 项与全量 resilience 9 项均通过; P999 单阶段受 host ±10-20% 波动影响, 与基线同量级 (严格同会话多轮对比纳入 T9/后续压测)
  - [x] `raft_durable_flush_failures`/`pending_purges`/`applied_lag_max` 告警与上界说明齐全
  - [x] 内部集群模板默认开启 (`cluster-6`/`cluster-3` TOML) 并更新配置/部署文档; 二进制默认与单机路径保持显式说明
- Notes: Raft 强一致语义为多数派强刷 (Leader + 至少 1 个 Follower), 仍只容忍单节点故障; `purge` 不得早于业务数据刷盘与位点持久化.
- Related: `.agents/adr/0019-cluster-wal-free-apply-with-flush-barrier.md`, `src/cluster/durable_barrier.rs`


### [T9] 集群强一致写路径 CPU 与日志提交优化

- ID: T9
- Status: Completed
- Priority: Medium
- Owner: AiKv `cluster` / `server` / `storage`
- Started: 2026-12-22
- Description: 保持默认 `cluster.raft_sync_log=true` 与 `SaveVote`/`TruncateAfter`/`Purge` 强屏障, `storage.disable_data_wal=false`, 二进制默认 `hot_cache_bytes=0`/`io_backend=posix` 不变, 降低 6 节点 RF=3 强一致写路径 CPU 与任务/分配开销: 每 `DataGroup` `512` 通道条带合批与 `DirectIndexed` 覆盖层精确回滚, 复制传输 `buffered(64)` 与请求/响应预分配 postcard 编码, `LogIoWorker` `try_send`/写批预分配/顺序热缓存追加/`Notify` 回调水位合并 (独立 `Signal` 回调逐条完成), `DataStateMachine` 小容量写批与栈上元信息编码, 慢日志后台 JSON 异步写出/限速/静态命令复用, 无锁快速路径锁获取.
- Measurements (2026-12-23, 116 `6x2C/2G` RF=3, balanced leaders, `raft_sync_log=true`, n=240k P1 / n=400k P16):
  - `aikv:opt15` vs `aikv:20261222-1`: SET P1 `21.77k` (`avg 5.703ms`, p99 `11.327ms`) vs `18.07k` (`avg 6.927ms`, p99 `16.319ms`); SET P16 `113.83k` (`avg 8.581ms`, p99 `24.959ms`) vs `113.86k` (`avg 8.758ms`, p99 `26.111ms`); GET P1 `106.1k` vs `136.3k`; 0 协议错误 (`MOVED:2` 探测重定向). 同会话 `opt14` 相对 `opt13` 两轮 P1 均值 `22.28k` vs `21.28k`/P16 持平.
  - 噪声结论: 116 同配置跨轮 P1 波动约 `±10-20%` (GET 同版本 `106k-136k`, `opt13/opt14` 单轮 `20.8k-22.8k`), 因此 `21.77k vs 18.07k` 不能单独证明 `+20%`; 可确认的是 P16 持平无退化, 强一致默认语义与协议错误零回归; 后续收益需同会话交替多轮 A/B 或 SSD 环境复测.
  - tmpfs (`/dev/shm`) SET P1 `39.8k` 与 `opt13` `43.4k` 显示 CPU 侧已具备 `30k+` 能力, 116 ext4 单次 `fdatasync` 约 `1.5-1.7ms` 是当前 P1 主瓶颈; Kvrocks 6 节点 RF3 异步对照 SET P1 `58.9k`, SET P16 `97.5k`.
  - 已否决并回退: 组级命令合并器, 串行/spawn 提交合批, follower append 合并, 传输 merge window, apply batcher, 延迟慢 follower 复制合批 (均无稳定收益或引入 P99/延迟回退).
- Acceptance:
  - [x] 强一致默认语义, 协议错误零回归, SET P16 与基线持平且高于 Kvrocks
  - [x] 白盒覆盖合批错误隔离/读己写/回滚, 覆盖层直写索引, `Signal` 合批回调, 写批精确容量与持久化恢复
  - [x] 116 6 节点 RF=3 复测完成 (T10 预零后 SET P1 `30.9-34.2k`, SET P16 `159-177k`, 0 协议/lease 错误); 多主机 SSD 与长期稳定性复测迁移至 T13 最低优先级
- Related: `.agents/adr/0021-cluster-strong-consistency-write-path-optimization.md`, `src/server/specs/cluster-backend.md`, `src/storage/specs/view-overlay-and-segments.md`, `src/cluster/specs/consensus-and-logdb.md`, `src/cluster/specs/rpc-and-routing.md`

### [T10] RaftLogDB WAL 预零预分配与 fallocate 物理验证 P0-2

- ID: T10
- Status: Completed
- Priority: High
- Owner: AiDb `wal` / `fs` / AiKv `cluster` / config
- Outcome (2026-12-24):
  - 116 ext4 微基准: sparse/仅 `fallocate` unwritten `fdatasync` 平均 `1.685-1.688ms` (无收益, 否决 fallocate-only 方案); `set_len`/`fallocate` 后写零预填充已写 extent 降至 `0.462ms` (约 `3.6x`), `set_len+预零` 与 `fallocate+预零` 等价 (`32MiB` 初始化约 `75-79ms`).
  - 实现: `PosixWritableFile::allocate` 使用安全 `write_all_at` 零填充并 `sync_all` (不引入 unsafe/不改 aidb-io 读边界); `DbOptions::wal_preallocate_size`; `WALManager` 在 open/rotate 后台预构造下一预零文件并通过 `rename` 接管, 轮转后旧文件截断至实际写入字节, close/drop 清理临时文件; `ClusterConfig::raft_wal_preallocate_bytes` 默认 `32 MiB` (`0` 禁用), 非 0 时联动 `max_wal_size`.
  - 6 节点 RF=3 116 同会话对照 (SET P1 n=240k / SET P16 n=400k, `raft_sync_log=true`): `wal_p0 22.29k` -> `wal_p32 30.90k`; `nowal_p0 22.82k` -> `nowal_p32 34.20k`; SET P16 `113.9k -> 159.2k` (`wal`) 与 `122.5k -> 177.1k` (`nowal`); SET P1 P99 `11.4ms -> 9.7ms`; 0 协议/lease 错误 (`MOVED:1` 探测). `raft_log_coalesce_us` 扫频 0/50/100/200/300us: 100us 约 `34.2k/176.8k` 与默认 0 (`34.2k/177k`) 同量级, 200/300us P16 回落, 默认保持 0.
- Acceptance:
  - [x] 116 微基准验证预分配对 `fdatasync` 延迟有稳定正收益 (`3.6x` 预零) 并否决 fallocate-only
  - [x] 预零 WAL 强杀/重开/轮转/零尾恢复/临时文件清理测试通过, 不弱化强刷语义, 32 MiB 默认且真实磁盘占用受控
  - [x] 6 节点 RF=3 复测 P1/P99/0 协议错误, P1/P16 大幅提升且 P99 改善, 无延迟回归
- Related: `.agents/adr/0022-raft-log-wal-prezero-preallocation.md`, `../AiDb/src/db/open.rs`, `../AiDb/src/common/fs.rs`, `../AiDb/src/wal/manager.rs`, `../AiDb/src/common/options.rs`, `src/cluster/raft_log_db.rs`

### [T11] DataDB 分层压缩 P0-3

- ID: T11
- Status: Completed
- Priority: High
- Owner: AiKv `storage` / `config` / build
- Outcome (2026-12-24):
  - 实现 `StorageConfig::bottommost_compression` (默认 `Lz4`) 与 feature 校验; `Cargo.toml` 默认启用 `zstd` feature; `build_cf_descriptors` 按实际 `max_levels` 生成 `L0-L1 None / L2..L(max-1) Lz4 / Lmax bottommost` 向量, 仅作用于 `MetaCF`/`SubkeyCF`; 新增白盒策略测试.
  - 116 对比 (独立 `key:0..18000`, 1KB 结构化载荷, 4MiB write buffer, 6 次 SAVE, 触发 1 次 L6 压实, 同镜像切换配置):
    - Lmax 压实输出: Lz4 `8,346,086 B` vs Zstd `5,799,396 B` (`-30.5%`), 总 SST (含 2 个未压实 L0) `14.60 MB -> 12.06 MB` (`-17.4%`); flush `6`, compaction `1`, write stall 均为 `0`.
    - 冷读 (重启后, `block_cache_bytes=8MiB`): GET P1 `42.4k -> 28.1k` (P99 `1.43 -> 2.13ms`); GET P16 `383k -> 339k` (P99 `2.13 -> 4.93ms`); SET P1 `23.8k -> 20.4k` (噪声/压实影响); 0 协议错误.
  - Decision: 冷 L6 读回退超过验收门槛, **默认保持 `Lz4`**; Zstd 作为显式 `bottommost_compression = "zstd"` opt-in (已默认编译 feature, 供磁盘成本优先场景).
- Acceptance:
  - [x] 配置校验与 feature 门控/默认构建通过, 更新 specs/测试
  - [x] 实际数据压缩比/磁盘与快照流量节省量化 (Lmax `-30.5%`, 总 SST `-17.4%`)
  - [x] 冷读/写 stall 评估完成: write stall 0, 但冷 L6 读吞吐/P99 回退, 因此默认不切换并保留显式 opt-in, 0 协议错误
- Related: `.agents/adr/0023-data-db-layered-bottommost-compression.md`, `src/storage/data_db.rs`, `src/common/config.rs`, `../AiDb/src/sstable/format.rs`, `../AiDb/src/common/options.rs`

### [T12] HotKeyCache 自适应旁路 P1-2

- ID: T12
- Status: Pending
- Priority: Low
- Owner: AiKv `storage` / `server` / benchmark
- Description: 现有 `HotKeyCache` 已有分片代际, TinyLFU 频率草图, 二次未命中准入与频率淘汰; 模板侧内存重配已拆分至 T17. 仅当线上/压测确认冷工作集开启缓存持续回退 `3%-5%` 且现有准入与模板关闭/容量调整不足以解决时, 再评估每分片轻量命中率窗口与低阈值降频/跳过回填, 避免对突发工作集误判; 若实现, 优先保持热路径开销可忽略并默认关闭或按模板配置.
- Review note (2026-12-24): 价值上限主要是回收冷工作集约 `3%-5%` 负收益; 热路径滑窗统计, 冷启动误判与阈值滞回增加复杂度, 优先级保持 Low, 以指标证据为触发条件.
- Acceptance:
  - [ ] 先量化未命中回填开销与命中率/HotKeyCache 新增成本; 若收益不足则保持现状或仅调整模板
  - [ ] 如实现: 自适应旁路不劣化热点点查吞吐/P99, 指标可解释, 默认关闭或按模板配置
  - [ ] 提供冷/热工作集与混合写对照数据, 若无稳定收益则不写代码
- Related: `src/storage/hot_cache.rs`, `src/storage/specs/hot-cache.md`, `.agents/adr/0020-sharded-hot-key-cache-with-commit-invalidation.md`

### [T13] 多主机 SSD 与长期稳定性复测

- ID: T13
- Status: Backlog
- Priority: Lowest
- Owner: AiKv `cluster` / `.agents/tests` / 运维环境
- Description: 后置到最低优先级. 待可访问的多主机 SSD 环境与排期具备后, 复测 T5/T9/T10 组合版本: 6 节点 RF=3 同会话交替多轮 P1/P16 吞吐, P99/P999, 0 协议/lease 错误, 长时间写入/快照/purge/轮转下的持久化水位与磁盘占用稳定性; 当前 116 单机 ext4 结果与 T5/T10 测试作为阶段基线, 不阻塞后续开发任务.
- Acceptance:
  - [ ] 多主机 SSD 上完成同会话多轮 A/B 并记录 P1/P16/P99/P999, 0 协议错误
  - [ ] 长时间稳定性 (多轮写入/快照/purge/WAL 轮转) 下内存/磁盘/持久化水位有界
- Related: `TODO.md` T5/T9/T10, `.agents/adr/0019-cluster-wal-free-apply-with-flush-barrier.md`, `.agents/adr/0022-raft-log-wal-prezero-preallocation.md`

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
- Review note (2026-12-24): 同意默认保持 `PosixFs`; `direct`/`io_uring` 仅在明确的内存压力/冷读工作集基准验证后显式开启, 不纳入近期默认开启计划.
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

### [T16] Lmax LZ4-HC 压缩预研

- ID: T16
- Status: Backlog
- Priority: Low
- Owner: AiDb `sstable` / `common` / benchmark
- Description: 当前 `CompressionType` 仅支持 `None/Lz4/Snappy/Zstd`, 且 `lz4_flex` 没有高压缩率 HC 编码器. LZ4-HC 输出仍为标准 LZ4 block 流, 可复用现有 `lz4_flex` 解码且保持磁盘格式兼容, 但需要新增 HC 编码依赖/配置/构建验证, 且底部压实 CPU 会上升. 先做独立预研, 与现成 Zstd opt-in 对比压缩比/压实 CPU/write stall, 未证明收益不引入依赖.
- Acceptance:
  - [ ] 在代表性数据上测 LZ4-fast, LZ4-HC (level 3/9), Zstd 的压缩比, 压实耗时/CPU 与读 P99
  - [ ] 如引入: 独立配置默认关闭, 通过格式兼容/构建/白盒测试并更新 specs; 否则记录否决结论
- Related: `../AiDb/src/sstable/format.rs`, `../AiDb/Cargo.toml`, `.agents/adr/0023-data-db-layered-bottommost-compression.md`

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
已完成: T5 无本地 WAL 故障矩阵与集群模板默认开启 / T9 强一致写路径 / T10 RaftLogDB WAL 预零预分配 (116 P1 30.9-34.2k, P16 159-177k) / T4 / T6
已完成: T11 DataDB 分层压缩 (默认 LZ4, Zstd opt-in) / AiDb Zstd 块编解码上下文复用 (4c435fe)
已完成: T14 RaftLogDB 关闭 Bloom 并保留 Lz4 (关闭压缩经 116 实测因 SST 膨胀 3.8x-6.2x 否决)
已完成: T18 Lua 严格 KEYS 校验与灰度 / T19 ClusterScriptCoalescer (116 热点 598 -> 4460 ops/s) / T20 单机/集群 KeyLock 统一
当前收口 (灰度与批内硬化): T21 业务脚本清理切 reject, per-script 取消/deadline/写集上限与 128 连接完整对照
并行 (配置/运营兑现): T15 内部模板 Lmax Zstd 分级启用与成本验证 / T17 T5 内存红利兑现与容器/缓存预算重配
中优先级 (profile 驱动): T1 集群读路径 CPU 优化 (Blocked, 结构性网络/协议改造)
低优先级 (条件触发): T12 HotKeyCache 自适应旁路 (仅实测冷工作集回退后)
预研/Backlog: T16 Lmax LZ4-HC 预研, T7 冷层对象存储 / T8 WAL 归档 PITR CDC (产品触发)
暂缓: T2 批量读 / T3 Blob 分离 (Blocked)
最低优先级 (最后执行): T13 多主机 SSD 与长期稳定性复测
```

## 5. 通用完成门禁

- 任一任务完成前必须补充或更新对应组件 `specs/<contract>.md`, `specs/<contract>-test.md`; 涉及架构取舍时更新 `.agents/adr/` 状态与说明.
- 白盒测试通过, `cargo clippy --all-targets --all-features -- -D warnings`, `cargo fmt --check`, `check_docs.py` 全绿; 非测试代码零 `unwrap`/`expect`/`panic`.
- 116 压测重复验证: 读/写对照使用 `load_cpuset=12-23` 容量口径, 同时保留标准 `12-15` 回归数据; 报告中区分压测端饱和与服务端容量.
- 默认配置变更必须有明确收益证据; 未达标特性保持默认关闭, 不提交临时开关或占位实现.
- 压测结论必须考虑 116 噪声: 同配置 P1 跨轮波动约 `±10-20%`, 单轮 P1 差值不能单独作为收益证明; 至少同会话交替多轮 A/B 并同时报告 P16/延迟/错误率与噪声区间, SSD 环境需另列.
