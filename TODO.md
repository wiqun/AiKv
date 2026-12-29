# AiKv / AiDb 优化 TODO

- 更新时间: 2026-12-29
- 范围: `AiKv` 主仓与上游 `../AiDb`
- 基线压测机: `bench-host` (`6x2C/2G` 集群, `v3.1-fixed`)
- 当前约定: 二进制默认保持 `raft_sync_log=true`, `replication_factor=3`, `hot_cache_bytes=0`, `io_backend=posix` 与单机 WAL 不变; 内部集群模板 `cluster-6`/`cluster-3` 显式开启 `disable_data_wal=true`; 所有默认变更与 opt-in 演进必须补齐故障矩阵与同会话多轮压测证据

## 1. 当前基线与核心锚点

- **强一致无本地 WAL 集群 (T5)**: 已落地 `DurableApplyBarrier` 后台异步刷盘屏障与延迟日志回收 (`ADR-0019`), `disable_data_wal` 二进制默认 `false`, 内部集群模板 `cluster-6`/`cluster-3` 显式开启; 6 节点内存峰值 `9.7 GB -> 3.0-3.1 GB` (`-65%`), `DataDB` 本地 WAL 写入 `0 B`, 写/混合阶段 p0 约 `1.048x`, 全量 24 阶段 p0 约 `1.009x`; 强杀/快照安装/双节点重启/迁槽中途强杀黑盒矩阵全绿, 0 丢数, 0 协议/lease 错误.
- **强一致写路径与 WAL 预零 (T9/T10/T14)**: 已落地 `512` 条带写合批, 复制流水线 `buffered(64)`, `RaftLogDB` `32 MiB` 预零预分配 (`ext4 fdatasync 1.685ms -> 0.462ms`, `3.6x`) 与关闭 Bloom 保留 Lz4 (`ADR-0021`, `ADR-0022`, `ADR-0024`). 116 6 节点 RF3 强一致 (`raft_sync_log=true`, `disable_data_wal=true`) 实测 `SET P1 = 34.20k` (P99 `9.7ms`), `SET P16 = 177.1k` (高于 Kvrocks 6 节点异步复制 `97.5k`), 0 协议/lease 错误.
- **Lua 集群声明式 KEYS 与跨连接合批 (T18/T19/T20)**: 已实现 `ScriptConfig::key_validation` (`allow`/`warn`/`reject`, 默认 `warn` 灰度) sticky fatal 校验, `ClusterScriptCoalescer` 按 `DataGroup` 跨连接合批与单机/集群统一 `KeyLock` 域 (`ADR-0025`). 116 3 节点 RF3 热点声明 key RMW: `raft_sync_log=true` 下 c=1 `486.6 ops/s`, c=32 `6775.1 ops/s` (P99 `7.87ms`), c=128 `17123.3 ops/s` (`26.8x`, P99 `17.92ms`); `raft_sync_log=false` 下 c=1 `706.7`, c=32 `10050.3`, c=128 `23134.7 ops/s` (P99 `20.0ms`), 0 协议错误; `reject` 下 16000 次未声明派生 key 100% 显式报错且 0 写入.
- **热缓存, 分层压缩与 I/O 适配 (T4/T6/T11)**: `HotKeyCache` (`ADR-0020`, 默认关闭, 内部模板按 `64 MiB` 启用, 单机读 `1.32-1.37x`, 集群读 `1.16x`); `DataDB` 分层压缩 `L0-L1 None / L2..L(max-1) Lz4 / Lmax bottommost` (`ADR-0023`, 默认保持 `Lz4`, `Zstd` opt-in 压实 `-30.5%` 但冷 L6 读回退) 及上游 `AiDb` Zstd 编解码上下文复用 (`4c435fe`); 外置 `aidb-io` (`DirectIoFs`/`IoUringFs`) cgroup 内存 `-73%` 但小工作集读回退, 默认保持 `PosixFs`.
- **低延迟与降本架构实践 (ADR-0026 / T22-T24)**: 已完成 `MetaRaft` 强刷隔离 + 定时 `sync_wal` (`T22`, 116 实测 `lsm_sync_false`: `SET c=1 +50%` 至 `864 rps / 1.10ms`, `Lua c=1 +68%`, `SET P1 +30%` 至 `23.9k`, `SET P16 +17%` 至 `158.3k`, `SIGKILL` 切主 `0` 丢数, 总 cgroup `937 MiB`), 以及 `2 DataReplica + 1 Witness` 轻仲裁副本 (`T24`, 116 实测 `est_keys -33.33%`, `compaction_written_bytes -56.0%`, 在线迁槽与单副本毁盘不断写均 `0` 丢失); 实测证伪 per-group `SegmentLogDB` (`T23`, `54 x 32 MiB = 1.73 GiB` 推高 cgroup 至 `2.15 GiB`), 保持 `lsm` 默认.
- **单引擎同步 `Ready`-Loop MultiRaft 基线 (ADR-0027 / T26-T40)**: 已彻底移除 `openraft` 与 `RaftLogDB`, 切换为唯一同步批驱动 MultiRaft 内核 (`RaftCore` + `ReadyDriver` + `NodeSharedWal` + 直通 `oneway_tx` + 无锁 `AtomicU64` 状态/租约 + `L1 Lz4` + 分片直链缓存零克隆发包 + 单键写零堆分配 + `JSON.SET $` 空写跳过 + CPU 感知后台 Flush/Compaction 并发度). `bench-host` (`6x2C/2G` ext4, `384 MiB` BlockCache, `Lz4`) 与 `Kvrocks 2.17.0` 异步复制对照: `aikv:t40` (`sync=false/50ms`) 较 `t36` 在 `json_set_p1 +85.3% (76.0k, 1.73x KVR)`, `get_1k_p16 +28.1% (401.3k, 1.11x KVR)`, `hset_p1 +25.3% (75.2k)`, `zrem_p1 +21.9% (24.6k)`, `blob15m_getrange +20.3% (31.4k, 2.93x KVR)`, `blob15m_setrange +14.2% (7.40k, 32.9x KVR)`, `GET 64B P16 +32.6% (1,310.6k, 2.47x KVR)`, `GET 64B P1 +12.3% (198.7k, 2.99x KVR)`, `SET 64B c=1 +7.7% (1,536 rps / p50 0.583ms)`, `SET 64B P16 max -41.9% (361.8k, 2.49x KVR)`, `evalsha_light_p1 +6.8% (38.5k, 1.04x KVR)`, `hgetall_p1 (50.0k, 1.04x KVR)`, `mixed_rw_80_20 +10.2% (68.0k, 1.25x KVR)`, 3 轮中位数 `hget_p1 +12.9% (79.7k, 1.06x KVR)`, `hdel_p1 +7.4% (18.6k)`, `setbit_p1 67.8k (1.38x KVR)`, 全场景 `errors=0`, `write_stalls=0`, `cgroup -55.9%` vs KVR.
- **文档, 门禁与镜像基线**: `.agents/adr/0019`..`0027`, 组件 specs, `INFO`/metrics 规格与 `check_docs.py` 已同步; 已推送基线镜像 `registry.example.invalid/test/aikv:20261224-1` 与 `latest` (`aikv=4a90c6d3`, `aidb=427dff1b`).

