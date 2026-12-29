---
status: Accepted
date: 2026-12-28
components: [cluster, storage, server, common]
related:
  - 0010-streaming-snapshot-and-dynamic-multiraft
  - 0019-cluster-wal-free-apply-with-flush-barrier
  - 0021-cluster-strong-consistency-write-path-optimization
  - 0022-raft-log-wal-prezero-preallocation
  - 0024-raft-logdb-bloom-off-keep-lz4
  - 0025-lua-cluster-key-contract-and-script-coalescing
supersedes:
superseded_by:
reason:
---

# ADR-0026: Memory-Quorum MultiRaft, 共识日志快路径与 Log-Only Witness 演进规划

## 1. 问题与背景

在完成 T5 (`DataDB` 无本地 WAL + `DurableApplyBarrier`), T9 (集群强一致写路径), T10 (`RaftLogDB` 32 MiB WAL 预零预分配), T14 (`RaftLogDB` 关 Bloom 保留 Lz4) 与 T18/T19/T20 (Lua 声明式 `KEYS` 校验与 `ClusterScriptCoalescer`) 后, `AiKv` 强一致 `RF = 3` 集群的高并发吞吐已经超过异步主从基线 (`bench-host` 6x2C/2G 实测 `SET P16 = 177.1k ops/s`, 高于 Kvrocks 6 节点异步复制 `97.5k ops/s`; 热点同 key Lua `c=128` 达 `17.1k ops/s` (`sync=true`) 与 `23.1k ops/s` (`sync=false`); 6 节点内存峰值由 `9.7 GB` 降至 `3.0-3.1 GB`).

当前仍有两类明确需求尚未被既有默认模式完全覆盖:

1. **极低并发写延迟 (`c=1` / 单连接串行写)**:
   - `bench-host` 实测热点 Lua `c=1` 下 `raft_sync_log=true` 为 `486.6 ops/s` (约 `2.05 ms`), `raft_sync_log=false` 为 `706.7 ops/s` (约 `1.41 ms`).
   - 物理拆解表明: 去掉每批 `fdatasync` 仅省下约 `0.64 ms`, 剩余约 `1.41 ms` 中本地引擎与锁仅占约 `0.20 ms`, 同机房 1 次 LAN RTT 约 `0.15-0.25 ms`, 其余约 `0.95-1.05 ms` 消耗在热路径的多次跨运行时/跨 OS 线程跳转 (`WorkerRuntime -> ConsensusRuntime -> LogIoWorker -> RpcClientPool -> Follower AppendWorkerPool -> Follower LogIoWorker -> ApplyWorker -> WorkerRuntime`) 以及双端将短生命周期共识日志写入完整 LSM 树 (`RaftLogDB`).
2. **存储与压实副本成本 (`RF=3` vs `RF=2`)**:
   - 3 份完整业务副本相比 2 份副本多占用约 1/3 的静态 `DataDB` SST 磁盘, `BlockCache` 压力与后台 Compaction CPU.

从第一性原理拆解 100 分安全性与对应物理代价:
- 零静默损坏与零主备分叉 (30 分) + 零脑裂与免疫容器节流/VM 暂停 (25 分) + 单节点 `kill -9`/整机断电/永久毁盘与切主 `RPO = 0` (25 分) + 单机进程重启恢复 (10 分) = **90+ 分安全 (实际约 93 分)**, 其不可绕过的物理下界仅为 **1 次跨故障域内存法定人数 RTT**, 无需每次写入同步 `fdatasync`;
- 只有防「多数派独立节点在毫秒级窗口内同时瞬时断电」的最后 7-10 分需要每批强刷物理盘 `fdatasync`.

同时, 代码审校暴露了当前 `raft_sync_log = false` 存在一处控制面隐患: `src/cluster/raft_log_db.rs` 与 `src/cluster/raft_log_worker.rs` 由单一 `LogIoWorker` 与单一 `sync_log` 开关共同服务 `META_GROUP_ID (0)` 与全部 `DataGroup (1..=N)`, 关闭 `raft_sync_log` 时 `MetaRaft` 的普通 `Append` 也会跳过 `sync_data`, 弱化控制面路由与成员变更权威.

