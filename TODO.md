# AiKv / AiDb 优化 TODO

- 更新时间: 2026-12-29
- 范围: `AiKv` 主仓与上游 `../AiDb`
- 基线压测机: `bench-host` (`6x2C/2G` 集群, `v3.1-fixed`)
- 当前约定: 二进制默认保持 `raft_sync_log=true`, `replication_factor=3`, `hot_cache_bytes=0`, `io_backend=posix` 与单机 WAL 不变; 内部集群模板 `cluster-6`/`cluster-3` 显式开启 `disable_data_wal=true`; 所有默认变更与 opt-in 演进必须补齐故障矩阵与同会话多轮压测证据

## 1. 当前基线与核心锚点

- **强一致无本地 WAL 集群 (T5)**: 已落地 `DurableApplyBarrier` 后台异步刷盘屏障与延迟日志回收 (`ADR-0019`), `disable_data_wal` 二进制默认 `false`, 内部集群模板 `cluster-6`/`cluster-3` 显式开启; 6 节点内存峰值 `9.7 GB -> 3.0-3.1 GB` (`-65%`), `DataDB` 本地 WAL 写入 `0 B`, 写/混合阶段 p0 约 `1.048x`, 全量 24 阶段 p0 约 `1.009x`; 强杀/快照安装/双节点重启/迁槽中途强杀黑盒矩阵全绿, 0 丢数, 0 协议/lease 错误.
- **强一致写路径与 WAL 预零 (T9/T10/T14)**: 已落地 `512` 条带写合批, 复制流水线 `buffered(64)`, `RaftLogDB` `32 MiB` 预零预分配 (`ext4 fdatasync 1.685ms -> 0.462ms`, `3.6x`) 与关闭 Bloom 保留 Lz4 (`ADR-0021`, `ADR-0022`, `ADR-0024`). 116 6 节点 RF3 强一致 (`raft_sync_log=true`, `disable_data_wal=true`) 实测 `SET P1 = 34.20k` (P99 `9.7ms`), `SET P16 = 177.1k` (高于 Kvrocks 6 节点异步复制 `97.5k`), 0 协议/lease 错误.
- **Lua 集群声明式 KEYS 与跨连接合批 (T18/T19/T20)**: 已实现 `ScriptConfig::key_validation` (`allow`/`warn`/`reject`, 默认 `warn` 灰度) sticky fatal 校验, `ClusterScriptCoalescer` 按 `DataGroup` 跨连接合批与单机/集群统一 `KeyLock` 域 (`ADR-0025`). 116 3 节点 RF3 热点声明 key RMW: `raft_sync_log=true` 下 c=1 `486.6 ops/s`, c=32 `6775.1 ops/s` (P99 `7.87ms`), c=128 `17123.3 ops/s` (`26.8x`, P99 `17.92ms`); `raft_sync_log=false` 下 c=1 `706.7`, c=32 `10050.3`, c=128 `23134.7 ops/s` (P99 `20.0ms`), 0 协议错误; `reject` 下 16000 次未声明派生 key 100% 显式报错且 0 写入.
- **热缓存, 分层压缩与 I/O 适配 (T4/T6/T11)**: `HotKeyCache` (`ADR-0020`, 默认关闭, 内部模板按 `64 MiB` 启用, 单机读 `1.32-1.37x`, 集群读 `1.16x`); `DataDB` 分层压缩 `L0-L1 None / L2..L(max-1) Lz4 / Lmax bottommost` (`ADR-0023`, 默认保持 `Lz4`, `Zstd` opt-in 压实 `-30.5%` 但冷 L6 读回退) 及上游 `AiDb` Zstd 编解码上下文复用 (`91a6e61`); 外置 `aidb-io` (`DirectIoFs`/`IoUringFs`) cgroup 内存 `-73%` 但小工作集读回退, 默认保持 `PosixFs`.
- **低延迟与降本架构实践 (ADR-0026 / T22-T24)**: 已完成 `MetaRaft` 强刷隔离 + 定时 `sync_wal` (`T22`, 116 实测 `lsm_sync_false`: `SET c=1 +50%` 至 `864 rps / 1.10ms`, `Lua c=1 +68%`, `SET P1 +30%` 至 `23.9k`, `SET P16 +17%` 至 `158.3k`, `SIGKILL` 切主 `0` 丢数, 总 cgroup `937 MiB`), 以及 `2 DataReplica + 1 Witness` 轻仲裁副本 (`T24`, 116 实测 `est_keys -33.33%`, `compaction_written_bytes -56.0%`, 在线迁槽与单副本毁盘不断写均 `0` 丢失); 实测证伪 per-group `SegmentLogDB` (`T23`, `54 x 32 MiB = 1.73 GiB` 推高 cgroup 至 `2.15 GiB`), 保持 `lsm` 默认.
- **单引擎同步 `Ready`-Loop MultiRaft 基线 (ADR-0027 / T26-T43, T17)**: 已彻底移除 `openraft` 与 `RaftLogDB`, 切换为唯一同步批驱动 MultiRaft 内核 (`RaftCore` + `ReadyDriver` + `NodeSharedWal` + 直通 `oneway_tx` 有界背压 + 单帧 `write_vectored` + 跨组 `WriteBatch` 合并提交 + 无锁 `AtomicU64` 状态/租约 + `L1 Lz4` + 分片直链缓存零克隆 + 单键写零堆分配 + `JSON.SET $` 空写跳过 + CPU 感知后台 Flush/Compaction 并发度 + `AiDb` 墓碑密度压实优先与重启点单字节快路径). `bench-host` (`6x2C/2G` ext4, `384 MiB` BlockCache, `Lz4`, `sync=false/50ms`) `w1` (`T41+T42+T43`) vs `t40`: `SET 64B c=1` **`1,536 -> 1,736 rps (+13.0%)`** (`w1-hc64` **`1,901 rps, +23.8%`**), `hset_p1` **`83.9k (+10.6%, 1.04x KVR)`**, `zrangebyscore_p1` **`64.5k (+16.1%, 1.12x KVR)`**, `get_1k_p16` **`438.9k (+8.6%, 1.22x KVR)`**, `blob15m_setrange_p1` **`8.83k (+16.6%, 39.2x KVR)`**, `hdel_p1` **`21.0k (+6.6%)`**, `zrem_p1` **`22.0k (+10.3%)`**, `evalsha_light_p1` **`35.0k (+10.1%)`**, 暂停 `n6` 下仍保持 `SET P16 = 158.1k rps` 且节点内存稳定 `<= 867.5 MiB`; 模板开 `HotKeyCache 64 MiB` (`T17`) 增约 `+70 MiB/节点` (`max_node 830.7 MiB / 2 GiB`), 读多场景全面抬升 (`mixed_rw_80_20 71.8k`, `hget_p1 79.2k`, `json_get_p1 78.0k`, `json_set_p1 78.5k`, `evalsha_heavy_p1 22.4k`), 全场景 `errors=0`, `write_stalls=0`.
- **文档, 门禁与镜像基线**: `.agents/adr/0019`..`0027`, 组件 specs, `INFO`/metrics 规格与 `check_docs.py` 已同步; 已推送基线镜像 `registry.example.invalid/test/aikv:20261224-1` 与 `latest` (`aikv=4a90c6d3`, `aidb=427dff1b`).