## 2. Current Priorities

### [T35] 修复无锁 `LeaseRead` 心跳续租漏刷, 发包时刻 $t_0$ 锚定与 `JSON.SET` `WRONGTYPE` 漏洞 P0

- ID: T35
- Status: Completed
- Priority: High
- Owner: AiKv `cluster` / `engine` / `server`
- Depends on: T34, ADR-0027
- Outcome (2026-12-29):
  1. **修复 `LeaseRead` 心跳续租漏刷 (`src/cluster/ready_apply.rs`, `src/cluster/ready_driver.rs`)**: 收到 `AppendResp` 或内部租约命中时即使 `ReadyBatch::is_empty()` 也调用 `mg.refresh_lease()`, 防止静默期租约过期回退排队;
  2. **修复租约时间锚点隐患 (`src/cluster/raft_core.rs`, `src/cluster/raft_core_handlers.rs`)**: 经 `read_ctx` 最高位 (`LEASE_SEND_CTX_BIT`) 携带单调 `send_ms` (零线格式变更), 租约严格锚定 **Leader 发包时刻 `t0`** 并保持保守 `lease_ticks = election_min_ticks / 2` (含 `10ms` 安全余量), 延迟到达的过期 `AppendResp` 绝不能虚增租约;
  3. **修复 `JSON.SET key $` 绕过 `WRONGTYPE` 漏洞 (`src/engine/json/write.rs`)**: 根路径快路径补回 `load_typed_meta(DataType::Json)` 仅查 `MetaCF` 类型头 (仍跳过 `SubkeyCF` 与旧 DOM 解析), 非 JSON 键严格返回 `Error::WrongType`;
  4. **补齐空写线性一致守卫 (`src/server/cluster_coalescer.rs`)**: `execute_direct` 与 `execute_group_batch` 空写提前返回均补回无锁 `LeaseRead` 校验.
- Acceptance:
  - [x] 白盒回归 `json_set_root_rejects_wrongtype_and_preserves_existing_key`, `ready_loop_t35_delayed_append_resp_does_not_extend_lease`, `ready_loop_t35_silent_heartbeat_renews_lease_and_stepdown_clears` 全绿
  - [x] 保持保守 `election_min_ticks / 2`, `fmt`, `clippy -D warnings`, 全量白盒与 `check_docs.py` 全绿
- Related: `src/cluster/raft_core.rs`, `src/cluster/raft_core_handlers.rs`, `src/cluster/ready_apply.rs`, `src/cluster/ready_driver.rs`, `src/engine/json/write.rs`, `src/server/cluster_coalescer.rs`

### [T36] `JSON.GET` 流式零 DOM 投影优化 (`stream_proj`) P1

- ID: T36
- Status: Completed (实现与等价 Fuzz 通过; `bench-host` 证实 `json_get_p1` 已触及 `~72k-79k` 点查网络/引擎墙, 非 DOM 解析瓶颈)
- Priority: High
- Owner: AiKv `engine`
- Depends on: T35
- Outcome (2026-12-29):
  - 新增 `src/engine/json/stream_proj.rs` (`516` 行, 零 `unsafe`/零 `unwrap`/零新依赖) 并在 `src/engine/json/read.rs` 接入 `$[*]['f1','f2',...]` 与 `$.a.b` 流式零 DOM 快路径;
  - 严格执行固定槽位护栏: 每对象按选择器下标填槽, 重复键与重复选择器均取末值/对齐 `extract`, 缺失字段补 `""`, 最后按选择器顺序输出; 遇 `\uXXXX` 转义, 浮点/指数/`-0`, 嵌套对象/数组或复杂过滤表达式透明回退 `extract`.
  - 白盒 `engine::json` `5/5` 全绿 (含 200 组随机乱序/重复键/缺失字段/非对象跳过 Fuzz 等价测试).
