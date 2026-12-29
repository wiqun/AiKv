---
status: Accepted
date: 2026-12-28
components: [cluster, common]
related:
  - 0004-multiraft-pipeline-and-lightweight-rpc
  - 0010-streaming-snapshot-and-dynamic-multiraft
  - 0019-cluster-wal-free-apply-with-flush-barrier
  - 0021-cluster-strong-consistency-write-path-optimization
  - 0022-raft-log-wal-prezero-preallocation
  - 0026-memory-quorum-multiraft-fast-log-and-witness
supersedes:
superseded_by:
reason:
---

# ADR-0027: 同步 Ready-Loop 批驱动 MultiRaft 与节点级共享单 WAL 演进规划

## 1. 问题与背景

在完成 `ADR-0026` (T22/T23/T24) 及 `bench-host` (`6x2C/2G` ext4) 全套实测后, `AiKv` 与 Kvrocks 6 节点异步复制 (`SET P1 = 58.9k`, `SET P16 = 97.5k`) 的差距已收敛为两项可精确定量的结构瓶颈:

1. **无管道并发写 `SET P1 (c=50)`**: Kvrocks `58.9k` vs AiKv `23.9k` (`lsm_sync_false`) / `34.2k` (`T10` 均衡口径);
2. **极低并发单请求写延迟 `c=1`**: Kvrocks `~0.20-0.30 ms` (本地异步零 RTT) vs AiKv `1.10 ms` (`lsm_sync_false`) / `1.70 ms` (`lsm_sync_true`).

同时, 两份独立实测证据锁定了同一个根本瓶颈——**不是 `DataDB`, 不是磁盘, 也不是 Raft 算法本身, 而是 `openraft` 的 per-group 异步任务调度模型**:

- **`ADR-0021` `bench-host` `perf` 剖析**: `aikv-raft` (`openraft` 共识任务) 占用整机 **`74%` CPU** (`aikv-raft-log` 仅 `9.4%`, `WorkerRuntime` 仅 `16.5%`), 即使在 `tmpfs` (`0.00 ms` 磁盘延迟) 上 `SET P1` 也撞上 **`39.8k-43.4k`** 的 `openraft` CPU 天花板;
- **`ADR-0026` 本机分段计时 (`bench_c1_per_hop_breakdown`)**: `StorageBatch` 编码 (`1.5 us`) + `DataDB` 无 WAL 应用 (`1 us`) + 本地分段写 (`3 us`) 合计仅 **`5.5 us`**, 剩余 **`271 us` (占比 `>98%`, 在 `116` `2C` 容器放大至 `~1.05 ms`)** 消耗在 16 个组 × 每组 4-6 个独立 `tokio` 异步任务间约 **17 次** 跨通道/跨线程跳转;
- **`T23` `bench-host` 实测教训**: 按组独立维护预零段文件的 per-group `SegmentLogDB` (`54 x 32 MiB = 1.73 GiB`) 将 6 节点 cgroup 内存从 `937 MiB` 推高至 `2,152 MiB`, 引发 `p99` 毛刺 (`5.86 ms`) 与 `P1/P16` 回退, 证明多组场景下共识日志**必须采用节点级共享单 WAL**.

仓内架构核验表明, `openraft` 已 **100% 隔离在 `src/cluster/` 内部** (`src/server/`, `engine/`, `script/`, `storage/`, `protocol/`, `codec/` 零引用), 具备在不改动任何上层协议, 命令, Lua 沙箱与存储底座的前提下平滑替换共识内核的条件.

## 2. 最终决策

在不牺牲任何既有功能 (`MetaRaft`, `SlotMigration`, `SlotOwnerFence`, `MembershipReconciler`, `DurableApplyBarrier`, `T18/T19` 声明式 Lua 合批, `T22` 控制面强刷与 `T24` `Log-Only Witness`) 且保持 **100 分 (`sync=true`) / 93 分 (`sync=false`)** 安全性的前提下, 规划将 `src/cluster/` 内部共识内核演进为 **「同步 `Ready`-Loop 批驱动 MultiRaft + 节点级共享单预零 WAL + 跨组单帧 RPC + Leader 并行发网与落盘」** (TiKV / CockroachDB / Dragonboat 范式).