## 2. Current Priorities

### [T41] `ReadyDriver` 跨组 `WriteBatch` 合并提交 P0

- ID: T41
- Status: Completed (已归档至 §5)
- Priority: High
- Owner: AiKv `cluster` (`ready_apply.rs`, `ready_ops.rs`)
- Depends on: T40, ADR-0027
- Outcome (2026-12-30):
  - 单轮 `Ready` Step 4 跨组业务写合并为 1 个节点级 `aidb::WriteBatch` + 1 次 `write_raw_batch_with_invalidation`; `META_GROUP_ID` 独立强同步不变; `on_applied` 与 waiter 唤醒严格晚于写批提交完成.

### [T42] `oneway` 有界背压防 OOM 与 `MultiRaftBatch` 零拷贝写路径 P0

- ID: T42
- Status: Completed (已归档至 §5)
- Priority: High
- Owner: AiKv `cluster` (`rpc.rs`, `rpc_wire.rs`, `ready_net.rs`)
- Depends on: T40, ADR-0027
- Outcome (2026-12-30):
  - `PeerChannel::oneway_tx` 改有界 `mpsc::channel(4096)` + `try_send` (`Full` 丢弃交 Raft 重传并计数且不触发 `conns.lock()` 抖动, `Closed` 刷新直链缓存); 单帧热路径改 `write_vectored` 零拷贝直写; 拆分 `rpc_wire.rs` (`rpc.rs` `760` 行, `rpc_wire.rs` `119` 行).
  - 新增单测 `rpc_t42_bounded_oneway_drops_without_blocking_when_full`; `bench-host` `docker pause` 暂停 `n6` 期间集群持续 `SET P16 = 158.1k rps`, 单节点峰值 `867.5 MiB` (零 OOM).