## 2. 最终决策

**否决以裸异步 `AsyncPrimary` 替换或重构数据面的激进方案**, 采用 **「黄金方案 1: `Memory-Quorum MultiRaft` + 共识日志热路径去跳 + 可选 `Log-Only Witness`」** 三阶段渐进演进路线. 二进制默认配置始终保持 `raft_sync_log = true` 与 `RF = 3` 满强一致 (100 分安全) 不变; 新增能力全部以显式 opt-in 交付并 100% 复用既有 `OpenRaft`, `SlotMigration`, `MembershipReconciler`, `SlotOwnerFence`, `DurableApplyBarrier`, `ClusterWriteCoalescer` 与 `ClusterScriptCoalescer`.

### 2.1 Phase 1 (P0, T22): `MetaRaft` 强刷隔离与 `Memory-Quorum` 安全基线

- **控制面强制同步刷盘**: `LogIoCmd::Append` 显式携带 `group_id` (或 `force_sync: bool`); 凡批内包含 `META_GROUP_ID (0)`, 无论 `ClusterConfig::raft_sync_log` 取值如何, `LogIoWorker` 均强制以 `sync = true` 落盘, 彻底隔离 `MetaRaft` 权威与 `DataGroup` 数据面刷盘策略.
- **数据面定时刷盘收敛暴露窗口**: 当 `raft_sync_log = false` 时, 新增可选配置 `ClusterConfig::raft_log_async_sync_interval_ms` (默认 `0` 表示禁用; 建议 opt-in 模板设为 `50-100 ms`), 由后台线程周期调用 `RaftLogDB::sync_wal()` 并在优雅停机时强制 `sync_wal()`, 将多数派同时瞬时断电的页缓存暴露窗口压缩至毫秒级; `SaveVote`, `TruncateAfter`, `Purge` 与 `PurgeGroupAll` 控制屏障维持始终强制 `sync = true`.
- **显式分级 RPO 契约与部署校验**:
  - `raft_sync_log = true` (默认): 全场景 `RPO = 0` (强一致, 100 分).
  - `raft_sync_log = false` (opt-in `Memory-Quorum`, ~93 分): 进程 `kill -9`, 单节点整机断电, 单节点永久毁盘与切主均 `RPO = 0` 且零脑裂; 仅多数派节点在异步刷盘窗口内同时瞬时断电可能丢失未刷盘尾日志; 文档与部署模板须要求副本跨故障域/独立供电域放置.
- **验收门禁**: 白盒验证 `raft_sync_log = false` 下 `META_GROUP_ID` 仍强制同步且定时 `sync_wal` 生效; `bench-host` 补齐单节点强杀/双副本存活切主故障矩阵 (0 丢数, 0 协议错误) 与同会话多轮 `P1 / P16 / Lua c=1..128` 对照.

### 2.2 Phase 2 (P1, T23): 共识写路径去跳与轻量顺序分段日志

- **先量化后重构**: 先在 `bench-host` 对 `c=1` (`1.41 ms`) 与 `P1` 写路径做分段计时与 `perf` 剖析, 精确拆分 `WorkerRuntime`, `ConsensusRuntime`, `LogIoWorker`, `RpcTransport`, `AppendWorkerPool`, `RaftLogDB` 与 `DataStateMachine::apply` 各自占比.
- **轻量顺序分段日志引擎**: 针对 Raft 日志「按组顺序追加, 热尾点查/顺序读, 整前缀裁剪, 偶发尾部截断」的访问特征, 评估并以独立日志存储实现替换或旁路完整 LSM 树 `RaftLogDB` (预零定长段文件 + 内存热尾索引 + 崩溃尾校验):
  - `sync = false` 路径避免每批切换至阻塞 `LogIoWorker` OS 线程并消除 LSM MemTable / Compaction 写放大;
  - `sync = true` 路径复用预零段文件与组提交 `fdatasync`, 降低 CPU 与尾延迟毛刺;
  - 严格保持 `SaveVote` / `TruncateAfter` / `Purge` 强屏障, 零日志空洞不变量与 `DurableApplyBarrier` 延迟回收契约.