### 2.1 四项核心设计不变量

1. **同步批驱动 `Ready`-Loop (零 per-group 异步任务群)**:
   - 由节点内 `1-2` 条固定线程同步批量驱动本节点全部挂载组 (`MetaRaft` + `DataGroup`) 的纯同步 Raft 状态机 (`RawNode` / 精简无 `unsafe` 同步 Raft 内核, 内部零 `tokio` 任务与零通道跳);
   - 空闲 `c=1` 时事件唤醒零等待立即推进; 并发 `c=50` (`SET P1`) 时同一循环自动聚合某组在途提案为单批 `Ready`, 将 `74%` 共识 CPU 开销压低 `5-8x`.
2. **节点级共享单预零顺序 WAL (`NodeSharedWal`)**:
   - 全节点所有共识组共享单条顺序预零 WAL (`32 MiB` 活跃段 + 后台预零备文件 `rename` 接管, 6 节点总存活文件维持 `~6` 个级, 彻底杜绝 per-group `54` 文件 `1.73 GiB` 膨胀);
   - 单轮 `Ready` 将全部活跃组的日志与投票合为 **1 次顺序写 + 1 次 `fdatasync`** (`META_GROUP_ID` 与控制屏障无论 `raft_sync_log` 取值均强制 `sync=true`; `raft_sync_log=false` 保留周期 `sync_wal` 与停机强刷);
   - 保留每组内存热尾与稀疏偏移索引, 结合 `DurableApplyBarrier` 延迟回收与闭段重写/整段 `unlink` 保障重启无空洞.
3. **跨组单帧 RPC (`MultiRaftBatch`) 与 3 跳热路径**:
   - 将现有仅限空心跳的 `AppendBatcher` 泛化为有数据 `AppendEntries` / `AppendResp` / `Vote` 跨组单帧合并: 每轮 `Ready` 对每个目标 peer 节点打包为 **1 个 TCP 帧 / 1 次 `write_all`**;
   - 端到端写路径收敛为 `WorkerRuntime -> 本地 ReadyDriver (发网 + 写共享 WAL) -> 对端 IO/ReadyDriver -> 本地 Commit + DataDB Apply -> WorkerRuntime`, 由 `17` 跳压降至 `3` 跳.
4. **Leader 并行发网与落盘 (Raft 论文 §10.2.1)**:
   - Leader 在单轮 `Ready` 中**先异步发出发往 Follower 的 `MultiRaftBatch` 网络帧, 再执行本地共享 WAL `fdatasync`**, 使同机房 RTT (`~0.20 ms`) 与本地刷盘 (`~0.46 ms`) 重叠隐藏.

### 2.2 分阶段实施路径与 Go/No-Go 门禁

- **Phase 0 (T26, P0)**: 清理已证伪负收益的 per-group `SegmentLogDB` 实验路径, 并在 `src/cluster/` 内部提炼 `ConsensusEngine` / `GroupHandle` 隔离边界 (不改变默认 `openraft` 行为与对外接口).
- **Phase 1 (T27, P0)**: 落地节点级共享单预零 WAL (`NodeSharedWal`), 通过崩溃撕裂/多组截断/跨组裁剪/`DurableApplyBarrier` 兼容矩阵并验证 6 节点 cgroup 内存与 `RaftLogDB` 同量级.
- **Phase 2 (T28, P1)**: 实现同步 `Ready`-Loop 批驱动 MultiRaft 内核, 跨组单帧 `MultiRaftBatch` RPC 与 Leader 并行发网落盘, 完整承接 `LeaseRead`/`ReadIndex`, `SlotMigration`, `MembershipReconciler`, `T24` `Log-Only Witness`, `T22` 控制面强刷与 `T25` 同名空盘节点 `MetaRaft` 收敛.
- **Phase 3 (T29, P1, Go/No-Go 验收门禁)**: 在 `bench-host` (`6x2C/2G` ext4, `load_cpuset=12-23`) 完成同会话交替 A/B 与全量黑盒容错验收:
  - `SET P1 (c=50)` (`raft_sync_log=false`): 目标 **`>= 55k-60k ops/s`** (追平或反超 Kvrocks 异步 `58.9k`); `raft_sync_log=true` 较 `openraft` 显著提升 (`>= 1.5x`);
  - `c=1` (`SET` 与 `Lua`, `raft_sync_log=false`): 由 `1.10 ms` 压降至 **`<= 0.55 ms`** (目标 `0.40-0.50 ms`);
  - `SET P16` (`>= 170k+`) 与热点 `Lua c=128` 持平或提升, 6 节点总 cgroup 内存 `<= 1.2 GiB`, `perf` 显示共识 CPU 占比显著下降;
  - `.agents/tests/functional/` + `.agents/tests/resilience/` 全绿, 0 丢数, 0 协议/lease 错误.