### [T43] `AiDb` 墓碑密度压实优先与 SST 重启点快路径 P0

- ID: T43
- Status: Completed (已归档至 §5)
- Priority: High
- Owner: `../AiDb` (`compaction/picker.rs`, `sstable/block.rs`)
- Depends on: T40
- Outcome (2026-12-30):
  - `pick_level_n_compaction` 优先淘汰 `tombstone_ratio >= tombstone_compaction_ratio` 的 SST; `pick_compensation_compaction` 选取全层最高墓碑率文件; `Block::compare_restart_parts` 增加单字节 varint 内联快路径.
  - `../AiDb` `61/61` 测试与 `clippy` 全绿; `bench-host` `hdel_p1 +6.6% (21.0k)`, `zrem_p1 +10.3% (22.0k)`, `zrangebyscore_p1 +16.1% (64.5k)`, `write_stalls=0`.

### [T44] v2.0 磁盘/网络线格式冻结与滚动升级验证 P0

- ID: T44
- Status: Pending
- Priority: High
- Owner: AiKv `codec` / `cluster` / `storage`
- Depends on: T41, T42
- Description: 固化 `NodeSharedWal` (`AWL1`), `RpcRequest` 协议版本与三列族元数据编码的版本号及前向兼容策略; 补齐异版本混跑 + 持续读写逐节点滚动重启黑盒矩阵.
- Acceptance:
  - [ ] 6 节点集群持续读写期间逐台升级重启 0 丢数, 0 协议错误, 无需清盘
- Related: `src/cluster/shared_wal_io.rs`, `src/cluster/rpc.rs`, `src/codec/`

### [T45] 真实多机 SSD 与 7x24 混沌长稳浸泡测试 P0

- ID: T45
- Status: Pending
- Priority: High
- Owner: AiKv `resilience` / 测试环境
- Depends on: T44
- Description: 整合原 `T13`, 在多机 SSD 跑 24-72h 混合混沌 (随机 `kill -9`, 持续 `CLUSTER MIGRATE`, `ADDNODE`/`DELNODE`, 弱网丢包/黑洞, 百 GB 压实); 顺手修复 `src/server/tests_cluster_migration.rs:245` 断言前缺少 `wait_route_version` 的偶发抢跑抖动.
- Acceptance:
  - [ ] 连续 24h+ 0 panic, 0 丢数, 0 幽灵键, 空间放大稳定 `< 1.3x`, 输出生产准入报告
- Related: `.agents/tests/resilience/`, `src/server/tests_cluster_migration.rs`

### [T46] 存量平滑迁移接入与集群级异步 CDC 输出 P1

- ID: T46
- Status: Pending
- Priority: Medium
- Owner: AiKv `cluster` / `server`
- Depends on: T44
- Description: 衔接原 `T8`: ① 适配 `RedisShake` / 在线导入验证 (Redis/Kvrocks -> AiKv 平滑迁入); ② 基于 `NodeSharedWal`/应用流输出轻量集群异步 CDC, 支撑同城强一致 Raft + 异地异步容灾.
- Acceptance:
  - [ ] 存量数据无停机迁入校验一致; 跨机房异步订阅延迟 `< 100ms` 且不阻塞主集群写入
- Related: `src/cluster/shared_wal.rs`, `.agents/adr/0021-wal-archive-pitr-cdc.md`

### [T47] 高频业务原语原生化与大核 (8C-32C) 扩展调优 P2