- Verification (`bench-host`, `6x2C/2G` ext4, `384 MiB` BlockCache, `Lz4`, `aikv:t36`, 全场景 `errors=0`):
  - **`T35` + `T36` 合并收益 (`AF` vs `T34`)**: `zadd_p1 67.5k -> 77.0k (+14.2%)`, `blob15m_getrange_p1 26.3k -> 29.8k (+13.5%, 2.78x KVR)`, `mixed_rw_50_50 45.1k -> 47.3k (+4.8%)`, `mixed_rw_80_20 66.3k -> 67.6k (1.24x KVR)`, `hgetall_p1 48.5k -> 50.8k (1.06x KVR)`, `zrangebyscore_p1 61.5k -> 63.9k (1.11x KVR)`, `GET 64B P16 = 782.8k (1.48x KVR)`, `SET 64B P1 = 49.6k (1.12x KVR)`;
  - **资源占用**: `data_disk = 371.5 MiB` (`-44.9%` vs Kvrocks `674.8 MiB`), `总磁盘 = 587.5 MiB` (`-91.9%` vs Kvrocks `7,292.8 MiB`), `cgroup_post = 3,877.0 MiB` (`AF`, `-56.6%`) / `3,450.7 MiB` (`AT`, `-61.3%`);
  - **诚实归因**: `json_get_p1` 为 `71.5k -> 71.8k` (`+0.4%`, `0.78x KVR`), 与同会话 `get_1k_p1` (`65.9k`), `hget_p1` (`75.1k`), `zadd_p1` (`77.0k`) 处于同一 `~66k-79k` 平台, 证明单键点查已触及当前 `P=1` 路径/压缩/调度天花板, 而非 `serde_json` DOM 解析瓶颈.
- Acceptance:
  - [x] 白盒覆盖乱序键, 重复键, 重复选择器, 缺失字段, `\uXXXX` 转义, `-0`/浮点回退, 空数组与非数组根对象, 200 组随机 Fuzz 与 `extract` 100% 逐字节一致
  - [x] `fmt`, `clippy -D warnings`, `check_docs.py` 全绿, `stream_proj.rs` `516` 行 (`<= 800`), 全场景 `errors=0`
  - [ ] `json_get_p1 >= 110k` (未达标: 实测 `71.8k`, 根因系集群 `P=1` 点查天花板而非 JSON DOM, 后续需结合 `get_1k_p1`/`hget_p1` 整体读路径分析)
- Related: `src/engine/json/stream_proj.rs`, `src/engine/json/read.rs`, `src/engine/json/path.rs`, `src/engine/json/mod.rs`

### [T38] [观察 / 高稳定性风险] `ReadyDriver` 直管 `mio` 非阻塞 TCP

- ID: T38
- Status: Backlog (高稳定性/滚动升级风险, 暂不盲目实施)
- Priority: Low
- Owner: AiKv `cluster` / `server`
- Depends on: T35, ADR-0027
- Risk warning (2026-12-29):
  - **慢节点反压雪崩**: 若单个 Follower 黑洞/卡死致发送缓冲满, 手写 `mio` 循环一旦阻塞或膨胀将拖死同线程 `MetaRaft` 与全部 16 组心跳引发全集群雪崩切主;
  - **运维与滚动升级破坏**: 拆端口破坏现有 `aikv.toml`/Service/防火墙; 复用端口需握手分流, 破坏滚动升级兼容.
- Guardrails (若未来重启评估): 必须复用单端口 + 严格有界发送队列超限即断连重连 (由 Raft 重传兜底) + 混沌网络黑洞压测全绿.
- Related: `.agents/adr/0027-ready-loop-multiraft-and-shared-wal.md`, `src/cluster/ready_driver.rs`, `src/cluster/ready_apply.rs`, `src/cluster/ready_net.rs`, `src/cluster/rpc.rs`

### [T21] Lua 严格校验灰度切换与 P1 批内硬化