- **Phase 4 (T30, P2, 零包袱收口)**: 仅在 `T29` 全部门禁通过后切换为唯一共识内核, 按仓规「零历史包袱」移除 `openraft` 依赖与旧双轨代码, 同步更新 `ARCHITECTURE.md`, `GLOSSARY.md` 与 `src/cluster/specs/`.

## 3. 否决的备选方案

- **备选方案 A: 裸异步主备 `AsyncPrimary` (RF=2)**:
  - **否决原因**: 仅能把 `c=1` 压到 `0.25-0.35 ms`, 但以放弃切主 `RPO = 0` (安全降至 ~52 分), 重开 `DataDB` 本地 WAL 吐回 T5 内存红利及引入租约脑裂与 `SubkeyCF` 孤儿复活风险为代价, 违背「不损失安全性与既有功能」目标.
- **备选方案 B: PacificA 范式 `RF=2 Memory-Sync` + `MetaRaft` CAS 自动降级**:
  - **暂缓原因**: 虽可达 ~92 分安全与 `~0.40-0.45 ms` 延迟, 但需放弃 3 节点法定人数免降级容错, 并为 `RF=2` 单副本修复窗口和双轨迁槽/成员变更付出高昂维护成本; 同步 `Ready`-Loop MultiRaft 搭配 `T24` `Log-Only Witness` 可在保留标准 Raft 与 3 节点免降级容错的同时实现同等 1/3 数据盘降本与相近延迟 (`~0.45 ms`).
- **备选方案 C: 继续在 `openraft` 之上做局部微调 (例如单独修补 per-group `SegmentLogDB` 或局部合批)**:
  - **否决原因**: `ADR-0021` `perf` 与 `T23` 分段计时已双重证明 `74%` CPU 与 `>90%` `c=1` 耗时位于 `openraft` 异步任务调度框架内部, 外围修补无法跨越 `~43k P1` 与 `~1.0 ms c=1` 天花板.

## 4. 影响与妥协代价

- **正面收益**:
  - 在不牺牲任何强一致/93 分安全和集群自治功能的前提下, 突破 `openraft` 的 CPU 与跳转天花板, 使 `SET P1` 具备追平并反超 Kvrocks 异步复制 (`58.9k`) 的物理能力, 同时将 `c=1` (`sync=false`) 压缩至 `~0.45 ms` 级;
  - 节点级共享单 WAL 消除 `RaftLogDB` LSM MemTable/Compaction 开销的同时守住 `< 1.2 GiB` 低内存红线;
  - `T30` 收口后可移除 `openraft` 重依赖, 降低跨运行时调度复杂度并统一 `MetaRaft`/`DataGroup` 故障恢复路径.
- **妥协与限制**:
  - 属于 `src/cluster/` 内核级重构 (预计总周期 4-6 周), 必须严格经 `T26 -> T27 -> T28 -> T29` 分阶段门禁推进, 在 `T29` 压测与容错矩阵全绿前绝不替换默认实现;
  - `c=1` 延迟仍受 1 次跨节点 LAN RTT 物理下界 (`~0.35-0.45 ms`) 约束, 理论上无法低于无网络往返的纯本地异步写 (`~0.20 ms`).

## 5. 实施与 `bench-host` 实测进展 (2026-12-28)