- **热路径去跳与零拷贝收口**: 收口 Leader 复制流与 Follower `AppendWorkerPool` 中冗余的通道转发与二次序列化开销; 保持 `SlotLock` -> 升序 `KeyLock` 锁序, `ClusterWriteCoalescer` / `ClusterScriptCoalescer` 合批器以及 `client_write` apply 后释锁红线不变.
- **验收门禁**: `bench-host` 上 `raft_sync_log = false` 时 `c=1` 写延迟较基线 `1.41 ms` 显著下降 (目标 `<= 0.70 ms`, 降幅 `>= 40%`), `raft_sync_log = true` 无回退, `P16` 与 `Lua c=128` 持平或提升, 强杀/截断/裁剪/快照恢复矩阵 100% 通过.

### 2.3 Phase 3 (P2, T24): `DataGroup` 可选 `Log-Only Witness` 轻仲裁副本

- **设计目标**: 在不退回 `RF = 2` 死锁悖论, 不放弃切主 `RPO = 0` 且复用约 90% 现有 MultiRaft 控制面的前提下, 回收约 1/3 的业务存储 (`DataDB` SST), 缓存与 Compaction CPU 成本.
- **副本拓扑与角色契约 (`2 DataReplica + 1 Witness`)**:
  - `GroupTopology` 区分完整数据副本与轻仲裁 `Witness` 成员, 保持 3 节点 `OpenRaft` 投票法定人数 (`quorum = 2`);
  - `Witness` 正常参与 `Vote` / `PreVote` 与 `RaftLogDB` (或分段日志) 追加确认, **不将 `DataBatch` 写入 `DataDB` (`MetaCF`/`SubkeyCF`), 不占业务 `BlockCache`/`HotKeyCache`, 不触发业务 Compaction**;
  - `Witness` 禁止长期担任 `DataGroup` Leader (通过不参与常规客户端路由, 选举后立即 `transfer_leader` 或仅作仲裁投票), 不承接客户端读写或 `READONLY` 读.
- **关键安全不变量**:
  1. **数据副本底线**: 任一 `DataGroup` 内完整 `DataReplica` 数量必须 `>= 2` (配置与 `MembershipReconciler` 强校验, 严禁 `1 DataReplica + 2 Witness`);
  2. **轻量快照安装**: `Witness` 落后触发快照安装时仅同步更新轻量元数据位点 (`last_applied` 与 `last_membership`), 不拉取也不导入业务 SST, 避免将业务快照流量灌入 Witness;
  3. **日志保留与恢复**: 当 1 个 `DataReplica` 永久损毁时, 剩余 `DataReplica + Witness` 仍可无中断继续写入, 并以存活 `DataReplica` 为快照源加速补齐新 `DataReplica`;
  4. **迁移与调谐兼容**: `SlotMigration` 仅在源/目标组的 `DataReplica` 之间导出与安装 SST (`Witness` 仅推进日志位点); `MembershipReconciler` 保证 2 `DataReplica` + 1 `Witness` 严格异节点/异故障域放置.
- **触发条件与默认值**: 默认关闭 (`witness` 仅作可选拓扑策略), 仅在 Phase 1/2 落地且业务明确存在 1/3 磁盘/Compaction TCO 降本需求时立项, 须通过「1 个 `DataReplica` 永久毁盘 + 持续写入 + 新副本全量补齐 + 切主/迁槽」黑盒容错矩阵验收.

## 3. 否决的备选方案