- ID: T21
- Status: In Progress (3/4 批内硬化已落地全绿; 第 4 项默认 `warn -> reject` 被 5 个真实动态派生键业务剧本阻塞, 须先改造上游业务脚本后切换)
- Priority: High
- Owner: AiKv `script` / `server` / `cluster` / 业务脚本
- Depends on: T18, T19, T20
- Outcome (2026-12-29):
  - **已落地并全绿 (零业务破坏风险)**:
    1. **动态写集字节上限 (`src/storage/view.rs`, `src/script/sandbox.rs`, `src/script/sandbox_batch.rs`)**: `TxOverlay` O(1) 维护 `approx_write_bytes`, 单脚本上限 `4 MiB` (`ERR` 仅回滚本条), 整批上限 `8 MiB` (`TRYAGAIN` 仅回滚溢出条), 杜绝短循环触发 Raft `EntryTooLarge`;
    2. **单脚本独立超时/取消隔离 (`src/script/sandbox_batch.rs`, `src/script/sandbox.rs`)**: 拆分 `sandbox_batch.rs` (`sandbox.rs` 降至 `< 700` 行), `BatchEvalItem` 新增 `deadline`/`cancel`, 任一脚本取消/超时/超限仅回滚自身 savepoint, 同批健康同伴正常提交;
    3. **迁槽逐槽剔除 (`src/server/script_coalescer.rs`)**: 获锁就绪后逐槽复核 `authorize_slot`, 提交瞬态撞 `Ask`/`Moved`/`TryAgain` 时仅剔除受影响槽位脚本并重试剩余健康脚本.
  - **第 4 项 (`key_validation` 默认切 `reject`) 阻塞证据**: 试切默认 `Reject` 立即触发 `.agents/tests/functional/` `5/46` 业务剧本失败 (均为运行时动态拼装未声明派生键, 强切将直接中断线上业务):
    - `test_chat_queue_overflow_ltrim_mset_and_monotonic_ack` (`GET` 派生键)
    - `test_chat_device_ttl_zpopmin_eviction_and_roam_expire` (`dev_prefix .. popped[i]`)
    - `test_pagination_chunked_zset_hash_cursor_and_idempotency` (`z_prefix/h_prefix .. ':' .. block_idx`)
    - `test_timeseq_three_tier_segment_auto_split` (`prex .. ':seg:' .. seg_id` / `':id:' .. bucket`)
    - `test_timeseq_backfill_below_max_ts_no_split_and_delete` (`ZREVRANGE` 派生键)
    - 默认保持 `ScriptKeyValidation::Warn` (合规模板仍可显式设 `script.key_validation="reject"`).
- Acceptance:
  - [x] 批内单脚本超时/取消/超大写入集 (`4 MiB` / `8 MiB`) 仅回滚当前脚本且不触发 `EntryTooLarge` (`scr_t21_batch_isolation_cancel_deadline_and_write_limit` 全绿)
  - [x] 迁槽仅剔除受影响槽脚本, 不连坐同组其余槽
  - [ ] 业务脚本完成派生键审计与 `KEYS` 改造后, 观察 `script_key_warnings == 0` 再将默认/模板 `script.key_validation` 切 `reject`
- Related: `.agents/adr/0025-lua-cluster-key-contract-and-script-coalescing.md`, `src/server/script_coalescer.rs`, `src/script/sandbox.rs`, `src/script/sandbox_batch.rs`, `src/storage/view.rs`

### [T15] 内部模板 Lmax Zstd 分级启用与成本验证

- ID: T15
- Status: Pending
- Priority: Medium
- Owner: 运维模板 / AiKv `storage` / benchmark
- Depends on: T11
- Description: T11 已支持 `bottommost_compression="zstd"` 且默认构建启用 zstd feature, 二进制默认保持 `Lz4`. 仅对磁盘/快照容量成本敏感, `BlockCache`/`HotKeyCache` 覆盖率高且可接受冷 L6 解压代价的内部模板显式开启 Zstd, 不作全局默认. 注意 `-30.5%` 是 Lmax 压实输出节省, 快照/迁槽端到端收益取决于实际传输的层级文件分布; 3 副本放大绝对节省字节而非节省百分比.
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

## 3. Backlog 与 Blocked / 危险否决项

### [T37] [DANGEROUS / 不处理] `ClusterScriptCoalescer` 条带级分车道并发

- ID: T37
- Status: Rejected (Dangerous — 标记危险, 明确不处理)
- Priority: None
- Owner: AiKv `server` / `script`
- Rejection reason (2026-12-29):
  - **业务数据安全风险 (致命)**: `ScriptConfig::key_validation` 默认为 `warn` (`allow`/`warn` 模式允许 Lua 脚本读写未在 `KEYS` 中声明的派生键). 现有按 `DataGroup` 单队列 `in_flight` 串行机制兜底保护了同组脚本对未声明派生键的原子 RMW; 若改为按声明 `KEYS` 条带并发, 不同条带的脚本将同时无锁竞争未声明派生键, 直接引发丢更新 (Lost Update) 与发号/状态机静默错乱;
  - **重 Lua 合批稀释风险**: 在 `script_worker_threads = 1` 下盲目拆车道会稀释重 Lua 合批并抬高 P99; 保持现有 `per-DataGroup` 单队列串行模型不变, 仅按 `T21` 推进 `key_validation="reject"` 灰度与批内硬化.
- Related: `src/server/script_coalescer.rs`, `src/script/validate.rs`, `TODO.md` T21

### [T1] 集群读路径 CPU 优化

- ID: T1
- Status: Blocked
- Priority: Medium
- Owner: AiKv `server` / `cluster` / `engine`
- Started: 2026-12-21
- Depends on: 后续结构性网络/协议/调度优化方案立项
- Blocked reason: 当前路由/线性校验/只读覆盖层/连接 I/O 微优化最高仅获约 `+3.3%` (缓存 on), 无法达到预估 `>=15%`; perf 显示主要成本在 TCP/IP syscall, tokio 调度与分散用户态路径, 需要结构性改造而非继续微调.
- Summary & Evidence: 已保留 `local_leader_for_slot`, `Dispatcher::dispatch` 单次 `lookup_bytes` 与单层 `execute_readonly_meta` 优化 (116 A/B 缓存 on `1.033x`, off `0.991x`, 0 协议错误); 连接 `try_read_buf`/`try_write` 原型 (`t1c`) 因 P16 回退已回退; `OpenRaft` 已开启 `enable_local_lease_read`, 不建议自研原子租约替代 OpenRaft 判定.
- Acceptance:
  - [x] 116 上输出可复现的 `perf` 热点报告并确认首要瓶颈
  - [x] 读合批或快路径优化保持切主后线性一致, 连接内顺序, `MOVED`/`ASK`/`TRYAGAIN`, 多组 pipeline 顺序
  - [ ] 集群 8 个读阶段容量口径 QPS 较 P4 提升 `>=15%`, 单请求 CPU 降低 `>=15%`, P99 不劣化, 0 协议错误 (当前仅约 `+3.3%`, 未达标)