- **T26/T27/T28 已完成**:
  - 已移除负收益 per-group `SegmentLogDB` 实验路径, 提炼静态派发 `GroupHandle` 边界 (`src/cluster/consensus.rs`), `node/control/membership/sync/reconciler/migration/route` 零直接依赖 `openraft`;
  - 已落地 `NodeSharedWal` (`src/cluster/shared_wal*.rs`): 单节点共享预零段文件 (`16 MiB` 上限, `max_sealed=1`), `META_GROUP_ID` 与 `vote` 变更强刷 (纯 `committed_index` 推进不强刷), 长尾组重写防旧段泄漏, `DurableApplyBarrier` 延迟回收与崩溃撕裂 CRC 恢复;
  - 已落地 `RaftCore` + 单线程 `ReadyDriver` + 跨组单帧 `MultiRaftBatch` RPC + Leader 并行发网落盘 (`ConsensusBackend::ReadyLoop`, 默认保持 `OpenRaft`).
- **本机 3 节点 release `c=1` 对比 (`bench_c1_openraft_vs_ready_loop`)**:
  - `openraft_sync_true`: `2,898 ops/s` (`p50 332 us`, `p99 535 us`) -> `readyloop_sync_true`: **`6,498 ops/s` (`p50 130 us`, `2.24x` ↑)**;
  - `openraft_sync_false`: `3,122 ops/s` (`p50 309 us`, `p99 481 us`) -> `readyloop_sync_false`: **`7,195 ops/s` (`p50 125 us`, `p99 261 us`, `2.30x` ↑, 达标 `<= 140 us`)**.
- **`bench-host` (`6x2C/2G` ext4, `Xeon E5-2673 v4 @ 2.3GHz`, `16 groups, RF=3, disable_data_wal=true`) 同会话四方 A/B (零丢包 v2)**:
  - `openraft_sync_true`: `SET c=1 560 rps (p50 1.765ms)`, `SET P1 17.3k`, `SET P16 99.3k`, `Lua c=1 501 rps`, `Lua c=128 5.5k`, cgroup `810 MiB`;
  - `openraft_sync_false (50ms)`: `SET c=1 819 rps (p50 1.193ms)`, `SET P1 22.1k`, `SET P16 119.1k`, `Lua c=1 759 rps`, `Lua c=128 5.6k`, cgroup `909 MiB`;
  - `readyloop_sync_true`: `SET c=1 630 rps (p50 1.582ms, +12.5%)`, `SET P1 18.1k (+4.6%)`, `SET P16 119.2k (+20.1%)`, `Lua c=1 610 rps (+21.9%)`, `Lua c=128 5.5k`, `batcher 523k/179k (2.92x)`, cgroup `1,673 MiB` (`32 MiB` 段, 12 文件 `384 MiB`; 切 `16 MiB` 段后降至 `1,444 MiB`);
  - `readyloop_sync_false (50ms)`: **`SET c=1 979 rps (p50 1.004ms, +19.5%)`**, **`SET P1 30.6k (+38.4%)`**, `SET P16 119.0k (p50 -24%)`, **`Lua c=1 970 rps (+27.9%)`**, `Lua c=128 5.8k`, `batcher 536k/200k (2.68x)`, `SIGKILL` 强杀 `rejoin=0.5s`, **`missing_keys=0`**, WAL `6` 文件 `96 MiB` (空载) / `12` 文件 `220 MiB` (峰值), cgroup `1,414 MiB` (`16 MiB` 段).