- ID: T47
- Status: Backlog
- Priority: Low
- Owner: AiKv `engine` / `cluster`
- Depends on: T43
- Description: ① 将受 Lua 53-bit 精度/多键拼接困扰的高频定型业务原语沉淀为原生命令 (类似 `ATOM.EXEC`); ② 面向大规格物理机评估 `ReadyDriver` 分片上限放开与 `WalState` 锁分拆.
- Acceptance:
  - [ ] 目标原生原语较 Lua 提升 `2x-5x` 且原生 64-bit 零精度隐患; 8C+ 扩展线性度达标
- Related: `src/engine/`, `src/cluster/ready_driver.rs`

### [T48] JSON.* 语义真值与差分测试基线 P0

- ID: T48
- Status: Pending
- Priority: High
- Owner: AiKv `engine` / `.agents/tests`
- Depends on: T40
- Description: 在改任何 JSON 优化前冻结现有 12 条 `JSON.*` 命令在 `serde_json` 下的可观察真值: `InlineJson`/`ChunkedJson` (`32 KiB` 边界), 空白/转义/非法 UTF-8/重复键, 数字 `-0`/`1.0`/大整数, 过滤 `json_equal` 数字-字符串比较, 路径缺失报错与 `nil` 区分, `JSON.SET` 条件/错误优先级, `JSON.MSET` 中途失败半写状态, TTL 与字段写回顺序, `ATOM.EXEC`/`TxOverlay` 可见性.差分必须同时比对返回 `RespValue`, 错误类型/文案, 持久化字节/TTL 与 `StorageBatch`.
- Acceptance:
  - [ ] 建立独立 golden fixture 与 10,000+ 随机/非法 JSON 语料差分 Oracle, 当前实现与基线 100% 一致
  - [ ] 现有 `engine::json`, `test_biz_doc_store.py` 与 `ATOM` 用例全绿; 产出明确语义清单(仅测试基线, 不改变任何生产行为)
- Related: `src/engine/json/`, `src/engine/specs/json-and-atom.md`, `.agents/tests/functional/test_biz_doc_store.py`

### [T49] JSON 根路径零拷贝与严格等价 MGET/MSET 快路径 P0

- ID: T49
- Status: Pending
- Priority: High
- Owner: AiKv `engine`
- Depends on: T48
- Description: **T49a(低风险, 先做)**: `JSON.GET k $` 对 `InlineJson` 用 `get_pinned` 零拷贝切片返回, 保留 `ChunkedJson` 回退与过期/`WRONGTYPE`/损坏头原有优先级; `JSON.SET k $` 跳过旧值整拷贝, 保持「先类型/过期校验, 再解析新 JSON, 再 trim, 再同值同 TTL 比较」顺序, 条件选项 `NX/XX/XE` 与原路径不变.**T49b(单独 gate, 风险较高)**: `JSON.MGET` 仅做底层批量读取优化, 结果仍逐 key 保留错误传播/路径失败 `nil`/根路径 `serde_json::to_string` 规范化输出, 且必须看到 `TxOverlay` 未提交写入; `JSON.MSET` 保留旧 TTL 与逐条部分失败语义, 不做跨 key 预校验/整批回滚, 不在无差分通过前加同值空写跳过.
- Acceptance:
  - [ ] `JSON.GET $` `InlineJson` 零值拷贝; 错误顺序, 输出字节, TTL 与 `StorageBatch` 与 T48 Oracle 完全一致
  - [ ] `MGET/MSET` 覆盖 overlay, 缺失/过期, 错类型, 同值, 部分失败差分; 任何不确定输入回退原 `serde_json` 路径
- Related: `src/engine/json/read.rs`, `src/engine/json/write.rs`, `src/engine/context.rs`

### [T50] JSON 元信息零 DOM 探测与 stream_proj 扩展 P1