- Related: `src/server/cluster_backend.rs`, `src/cluster/node.rs`, `src/cluster/route.rs`, `src/engine`

### [T2] AiDb ADR-0019 批量读接入读路径

- ID: T2
- Status: Blocked
- Priority: Low
- Owner: AiDb `db` / `sstable` / `compaction` / `common`
- Started: 2026-12-21
- Blocked reason: 优化后默认同步 `PosixFs` 稳定指令级复测仍为低个位数中性成本 (`hmget_p1 +1.62%`, `hgetall_p1 +1.45%`, 写 `-0.87%`), 同步单线程 `pread` 无法提供批量队列深度收益; 保留实现等待大冷工作集下 Direct I/O/`io_uring` 真实收益或调整验收口径.
- Related: `../AiDb/.agents/adr/0019-batch-read-fs-and-direct-io-adapter.md`, `../AiDb/src/common/fs.rs`, `../AiDb/src/sstable`

### [T3] AiDb ADR-0018 Blob 分离与 GC 最小闭环

- ID: T3
- Status: Blocked
- Priority: Low
- Owner: AiDb `sstable` / `manifest` / `compaction` / `db`
- Depends on: T2
- Blocked reason: 116 WRITE6 实测压实写入仅占逻辑写约 `13%` (总 WA `1.787x`), Blob/Manifest/GC 复杂度与当前 1 KiB 负载收益不成比例; 仅当未来业务演进为 `>4 KiB` 高频覆写主导且实测 WA 显著升高时再立项.
- Related: `../AiDb/.agents/adr/0018-blob-value-separation-and-gc.md`

### [T12] HotKeyCache 自适应旁路

- ID: T12
- Status: Pending
- Priority: Low
- Owner: AiKv `storage` / `server` / benchmark
- Description: 仅当线上/压测确认冷工作集开启缓存持续回退 `3%-5%` 且模板关闭/容量调整不足以解决时, 再评估分片轻量命中率窗口与旁路策略; 价值上限有限, 以指标证据为触发条件.
- Related: `src/storage/hot_cache.rs`, `.agents/adr/0020-sharded-hot-key-cache-with-commit-invalidation.md`

### [T16] Lmax LZ4-HC 压缩预研

- ID: T16
- Status: Backlog
- Priority: Low
- Owner: AiDb `sstable` / `common` / benchmark
- Description: 先与现成 `Zstd` opt-in 独立对比压缩比, 压实 CPU 与读 P99, 未证明显著收益不引入新编码依赖.
- Related: `../AiDb/src/sstable/format.rs`, `.agents/adr/0023-data-db-layered-bottommost-compression.md`

### [T7] AiDb Lmax 冷层对象存储

- ID: T7
- Status: Backlog
- Priority: Low
- Owner: AiDb / 外置 `aidb-cloud`
- Description: 产品 TCO/冷数据比例需求触发后立项 (`FileMetaData`/`VersionEdit` 存储类别, 同步 `ColdObjectStore`, 有界本地只读缓存与 `aidb-cloud` 适配器).
- Related: `../AiDb/.agents/adr/0020-lmax-cold-tier-object-store.md`

### [T8] AiDb WAL 归档 / 增量 PITR / CDC

- ID: T8
- Status: Backlog
- Priority: Low
- Owner: AiDb `wal` / `manifest` / `db`
- Description: 产品/运维需求触发后分期实现; 集群模式基于 `RaftLogDB` 与跨组快照屏障, 不依赖 `DataDB` 本地 WAL.
- Related: `../AiDb/.agents/adr/0021-wal-archive-pitr-cdc.md`

### [T13] 多主机 SSD 与长期稳定性复测

- ID: T13
- Status: Backlog
- Priority: Lowest
- Owner: AiKv `cluster` / `.agents/tests` / 运维环境
- Description: 待可访问的多主机 SSD 环境具备后, 对 T5/T9/T10/T22/T23 组合版本做同会话多轮 P1/P16/P99/P999 与长时间稳定性复测.
- Related: `TODO.md` T5/T9/T10/T22/T23, `.agents/adr/0019-cluster-wal-free-apply-with-flush-barrier.md`, `.agents/adr/0022-raft-log-wal-prezero-preallocation.md`, `.agents/adr/0026-memory-quorum-multiraft-fast-log-and-witness.md`

## 4. 依赖与建议顺序