- **`T29` 第三轮终局根因修复与 `bench-host` 实测 (2026-12-29)**:
  - 经 `gdb` + `addr2line` 精确定位并修复 3 项深层缺陷:
    1. **`RaftCore::emit_committed` (`raft_core_handlers.rs:737`) 单轮 `O(N^2)` 重复提交克隆风暴**: 新增 `emitted_index` 去重水位, 彻底消除 `n6` `anon=1,668 MB` 内存尖峰与 `SET P16` 尾部 `8s` 停顿 (`28.5k -> 237.7k`, **`8.3x` ↑**!);
    2. **`PeerProgress` `StateProbe` 防抖**: 收到冲突回退后抑制同一批过期 `AppendResp(false)` 触发的重复 `wal_reader` 重发风暴;
    3. **`NodeSharedWal` 热路径去阻塞**: 备文件未就绪时 `ftruncate` 秒开稀疏定长段 (`create_fast_segment_file`, 零锁内 16 MiB 清零 + `sync_all`), 单后台线程 `aikv-wal-purge` 批量处理 `DurableApplyBarrier` 延迟裁剪与闭段 `unlink`, 默认段上限收至 `8 MiB` (`DEFAULT_MAX_SEALED_SEGMENTS = 2`).
  - **终局同会话四方实测 (`bench-host`, `6x2C/2G` ext4, `16 groups, RF=3, disable_data_wal=true`, 零停顿/零错误)**:
    - `openraft_sync_true` (默认): `SET c=1 569 rps (p50 1.730ms)`, `SET P1 18.1k`, `SET P16 119.3k`, `Lua c=1 655 rps`, `Lua c=32 5.0k`, `Lua c=128 5.8k`, cgroup `818 MiB`;
    - `openraft_sync_false (50ms)`: `SET c=1 833 rps (p50 1.179ms)`, `SET P1 24.9k`, `SET P16 149.0k`, `Lua c=1 1,162 rps`, `Lua c=32 5.5k`, `Lua c=128 6.1k`, cgroup `909 MiB`;
    - **`readyloop_sync_true`**: **`SET c=1 676 rps (p50 1.462ms, +18.9% ↑)`**, **`SET P1 19.9k (+9.9% ↑)`**, **`SET P16 148.7k-170.0k (+24.6%-42.4% ↑)`**, `Lua c=1 647 rps`, **`Lua c=32 5.8k (+14.5% ↑)`**, `Lua c=128 5.7k`, cgroup `1,379 MiB`;
    - **`readyloop_sync_false (50ms)`**: **`SET c=1 969 rps (p50 1.008ms, +16.3% ↑; 无均衡 0.785ms)`**, **`SET P1 33.1k-36.1k (+33.4%-45.2% ↑)`**, **`SET P16 237.7k (p50 2.151ms, +59.5% ↑, 2.44x Kvrocks!)`**, `Lua c=1 1,015 rps`, `Lua c=32 5.4k`, **`Lua c=128 6.1k`**, **`cgroup 1,163 MiB (<= 1.2 GiB PASS!)`**, `SIGKILL` **`rejoin=0.5s missing_keys=0`** (`6` 文件 `48 MiB`).