- **备选方案 A: 裸异步主备 `AsyncPrimary` (RF=2, 主写本地 `DataDB` WAL 立即返回 OK + 内存 `ReplRingBuffer` + `MetaRaft` 租约)**:
  - **否决原因**:
    1. **安全性跌破底线 (~52 分)**: 异步复制无法承诺整机断电或切主 `RPO = 0`, 切主必然丢尾部已确认写并导致 `INCR`/Lua 重试语义错乱; 「进程 `kill -9` 重启 0 丢数」仅覆盖 OS 页缓存未掉电的局部场景;
    2. **租约防脑裂与控制面漏洞**: `2C/2G` 容器 CFS 节流与 VM suspend 会破坏本地单调时钟假设并触发 TOCTOU 双主双确认; 若将 1Hz 续约塞入 `RouteSnapshot`, `MetaStateMachine::persist_state` 每次都会全量序列化 `16384` 槽并刷新 `SlotOwnerFence` 与唤醒 `MembershipReconciler`, 引发控制面风暴;
    3. **写序与快照切点撕裂**: 移除 OpenRaft 后失去 `512` 条带全局定序器, 并发直写 `DataDB` 会导致物理提交序与 LSN 序倒挂及快照切点丢数;
    4. **源码级集合静默损坏隐患**: 现有 `install_slot_range_from_ssts` 仅清理 `MetaCF` 而不清理 `SubkeyCF`; 在异步主备老主恢复场景下, 老主与新主对同一集合可能持有相同 `CollectionVersion`, 老主未复制的孤儿 `Subkey` 会绕过 `SubkeyFilter` 永久复活并破坏集合元计数;
    5. **内存红利倒退**: 强制重新启用 `DataDB` 本地 WAL 将吐回 T5 省下的 `65%` 集群内存 (`9.7 GB -> 3.0 GB`), 叠加每组 `64 MiB` `ReplRingBuffer` 在 `2C/2G` 容器极易 OOM;
    6. **工程 ROI 过低**: 绕过 T19 `ClusterScriptCoalescer` 会损失热点脚本合批收益; 全量双轨重写 `GroupRegistry`, `MembershipReconciler` 与 `MigrationManager` 真实工期需 2-3 个月而非 4-5 周.
- **备选方案 B: PacificA 范式 `RF=2 Memory-Sync` + `MetaRaft` CAS 自动降级重配置**:
  - **暂缓/否决作为当前主线原因**: 该方案在理论上可达 ~92 分安全 (先推备机内存获 `epoch` 确认再提交主节点 `DataDB`, 可免疫 VM 冻结脑裂, 零孤儿 `Subkey` 污染且切主 `RPO = 0`, `c=1` 约 `0.40-0.45 ms`), 显著优于裸异步 `AsyncPrimary`; 但仍须脱离 `OpenRaft` 自研整套数据面复制协议, `MetaRaft` CAS 缩容降级状态机与双轨迁槽/成员变更, 工程周期约 6-10 周且引入单副本修复窗口风险. 黄金方案 1 可在复用 90% 现有基础设施的前提下获得 93 分安全, 接近的延迟 (`~0.60 ms`) 与同等 1/3 数据副本降本; 仅当 Phase 2 完成后仍被证实 `0.60 ms -> 0.40 ms` 为核心瓶颈时再单独评估.
- **备选方案 C: 不改代码直接在线上模板开启现有 `raft_sync_log = false`**:
  - **否决原因**: 当前 `LogIoWorker` 未区分 `META_GROUP_ID` 与 `DataGroup`, 直接关闭会一并弱化 `MetaRaft` 持久性; 必须先完成 Phase 1 (T22) 隔离 `MetaRaft` 强刷并补齐定时 `sync_wal` 与 RPO 契约验收.

## 4. 影响与妥协代价

- **正面收益**:
  - 守住默认强一致主线 (`raft_sync_log = true`, `RF = 3`, 100 分安全) 不受影响;
  - Phase 1 (T22) 以 1-2 天极小改动交付安全的 93 分 `Memory-Quorum` opt-in 模式, 单节点故障与切主严格 `RPO = 0`;
  - Phase 2 (T23) 消除热路径冗余线程跳与 `RaftLogDB` LSM 写放大, 同时惠及 `sync = false` 与 `sync = true` 两种模式的延迟与 CPU;
  - Phase 3 (T24) 通过 `Log-Only Witness` 在保持 3 节点法定人数与 0 丢数前提下省去 1/3 `DataDB` 磁盘, 缓存与 Compaction 开销, 且复用现有 `OpenRaft` 控制面.