- ID: T50
- Status: Pending
- Priority: High
- Owner: AiKv `engine`
- Depends on: T48
- Description: 为 `JSON.TYPE`/`JSON.STRLEN`/`JSON.ARRLEN`/`JSON.OBJLEN` 元信息命令增加零 DOM 只读快扫, 严格保留错误传播与 `nil` 区分(类型错/存储损坏报错, key 缺失/过期或路径提取失败为 `nil`), `STRLEN` 按 `serde_json` 解码后的 UTF-8 字节计长并拒绝直接透传转义/复杂路径; `stream_proj.rs` 用 `memchr` 加速扫描并仅扩展可证明与 `extract` 逐字节等价的简单路径, 保持「不命中返回 `None` 回退」契约.首版不包含 `JSON.NUMINCRBY`/`JSON.ARRAPPEND` 去二次 `extract`(单独差分别审).
- Acceptance:
  - [ ] 200+ 转义/Unicode/空数组/单层数组/非对象/错类型/缺失路径用例与 `serde_json` 逐字节一致
  - [ ] 不命中/不确定输入 100% 回退原实现; `stream_proj` 现有 Fuzz 与新增路径回归全绿
- Related: `src/engine/json/stream_proj.rs`, `src/engine/json/read.rs`, `src/engine/json/path.rs`

### [T51] 自研只读借用式 JSON 扫描器 / sonic-rs 二选一评估 P2

- ID: T51
- Status: Pending
- Priority: Medium
- Owner: AiKv `engine`
- Depends on: T48, T49, T50
- Description: 二选一评估外部 SIMD JSON 库 `sonic-rs` 或自研只读借用式扫描器, 仅允许作为只读快路径(如 `JSON.GET` 简单路径, 元信息探测)并保留 `serde_json` 为完整 DOM 写路径与真值回退源; 不全局替换 `serde_json`, 不改存储格式.先做基准与差分可行性报告, 再决定是否立项实现; 未达到命中率/收益门槛或差分不等价则不引入.
- Acceptance:
  - [ ] 出具 `serde_json` vs 候选实现对比报告(吞吐/分配/覆盖场景/风险), 明确选型或不立项结论
  - [ ] 若立项: 差分 Fuzz `>= 10,000` 与 `serde_json` 输出/报错 100% 一致, 任何不确定输入透明回退
- Related: `src/engine/json/path.rs`, `src/engine/json/read.rs`, `src/engine/json/stream_proj.rs`

### [T52] 超大 JSON 分片存储评估 P3 / Backlog

- ID: T52
- Status: Backlog
- Priority: Low
- Owner: AiKv `storage` / `engine` / `codec`
- Depends on: T44
- Description: 仅当业务确认存在高频大 JSON 局部写 (如 `>16 KiB` `JSON.SET` 子路径/`NUMINCRBY`/`ARRAPPEND`) 后评估将顶层字段/数组分片至 `SubkeyCF`, 把局部写降为 `O(1)` 子键写; 属于存储编码升级, 必须在 `T44` 线格式冻结后以新版本与滚动升级/迁槽/快照兼容专项实施, 本轮不改存储格式.
- Acceptance:
  - [ ] 输出 ADR, 编码/迁移/滚动升级方案与量化的业务收益门槛; 未确认业务需求前不实现
- Related: `src/engine/json/`, `src/storage/`, `TODO.md` T44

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
  - `T53` 已为 `warn` 告警补齐 `1000ms` 周期聚合限流 (`WarnLimiter`, 首次立即输出, 后续窗口附带 `suppressed_warnings`) 并保留逐次指标与 `reject` fatal 语义, `bench-host` 未声明混合压测 `87.0k -> 101.9k ops/s` (`+17.1%`) 且 `2s` 日志增长由 `12.2 MiB` 降至 `0.2 MiB`.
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
- Status: Completed (已归档至 §5)
- Priority: Medium
- Owner: 运维模板 / AiKv `storage` / benchmark
- Depends on: T5, T40
- Outcome (2026-12-30):
  - `bench-host` (`6x2C/2G` ext4, `aikv:w1`) 实测 `hot_cache_bytes = 0` vs `64 MiB`:
    - 内存水位: 总 cgroup `4,077.6 -> 4,499.1 MiB` (`+421.5 MiB`, 约 `+70 MiB/节点`), 单节点峰值 `752.4 -> 830.7 MiB` (相对 `2 GiB` 上限余量 **`> 58%`**);
    - 读多/混合收益: `mixed_rw_80_20 68.3k -> 71.8k (+5.1%, 1.32x KVR)`, `mixed_rw_50_50 46.9k -> 48.6k`, `hget_p1 76.2k -> 79.2k (+4.3%, 1.05x KVR)`, `json_get_p1 74.2k -> 78.0k`, `json_set_p1 67.2k -> 78.5k (+7.6% vs t40)`, `hmget_x10_p1 47.9k -> 51.0k`, `evalsha_heavy_p1 21.3k -> 22.4k`, `blob15m_getrange_p1 29.2k -> 34.0k`;
    - 策略定稿: **二进制默认保持 `hot_cache_bytes = 0`** (纯写 `P=16` 下零失效开销), 读多/混合生产模板推荐显式配置 `hot_cache_bytes = 67108864` (`64 MiB`), `2C/2G` 容器预算充裕.