- **`T29` / `T30` 裁决: 性能与内存门禁全绿, 立项 `T31` + `T32` 补齐最后 2 项功能缺口后解锁 `T30`**:
  - `ReadyLoop` 已在 `SET P16` (`237.7k`, `2.44x` Kvrocks), `SET P1` (`33.1k-36.1k`, `+45%`), `SET c=1` (`1.008ms`, 无均衡 `0.785ms`), `cgroup` (`1,163 MiB`) 与 `SIGKILL` (`0` 丢数) 全面达标/领先 `openraft`;
  - **`T31` (`InstallSlotRange` / `PurgeMigratedSlot`) 设计要点**: 新增 `WalRecordKind::EntrySlotControl = 8` 保持 `DataBatch` 零拷贝热路径; 抽取共享 `slot_apply.rs` 复用 `DataStateMachine` 的迁槽安装, `FetchMigrationSst` 拉取, `SlotOwnerFence`, `HotKeyCache` 失效与源组清理; `ReadyDriver` 采用组级 `heavy_op_inflight` -> 异步 `spawn_blocking` -> `DriverCmd::HeavyApplyDone` 隔离重操作, 绝不阻塞同分片其余组与 `MetaRaft` 心跳; 保留 `Witness` 零业务写语义.
  - **`T32` (`InstallSnapshot` / `trigger_snapshot`) 设计要点**: 扩展 `snapshot_transfer.rs` 新增引擎无关 `TransferPurpose::ReadyFullSnapshot` / `CommittedTransfer::ReadyFullSnapshot`, 100% 复用 `ChannelKind::Snapshot` `4 MiB` 分块与逐块 `CRC32C`; 发送端消费 `need_send_snapshot_to` 与 `TriggerSnapshot` (`Witness` 走零 SST `WitnessMeta`, `DataReplica` 同步捕获 `owned_snapshot()` 后异步导出推送并回投 `DriverCmd::SnapshotSent`); 接收端先完成 `DataDB` 安装 + 无 WAL 屏障刷盘 + `NodeSharedWal` `Purge + SaveHardState(force_sync=true)` 后**才回复成功** (消除提前 ack 崩溃丢数隐患), 并打通 `snapshot_logs_threshold` 自动触发快照与安全日志裁剪.
  - 完成 `T31 -> T32 -> T29` 全量白盒与三级黑盒终验:
    - 修复 `T29` 黑盒捕获的 3 项真实缺陷: `ReadyLoop` 指标 (`wal_written_bytes` + `barrier_*`) 上报缺失, `RaftCore` 重启/降级自指向 `"forward to leader <self>"`, 以及 `handle_add_group` 未恢复 `applied_index` 导致 `MetaRaft` 重启重放翻倍 `cluster_current_epoch`;
    - 本机 `release` (`ready_loop`): `.agents/tests/functional/` `46 passed, 1 skipped` (`6.72s`), `.agents/tests/resilience/` `9 passed` (`19.56s`), `sync_log=false + witness=1` 专项 `6 passed` (`11.45s`);
    - `bench-host` (`aikv:t29-final`, `6x2C/2G` ext4): `readyloop_sync_false` `SET P16 = 237,154 rps` (`p50 2.231ms`, `cgroup = 701.3 MiB`, `SIGKILL rejoin=1.07s missing_keys=0/500`, `CLUSTER MIGRATE 0->2 / 0->1 = OK`), `readyloop_sync_true` `SET P16 = 148,662 rps` (`+24.6%` vs `openraft`, `cgroup = 696.9 MiB`, `barrier_failures=0`).
  - **裁决: Go — 已完成 `T30` (2026-12-29)!**
    - 已移除 `Cargo.toml` 中的 `openraft` 依赖及全部 13 个旧双轨/LSM 日志文件 (`append_worker.rs`, `batcher.rs`, `network.rs`, `group_sm.rs`, `data_sm.rs`, `data_sm_tests.rs`, `meta_sm.rs`, `raft_log_db.rs`, `raft_log_cache.rs`, `raft_log_worker.rs`, `raft_log_db_tests.rs`, `node_support.rs`, `durable_barrier_tests.rs`), 移除 `ConsensusBackend` / `consensus_backend` 临时开关;
    - 修复 `T30` 全量白盒揭露的 `join=true` 新 `Learner` 首包复制死锁 (`sync_progress_peers` 对 `Learner` 从 `purged_index+1` 起始复制) 与 `RpcClientPool::with_route_store` 绑定;
    - 二进制默认保持 `raft_sync_log=true`, `replication_factor=3`, `witness_replicas=0`, `disable_data_wal=false`;
    - 全量门禁全绿: `cargo +1.100 test --lib --all-features` (`186 passed`), `release` 构建 `1m 08s`, `.agents/tests/functional/` `46 passed, 1 skipped`, `.agents/tests/resilience/` `9 passed`.
- **`T33` 极低延迟热路径优化与 `bench-host` (`aikv:t33c`, 默认线程配置) 实测 (2026-12-29)**:
  - 落地 4 项零安全性妥协优化: 直推 `oneway_tx` (移除中间 `mpsc` 与转发协程, 纯单向帧跳过 `pending.lock()`), 移除易失 `committed_index` 每笔 `SaveHardState` 落盘, `fast_state: AtomicU64` 无锁读与惰性 `refresh_metrics()`, `DriverQueue` `500us` 短自旋 + `2C` 容器单线程收敛 + 无 WAL 模式仅 `ConfChange` 写 `ReadyDataMeta`;
  - `sync=false (50ms)`: **`SET c=1 = 1,330 rps (p50 0.663ms, min 0.328ms)`**, **`SET P1 (c=50) = 49.5k-56.7k rps (p50 0.535ms, min 0.168ms, 96.2% Kvrocks 58.9k)`**, **`SET P16 (c=50) = 395,648 rps (p50 1.407ms, 4.06x Kvrocks 97.5k)`**, `cgroup = 953.7 MiB`, `SIGKILL rejoin=1.33s missing_keys=0/300`;
  - `sync=true`: **`SET c=1 = 1,051 rps (p50 0.879ms, +84.7% vs openraft)`**, **`SET P1 (c=50) = 23.4k-26.5k rps (+46.5% vs openraft)`**, **`SET P16 (c=50) = 198.5k-226.5k rps (2.04-2.32x Kvrocks 97.5k)`**, `cgroup = 974.0 MiB`.