```text
已完成归档 (见 §5): T4-T6 / T9-T11 / T14 / T18-T20 / T22-T34 (单引擎 ReadyLoop 已落地, 27 项全命令矩阵反超/持平 Kvrocks 19 项, data_disk -44.4%, 总磁盘 -91.8%, 内存 -57.8%)

当前 P0 优先 (全面反超 Kvrocks 剩余短板):
  -> T35 修复无锁 LeaseRead 心跳续租漏刷 Bug 与保守租约窗收敛 (立竿见影翻转全系读/ZADD/HSET/mixed_rw_50_50)
  -> T38 ReadyDriver 直管 mio 非阻塞 TCP 消除 ConsensusRuntime 热路径转发 (跨线程 6->2 跳, 2C 容器精确 2 线程 1:1 匹配, 全部真实写 P=1/c=1 全面反超 Kvrocks)

当前 P1 专项短板收口与生产硬化 (T35 后可并行):
  -> T36 JSON.GET 流式零 DOM 投影 (serde::de::Visitor 消除 BTreeMap 分配, 冲 110k-150k+)
  -> T21 Lua 严格校验业务切 reject 与 P1 批内硬化

当前 P2 运营兑现:
  -> T15 内部模板 Lmax Zstd 灰度 / T17 T5 内存红利容器与缓存重配 (并行)

低优先级 / 观察 / 阻塞 / 否决:
  -> Rejected (Dangerous): T37 ClusterScriptCoalescer 条带级并发 (未声明派生键并发丢更新风险, 明确不处理)
  -> Blocked: T1 集群读 CPU (由 T35/T38 结构性推进) / T2 批量读 / T3 Blob 分离
  -> Backlog: T12 HotKeyCache 自适应旁路 / T16 LZ4-HC / T7 冷层对象存储 / T8 WAL 归档 PITR CDC / T13 多主机 SSD 复测
```

## 5. 已完成任务归档