- Acceptance:
  - [x] 给出可复现的每节点内存峰值 (`830.7 MiB / 2 GiB`) 与安全余量依据
  - [x] 完成 `64 MiB HotKeyCache` 同会话压测, 全场景 `errors = 0`, `write_stalls = 0`
  - [x] 二进制默认值保持不变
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
已完成归档 (见 §5): T4-T6 / T9-T11 / T14 / T17-T20 / T22-T36 / T39-T43 (Wave 1 全部完成)

Wave 2 (当前下一阶段, 生产上线硬门槛):
  -> T44 v2.0 线格式冻结与异版本滚动升级验证
  -> T45 多机 SSD + 7x24 混沌长稳浸泡 (整合 T13)
  -> T21 业务 Lua 动态派生键治理后切 reject

Wave 3 (生态破局与规模化):
  -> T46 存量平滑迁移接入与集群异步 CDC (衔接 T8)
  -> T47 高频业务原语原生化与大核 (8C-32C) 扩展调优

JSON 专项 (按需并行, 红线: 查询/报错/输出字节/存储格式不变):
  -> T48 JSON.* 语义真值与差分测试基线 (P0, 先行)
  -> T49 JSON 根路径零拷贝 + 严格等价 MGET/MSET 快路径 (P0)
  -> T50 JSON 元信息零 DOM + stream_proj 扩展 (P1)
  -> T51 自研只读借用扫描器 / sonic-rs 二选一评估 (P2, 不全局替换 serde_json)
  -> T52 超大 JSON 分片存储评估 (P3, 仅 T44 后按业务需求立项)