- **妥协与限制**:
  - `raft_sync_log = false` 无法抵抗「多数派独立节点在异步刷盘窗口内同时瞬时断电」, 必须通过跨机架/独立供电部署与显式业务 SLA 契约管控;
  - Phase 2 若引入轻量顺序分段日志, 需要完整的崩溃恢复, 尾部校验, 截断/裁剪与旧日志迁移/清理白盒及黑盒测试;
  - Phase 3 引入 `Log-Only Witness` 会增加 `GroupTopology` 角色字段与 `MembershipReconciler` 放置约束复杂度, 且在 1 个 `DataReplica` 永久毁盘期间快照恢复依赖唯一存活 `DataReplica`, 需严控补齐速率与告警门禁.
- **2026-12-28 本地实现与微基准记录**:
  - Phase 1 (T22): 已完成 `META_GROUP_ID` 强制 `sync=true` 隔离, `ClusterConfig::raft_log_async_sync_interval_ms` 后台定时与停机 `sync_wal`, `INFO`/`/metrics` 指标与白盒验证 (`clu_log_11`);
  - Phase 2 (T23): 已完成 `AppendWorkerPool` 低并发自适应直通快路径与 `SegmentLogDB` (`ClusterConfig::raft_log_backend=lsm|segment`, 默认保持 `lsm`, `sync=false` 去 OS 线程跳, 零拷贝 `DataBatch` 帧, 预零尾/CRC 撕裂截断恢复与 O(1) 整段前缀卸载). 本机 3 节点 release 微基准 (`bench_c1_latency_lsm_vs_segment`, 200 次 `c=1` 写): `lsm_sync_true` `3235 ops/s` (avg `306us`, p50 `301us`, p99 `431us`), `lsm_sync_false` `3239 ops/s` (avg `306us`, p50 `298us`, p99 `449us`), `segment_sync_true` `3210 ops/s` (avg `309us`, p50 `297us`, p99 `657us`), `segment_sync_false` `3350 ops/s` (avg `296us`, p50 `283us`, p99 `653us`). 分段计时 (`bench_c1_per_hop_breakdown`): `encode p50=1.47us`, `DataDB(no-WAL) apply p50=1us`, 本地日志 `append p50`: `lsm_sync_true 20us` (p99 `32us`), `lsm_sync_false 19us` (p99 `43us`), `segment_sync_true 21us` (p99 `404us`), `segment_sync_false 3us` (p99 `13us`, 较 LSM `6.3x` 加速); 端到端 `e2e p50`: `294 / 286 / 292 / 275 us`, 剩余 `266-273us` (占比 `>90%`) 位于 OpenRaft 调度 + RPC 往返 + Follower 复制. 因此默认保持 `lsm`, `segment` 作为 `sync=false` 低写放大 opt-in;
  - Phase 3 (T24): 已完成 `ClusterConfig::witness_replicas` (默认 `0`, 强校验 `RF>=3` 且 `DataReplica>=2`), `GroupTopology::witnesses`, `DataStateMachine` 零业务写 Witness 模式, `StagedSnapshot::WitnessMeta` 零 SST 快照传输/安装, Leader 自动禅让, `SlotMigration` 跳过 Witness 推送以及 3 节点 `2 DataReplica + 1 Witness` 容错白盒 (`clu_wit_01`);
  - **2026-12-28 远端 `bench-host` (`6x2C/2G` ext4, 16 groups, RF=3, `disable_data_wal=true`, load cpuset `12-23`) 实测结果**:
    - 四方同会话压测 (全部 `lua_cnt_final=49000` 零丢更新, `data_db_wal_bytes=0`, 0 协议错误):
      - `lsm_sync_true`: `SET c=1` `577 rps` (avg `1.70ms`, p50 `1.68ms`, p99 `2.25ms`), `SET P1` `18.38k`, `SET P16` `135.8k`, `Lua c=1` `526 rps` (`1.86ms`), `Lua c=32` `8.02k`, `Lua c=128` `20.18k`, 总 cgroup `841 MiB`, `raft_log_wal` `30.1 MiB` (`6` 文件);
      - `lsm_sync_false` (`async_sync=50ms`): `SET c=1` **`864 rps`** (`+50%`, avg `1.12ms`, p50 `1.10ms`, p99 `1.61ms`), `SET P1` **`23.88k`** (`+30%`), `SET P16` **`158.3k`** (`+17%`), `Lua c=1` **`883 rps`** (`+68%`, `1.10ms`), `Lua c=32` **`10.32k`** (`+29%`), `Lua c=128` **`20.94k`**, 总 cgroup **`937 MiB`**, `raft_log_wal` `80.5 MiB` (`6` 文件), `meta_forced_syncs=96`, `unsynced_append_batches=178225`, `async_sync_count=2327`, `async_sync_failures=0`;
      - `segment_sync_true`: `SET c=1` `349 rps` (`2.82ms`), `SET P1` `12.58k`, `SET P16` `119.0k`, `Lua c=1` `322 rps`, `Lua c=32` `4.84k`, `Lua c=128` `13.11k`, 总 cgroup `2,162 MiB`, `raft_log_wal` **`1,728 MiB` (`54` 文件)**;
      - `segment_sync_false` (`async_sync=50ms`): `SET c=1` `858 rps` (`p50=1.007ms` 最快, 但 **`p99=5.86ms`**), `SET P1` `15.42k`, `SET P16` `105.8k`, `Lua c=1` `719 rps`, `Lua c=32` `9.67k`, `Lua c=128` `20.28k`, 总 cgroup **`2,152 MiB`**, `raft_log_wal` **`1,728 MiB` (`54` 文件)**.
      - **关键结论**: 当前 per-group `SegmentLogDB` 因按组预零 `32 MiB` × `54` 个段文件导致内存与磁盘暴涨 (`1.73 GiB`) 并触发 p99 抖动, 明确保持 `raft_log_backend="lsm"` 默认 (未来若重启分段日志优化, 必须改为**节点级共享单 WAL**).
    - **T22 强杀容错矩阵 (`lsm_sync_false + disable_data_wal=true + async_sync=50ms`)**: 写入 500 键 -> `SIGKILL` 强杀 Leader (`node 3`) -> 期间续写 200 键 -> 重启恢复 -> 全量校验 **`missing_keys=0`**, `data_db_wal_bytes=0`, `meta_forced_syncs=96`, `async_sync_count=1146`, `async_sync_failures=0`.
    - **T24 6 节点 `2 DataReplica + 1 Witness` TCO 与容错实测 (`120k × 512B`, 4MB write buffer, `SAVE` 后)**:
      - `witness_groups_per_node = {1:3, 2:3, 3:3, 4:3, 5:2, 6:2}`;
      - 总 `est_keys`: `rf3_full` `359,961` (`120k×3`) -> `rf3_witness` **`239,986`** (`120k×2`, **精确 `-33.33%`**);
      - 总 `compaction_written_bytes`: `46.8 MB` -> **`20.6 MB`** (**`-56.0%`**, 5/6 节点从 `7.8 MB` 降至 `2.6 MB`);
      - 总 `meta_sst_bytes`: `49.4 MB` -> `46.0 MB` (`-6.9%`, 小工作集下 5/6 节点尚未触发 L0->L1 压实去重, 更大工作集随压实收敛至 `-33%`);
      - 在线 `CLUSTER MIGRATE` (`slot 11773`) **`MIGRATE_RESULT: ok OK`, `MIGRATE_MISSING=0`**;
      - 毁盘 (`SIGKILL` + 清空 `victim=4` 全部 `data/` 与 `raft_log/`) 后在线续写 100 键 **`SURVIVOR_MISSING_AFTER_WIPE=0`**.
      - 发现并记录待独立跟进项: 节点原地抹空全盘且不更换 `node_id` 重启后, 其 `DataGroup` 可恢复但 `MetaRaft` `cluster_slots_assigned` 长时间停留 `0` (需专项排查 `MetaRaft` 对空盘同名节点重放/快照策略).