| ID | 名称 | 完成日期 | 核心结果与 116 实测锚点 | 关联 ADR |
| :--- | :--- | :--- | :--- | :--- |
| `T4` | 热缓存自适应与混合负载验收 | 2026-12-24 | 二进制默认 `0`, 内部部署模板按 `64 MiB` 启用; `HMGET/HGET/ZSCORE 1.8-2.2x`, 单机读 `1.32-1.37x`, 集群读 `1.16x`, 混合写 p0 `1.02x` | [ADR-0020](./.agents/adr/0020-sharded-hot-key-cache-with-commit-invalidation.md) |
| `T5` | 无本地 WAL 集群可靠收尾与模板默认 | 2026-12-24 | `DurableApplyBarrier` + 黑盒强杀/快照/双节点重启/迁槽矩阵全绿; 6 节点内存峰值 `9.7 GB -> 3.0-3.1 GB` (`-65%`), `DataDB` WAL `0 B`; 内部集群模板默认开启 | [ADR-0019](./.agents/adr/0019-cluster-wal-free-apply-with-flush-barrier.md) |
| `T6` | AiDb Direct I/O / `io_uring` 外置适配层 | 2026-12-24 | `aidb-io` 落地并接入 `DataDB`/`RaftLogDB`, cgroup 内存 `-73%` (`119.9 -> 31.6 MiB`) 但 86 MiB 工作集读回退, 默认保持 `PosixFs` | `../AiDb/.agents/adr/0019-batch-read-fs-and-direct-io-adapter.md` |
| `T9` | 集群强一致写路径 CPU 与日志提交优化 | 2026-12-24 | 512 条带合批, `DirectIndexed` 覆盖层, `buffered(64)` RPC 与 `LogIoWorker` 水位合并; 强一致默认语义不变, P16 高于 Kvrocks | [ADR-0021](./.agents/adr/0021-cluster-strong-consistency-write-path-optimization.md) |
| `T10` | `RaftLogDB` WAL 预零预分配 | 2026-12-24 | 32 MiB 活跃 WAL 预零 + 后台预构造 (`ext4 fdatasync 1.685ms -> 0.462ms`, `3.6x`); 116 6 节点 RF3 `SET P1 34.2k`, `P16 177.1k`, P99 `9.7ms` | [ADR-0022](./.agents/adr/0022-raft-log-wal-prezero-preallocation.md) |
| `T11` | `DataDB` 分层压缩 | 2026-12-24 | 支持 `L0-L1 None / 中间层 Lz4 / Lmax bottommost`; `Zstd` Lmax `-30.5%` 但冷 L6 读回退 (`42.4k -> 28.1k`), 默认保持 `Lz4`, `Zstd` opt-in | [ADR-0023](./.agents/adr/0023-data-db-layered-bottommost-compression.md) |
| `T14` | `RaftLogDB` 关闭 Bloom 并保留 Lz4 | 2026-12-24 | 关闭压缩导致 SST 膨胀 `3.8x-6.2x` 被否决; 仅关 Bloom 留 Lz4, 6 节点写无回退, 白盒全绿 | [ADR-0024](./.agents/adr/0024-raft-logdb-bloom-off-keep-lz4.md) |
| `T18` | Lua 集群声明式 `KEYS` 严格校验与灰度 | 2026-12-24 | `ScriptConfig::key_validation` (`allow`/`warn`/`reject`, 默认 `warn`), sticky fatal 校验禁止 `pcall` 吞错; 116 `reject` 16000 次派生 key 100% 报错且 0 写入 | [ADR-0025](./.agents/adr/0025-lua-cluster-key-contract-and-script-coalescing.md) |
| `T19` | 集群写型 Lua 跨连接共识合批 | 2026-12-24 | `ClusterScriptCoalescer` 按 `DataGroup` 合批; 116 热点 RMW `sync=true` c=32 `6775`, c=128 `17123 ops/s` (`26.8x`, P99 `17.9ms`); `sync=false` c=128 `23135 ops/s` | [ADR-0025](./.agents/adr/0025-lua-cluster-key-contract-and-script-coalescing.md) |
| `T20` | 单机与集群 Lua 锁语义统一 | 2026-12-24 | 统一单机/集群异步 `KeyLock` 域, `reject` 模式单机写型 Lua 降级 `SlotLock::read + 升序 KeyLock`, 并发 `EVAL`+`INCR` 0 丢失 | [ADR-0025](./.agents/adr/0025-lua-cluster-key-contract-and-script-coalescing.md) |
| `T22` | `MetaRaft` 强刷隔离与 `Memory-Quorum` 基线 | 2026-12-28 | `META_GROUP_ID` 无条件强制 `sync=true` + 定时 `sync_wal`; 116 `lsm_sync_false` (`50ms`) `SET c=1 +50% (864 rps / 1.10ms)`, `Lua c=1 +68%`, `P1 23.9k (+30%)`, `P16 158.3k (+17%)`, `SIGKILL` 切主 `0` 丢数, cgroup `937 MiB` | [ADR-0026](./.agents/adr/0026-memory-quorum-multiraft-fast-log-and-witness.md) |
| `T23` | 共识写路径去跳与分段日志验证 | 2026-12-28 | `AppendWorkerPool` 低并发自适应直通 + per-group `SegmentLogDB` 本机 `append p50` 快 `6.3x` (`3us`), 但 116 实测 `54 x 32 MiB = 1.73 GiB` 推高 cgroup 至 `2.15 GiB` 并劣化 P1/P99; 保持 `lsm` 默认, 后续转向节点级共享单 WAL (`ADR-0027`) | [ADR-0026](./.agents/adr/0026-memory-quorum-multiraft-fast-log-and-witness.md) |
| `T24` | `DataGroup` `Log-Only Witness` 轻仲裁副本 | 2026-12-28 | `2 DataReplica + 1 Witness` + 零业务写状态机 + `WitnessMeta` 零 SST 快照 + 调谐器 `DataReplica >= 2` 护栏; 116 实测 `est_keys -33.33%`, `compaction_written_bytes -56.0%`, 在线迁槽与毁盘不断写 `0` 丢失 (同名空盘重入另立 `T25`) | [ADR-0026](./.agents/adr/0026-memory-quorum-multiraft-fast-log-and-witness.md) |
| `T25` | 同名节点原地全盘抹空后 `MetaRaft` 自动收敛 | 2026-12-28 | 锁定 `openraft 0.10.2` 默认 `allow_log_reversion=false` 导致冲突活锁; 开启 `allow_log_reversion: Some(true)` + 6 场景白盒回归; 116 实测 Voter (`n3`) 与 Learner (`n4`) 清盘重启均 `1.01s` 恢复 `cluster_state:ok` (`16384` 槽) | [ADR-0026](./.agents/adr/0026-memory-quorum-multiraft-fast-log-and-witness.md) |
| `T26` | 清理 per-group 分段日志与共识引擎解耦 | 2026-12-28 | 移除 `SegmentLogDB` 实验代码; 新增静态派发 `GroupHandle`/`GroupMetrics` (`src/cluster/consensus.rs`), 解耦上层全部控制/路由/迁槽/调谐模块 (`server/engine/script/storage` 0 改动) | [ADR-0027](./.agents/adr/0027-ready-loop-multiraft-and-shared-wal.md) |
| `T27` | 节点级共享单预零顺序 WAL (`NodeSharedWal`) | 2026-12-28 | 全组共享 `8 MiB` 预零段 + 后台预零备文件 + `ftruncate` 秒开防阻塞 + 单线程 `aikv-wal-purge` + `META_GROUP_ID`/`vote` 强刷 + 长尾重写 + `DurableApplyBarrier` 延迟裁剪; 4 项白盒全绿 | [ADR-0027](./.agents/adr/0027-ready-loop-multiraft-and-shared-wal.md) |
| `T28` | 同步 `Ready`-Loop 批驱动 MultiRaft 内核 | 2026-12-28 | 纯同步无 `unsafe` `RaftCore` + 2 分片 `ReadyDriver` + 乐观流水线 + `emitted_index` 去重 + `StateProbe` 防抖 + 跨组单帧 `MultiRaftBatch`; 本机 `c=1 125 us (2.3x)`, 116 `SET P16 237.7k (2.44x Kvrocks)`, `P1 36.1k (+45%)`, cgroup `1,163 MiB` | [ADR-0027](./.agents/adr/0027-ready-loop-multiraft-and-shared-wal.md) |
| `T29` | `ReadyLoop` 全量白盒/黑盒 Go/No-Go 门禁 | 2026-12-29 | 修复 `ReadyLoop` 指标上报, 重启/降级自指向与 `seed_applied_state` 3 项真实缺陷; `functional/` `46/46`, `resilience/` `9/9` + `witness=1` `6/6` 全绿; 116 `SET P16 237.2k`, `SIGKILL 0/500`, `MIGRATE OK` | [ADR-0027](./.agents/adr/0027-ready-loop-multiraft-and-shared-wal.md) |
| `T30` | 移除 `openraft` 与单引擎文档契约收口 | 2026-12-29 | `Cargo.toml` 移除 `openraft`, 净删 13 文件 `6,334` 行旧双轨代码, 修复 `Learner` 首包复制死锁与 `with_route_store`; 默认 `sync=true`/`RF=3` 不变, 全部白盒与黑盒全绿 | [ADR-0027](./.agents/adr/0027-ready-loop-multiraft-and-shared-wal.md) |
| `T31` | `ReadyLoop` 在线迁槽载荷应用 | 2026-12-29 | 新增 `WalRecordKind::EntrySlotControl = 8` 保持 `DataBatch` 零拷贝; 抽取 `slot_apply.rs`, `heavy_op_inflight` 异步卸载不阻塞同分片 `MetaRaft`; 4 项专项白盒全绿 (`MIGRATE_MISSING=0`) | [ADR-0027](./.agents/adr/0027-ready-loop-multiraft-and-shared-wal.md) |
| `T32` | `ReadyLoop` 流式快照与崩溃安全安装 | 2026-12-29 | 复用 `ChannelKind::Snapshot` `4 MiB` CRC32C (`ReadyFullSnapshot`/`WitnessMeta`); 接收端先预检任期 -> 落 `DataDB` + 无 WAL 屏障 -> 同步强刷 `NodeSharedWal` 后才 ack; 空盘 `100` 键流式追平全绿 | [ADR-0027](./.agents/adr/0027-ready-loop-multiraft-and-shared-wal.md) |
| `T33` | `ReadyLoop` 极低延迟热路径优化 | 2026-12-29 | 直通 `oneway_tx` 少 4 跳 + 移除易失 `committed_index` 每笔落盘 + `fast_state: AtomicU64` + `500us` 自旋 + `2C` 单线程收敛; 116 `SET P1 49.5k-56.7k (+91%)`, `SET P16 395.6k (2.73x KVR)`, `SET c=1 0.56-0.66ms` | [ADR-0027](./.agents/adr/0027-ready-loop-multiraft-and-shared-wal.md) |
| `T34` | 无锁 `LeaseRead`, 空写跳过, `JSON` 零克隆与 `L1 Lz4` | 2026-12-29 | `HSET +129% (73.4k)`, `SETBIT +156% (74.3k, 1.51x KVR)`, `JSON.SET +26.7%`, `mixed_50_50 +19%`, `data_disk -64.2% (375.4 MiB, -44.4% vs KVR)`, 总磁盘 `-91.8%`, `cgroup -57.8%` | [ADR-0027](./.agents/adr/0027-ready-loop-multiraft-and-shared-wal.md) |
| `T39` | `ReadyDriver` 时钟降频, 直链缓存零克隆与热路径瘦身 | 2026-12-29 | `PURE_SPIN_ITERS=128` + `iters&255` 消除 `__vdso_clock_gettime` 风暴 (`9.83% -> <1.5%`, 保留 `500us` 防 `c=1` 睡眠); `ReadyNetDispatcher` 分片本地 `peer_cache` 零锁零克隆 + 精准预分配; `submit_single_one_stripe` 零堆分配; `JSON.SET $` 同值同 TTL 空写跳过; `cmd_del`/`cmd_zrem` 单次编码 | [ADR-0027](./.agents/adr/0027-ready-loop-multiraft-and-shared-wal.md) |
| `T40` | `DataDB` CPU 感知后台并发度与 `ext4` 多轮验收 | 2026-12-29 | `2C` 自动收敛 `flushes=1, compactions=1, subcompactions=1` (原 `2/4/4`); `bench-host` `ext4` `aikv:t40` vs `t36`: `json_set_p1 +85.3% (76.0k, 1.73x KVR)`, `GET P16 +32.6% (1,310.6k)`, `get_1k_p16 +28.1% (401.3k)`, `hset_p1 +25.3% (75.2k)`, `zrem_p1 +21.9% (24.6k)`, `SET c=1 +7.7%`, `evalsha_light_p1 +6.8% (38.5k, 1.04x KVR)`, 3 轮中位数 `hget_p1 +12.9% (79.7k, 1.06x KVR)`, `hdel_p1 +7.4% (18.6k)`, `write_stalls=0`, `errors=0` | [ADR-0027](./.agents/adr/0027-ready-loop-multiraft-and-shared-wal.md) |

## 6. 通用完成门禁

- 任一任务完成前必须补充或更新对应组件 `specs/<contract>.md`, `specs/<contract>-test.md`; 涉及架构取舍时更新 `.agents/adr/` 状态与说明.
- 白盒测试通过, `cargo clippy --all-targets --all-features -- -D warnings`, `cargo fmt --check`, `check_docs.py` 全绿; 非测试代码零 `unwrap`/`expect`/`panic`.
- 116 压测重复验证: 读/写对照使用 `load_cpuset=12-23` 容量口径, 同时保留标准 `12-15` 回归数据; 报告中区分压测端饱和与服务端容量.
- 默认配置变更必须有明确收益证据; 未达标特性保持默认关闭, 不提交临时开关或占位实现.
- 压测结论必须考虑 116 噪声: 同配置 P1 跨轮波动约 `±10-20%`, 单轮 P1 差值不能单独作为收益证明; 至少同会话交替多轮 A/B 并同时报告 P16/延迟/错误率与噪声区间, SSD 环境需另列.