低优先级 / 观察 / 阻塞 / 否决:
  -> Rejected (Dangerous): T37 ClusterScriptCoalescer 条带级并发
  -> Backlog (高风险): T38 ReadyDriver 直管 mio 非阻塞 TCP
  -> Backlog: T12 / T15 / T16 / T7 / T1 / T2 / T3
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
| `T41` | `ReadyDriver` 跨组 `WriteBatch` 合并提交 | 2026-12-30 | 单轮 Step 4 合并全部非 `META_GROUP_ID` 写为 1 次 `AiDb::write` (提交后统一推进 `on_applied` 与唤醒 waiters); `ready_apply.rs` 降至 `738` 行 | [ADR-0027](./.agents/adr/0027-ready-loop-multiraft-and-shared-wal.md) |
| `T42` | `oneway` 有界背压防 OOM 与单帧 `write_vectored` | 2026-12-30 | `mpsc::channel(4096)` + `try_send` (`Full` 丢弃交 Raft 重传防锁抖动) + 单帧零拷贝 `write_vectored` + 拆分 `rpc_wire.rs`; 暂停 `n6` 下持续 `SET P16 = 158.1k rps`, 峰值 `867.5 MiB` (0 OOM) | [ADR-0027](./.agents/adr/0027-ready-loop-multiraft-and-shared-wal.md) |
| `T43` | `AiDb` 墓碑密度压实优先与 SST 重启点快路径 | 2026-12-30 | `pick_level_n_compaction` 高墓碑 SST 优先 + `pick_compensation_compaction` 最高墓碑率优先 + `compare_restart_parts` 单字节快路径; `../AiDb 61/61` 绿; `hdel_p1 +6.6%`, `zrem_p1 +10.3%`, `zrangebyscore +16.1%`, `hset_p1 +10.6% (1.04x KVR)` | [ADR-0027](./.agents/adr/0027-ready-loop-multiraft-and-shared-wal.md) |
| `T17` | 集群 `HotKeyCache (64 MiB)` 模板与内存预算复核 | 2026-12-30 | `bench-host` 实测 `64 MiB` 增 `+421.5 MiB` (`max_node 830.7 MiB / 2 GiB`, 余量 `>58%`), 读多/混合全面提升 (`mixed_80_20 71.8k`, `hget 79.2k`, `json_set 78.5k`, `heavy_lua 22.4k`); 二进制默认保持 `0` | [ADR-0020](./.agents/adr/0020-sharded-hot-key-cache-with-commit-invalidation.md) |
| `T53` | `key_validation=warn` 日志聚合限流与指标保留 | 2026-12-30 | `WarnLimiter` 首次立即输出 + `1000ms` 窗口最多一条并携带 `suppressed_warnings`; 逐次累计指标与 `reject` fatal 不变; `bench-host` 未声明混合 `87.0k -> 101.9k ops/s` (`+17.1%`), `2s` 日志 `12.2 -> 0.2 MiB`; 白盒 `warn` 限流与拒绝回归全绿 | [ADR-0025](./.agents/adr/0025-lua-cluster-key-contract-and-script-coalescing.md) |
| `T54` | 单机同槽 Lua 跨连接合批与 `ReadyDriver` 自旋让渡 | 2026-12-30 | 新增 `StandaloneScriptCoalescer` 保持槽级 `SlotLock::write` 串行合批: 单机同 `{}` `128c` Lua `5.3k-5.9k -> 50k-64k ops/s` (`9x-11x`); 2C 单机 `worker_threads 1 -> 2` 混合 `48.3k -> 88.1k` (`+82%`); `ReadyDriver` 保留 `500us` 自旋并每 `4096` 次 `yield`: 集群多 `{}` Lua `50.2k -> 61.0k-62.0k` (`+22%`, P50 `2.08 -> 1.75ms`, P99 `7.4 -> 5.0ms`), `c=1` 无回退; 未改动 `T37` 否决与锁语义 | [ADR-0025](./.agents/adr/0025-lua-cluster-key-contract-and-script-coalescing.md), [ADR-0027](./.agents/adr/0027-ready-loop-multiraft-and-shared-wal.md) |
| `T55` | 部署文档修正与集群混合配置矩阵收口 | 2026-12-30 | 新增 [DEPLOYMENT.md](./DEPLOYMENT.md) 修正 2C 单机 `worker_threads=2`; 集群矩阵旧版 `w1s1 90.8k`/`w2s4 87.4k` vs 新版 `w1s1 124.5k`/`w1s4 117.0k`/`w2s1 96.2k`/`w2s4 106.4k`/`w2s4 allow 115.9k`; 多 `{}` Lua 最终配置 `w1s4 64.3k`/`w1s1 62.5k`/`w2s1 58.4k`/`w2s4 55.9k`; `9.9-10.9` 核归因 `ReadyDriver`/Raft/Worker/Lua 并给出 `perf` 自旋证据 | [ADR-0027](./.agents/adr/0027-ready-loop-multiraft-and-shared-wal.md) |

## 6. 通用完成门禁

- 任一任务完成前必须补充或更新对应组件 `specs/<contract>.md`, `specs/<contract>-test.md`; 涉及架构取舍时更新 `.agents/adr/` 状态与说明.
- 白盒测试通过, `cargo clippy --all-targets --all-features -- -D warnings`, `cargo fmt --check`, `check_docs.py` 全绿; 非测试代码零 `unwrap`/`expect`/`panic`.
- 116 压测重复验证: 读/写对照使用 `load_cpuset=12-23` 容量口径, 同时保留标准 `12-15` 回归数据; 报告中区分压测端饱和与服务端容量.
- 默认配置变更必须有明确收益证据; 未达标特性保持默认关闭, 不提交临时开关或占位实现.
- 压测结论必须考虑 116 噪声: 同配置 P1 跨轮波动约 `±10-20%`, 单轮 P1 差值不能单独作为收益证明; 至少同会话交替多轮 A/B 并同时报告 P16/延迟/错误率与噪声区间, SSD 环境需另列.
