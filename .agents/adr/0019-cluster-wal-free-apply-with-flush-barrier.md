---
status: Accepted
date: 2026-12-18
components: [storage, cluster, common]
related: [0002-dual-db-and-three-cf-storage-layout, 0010-streaming-snapshot-and-dynamic-multiraft, 0017-cluster-hotpath-buffered-rpc-and-group-coalescing]
supersedes:
superseded_by:
reason:
---

# ADR-0019: 集群模式 DataDB 无本地 WAL 应用与持久化位点屏障

## 1. 问题与背景

集群模式下每次业务写入已经先经 `RaftLogDB` 完成共识与持久化, `DataStateMachine` 应用时 `DataDB` 又重复写入一条本地 WAL. `DataDB::apply_batch` 与 `write_raw_batch` 当前固定 `disable_wal: false`, 导致每条写入额外产生本地 WAL 编码, 写入拷贝, 页缓存占用, 轮转与崩溃恢复重放开销.

`AiDb` 已经实现 `WriteOptions.disable_wal` 与 `DbOptions::use_wal`, 表面上看只需翻转标志, 但 `ADR-0010` 已明确指出该方案存在静默丢数风险, 不能直接开启, 原因包括:

1. **跨列族刷盘顺序竞态**: `MetaCF`, `SubkeyCF`, `RaftMetaCF` 独立刷盘; 若 `RaftMetaCF` 中的 `last_applied` 落盘而业务数据列族尚未落盘, `kill -9` 重启后状态机报告已应用到较新位置, 但业务数据缺失;
2. **共识日志裁剪竞态**: `openraft` 在快照后调用 `purge` 删除 `RaftLogDB` 旧日志; 若 `DataDB` 仅把数据留在 `MemTable` 而日志已被裁剪, 重启后既无日志可重放也无落盘数据, 造成永久丢数;
3. **非普通批次路径**: `MetaStateMachine::persist_state` (路由快照), 快照安装 `install_snapshot`/`install_staged_dir`, 槽迁移 `install_slot_range_from_ssts`, 离组清理 `cleanup_group_data` 都直接写 `DataDB` 并同步等待成功, 关闭 WAL 后必须保证它们在返回共识成功前已正确持久化;
4. **恢复水位语义**: 关闭 WAL 后重启 `DataDB` 只能从 SST 与 `Manifest` 恢复, 内存表数据丢失; 状态机必须以持久化水位启动并由 `openraft` 从 `RaftLogDB` 重放其后的已提交日志.

因此这是一项正确性敏感改造, 需要显式持久化位点屏障, 而不是简单配置开关.

## 2. 最终决策

1. **集群模式关闭 `DataDB` 本地 WAL**:
   - 仅在集群模式对状态机应用路径禁用 `DataDB` 本地 WAL; 单机模式保持 WAL 不变; `RaftLogDB` 继续保留独立且强刷盘的共识 WAL (`raft_sync_log` 语义不变);
   - 集群模式普通 `DataBatch` 应用仅写入 `DataDB` 内存表并返回 `EntryResponder`, 持久性由多数派 `RaftLogDB` 提供;
   - 提供配置开关允许回退到 WAL 模式用于故障对照与灰度; **二进制默认保持关闭 (`disable_data_wal = false`), 单机模式始终使用本地 WAL**; 2026-12-18 远端 6 节点 `2C/2G` v3.1-fixed 对照显示, 早期同步屏障在 RaftCore 内等待刷盘导致写阶段 P999 200–500ms 并两次触发 `TRYAGAIN slot 2073 leader lease expired`, 且 p0 QPS 无收益, 故在异步协调器与压测准入完成前不得默认开启. 2026-12-24 T5 完成强杀/快照/迁移/优雅重启黑盒矩阵与快照发布修复后, 内部集群部署模板默认开启 (`cluster-6`/`cluster-3` 显式 `disable_data_wal = true`).
2. **引入节点级后台持久化应用位点屏障 (`DurableApplyBarrier`)**:
   - 普通应用批次使用的 `RaftMetaCF` 位点仅作运行时状态, 不作为重启恢复权威; 恢复权威为每个共识组的持久化水位标记;
   - 屏障按严格顺序推进水位: 先确保所有业务数据列族 (`MetaCF` 与 `SubkeyCF`) 已刷盘并完成 `Manifest` 持久化, 再批量写入覆盖组的持久化应用位点与成员配置并刷盘 `RaftMetaCF`; 屏障串行且目标水位单调不回退;
   - **不得在 openraft RaftCore 的 `purge` 调用链中同步等待刷盘**: `GroupLogStore::purge` 仅异步入队 `upto_index` 并立即返回; 节点级后台协调线程合并多组请求完成刷盘与标记持久化后, 再异步触发 `LogIoWorker` 物理日志回收与 `TAG_PURGED` 持久化; 回收失败的日志保留待重试/重启安全; `TAG_PURGED` 写入保持单调不回退;
   - 同步 `flush_group_until`/`flush_group_latest` 仅用于快照安装、槽迁移、离组清理与控制面测试, 不进入写热路径; `purge` 入队或协调线程不可用时保守回退同步持久化;
   - `DataDB`/`AiDb` 需要提供可等待的多列族刷盘推进与持久化水位读取能力 (不得仅依赖异步后台刷盘).
3. **所有持久性边界接入屏障或同步刷盘**:
   - **日志裁剪**: `GroupLogStore::purge` 无 WAL 模式将请求交由后台协调器, 物理删除 `RaftLogDB` 日志前必须确认对应组持久化应用位点不落后于被裁剪日志索引; `purge_group_all` 在离组时同步完成屏障; 后台协调器暴露刷盘批次数/失败数/待回收组数与最大位点差指标;
   - **快照安装**: `DataStateMachine::install_snapshot` 在向 `openraft` 返回成功前, 必须刷盘导入的业务数据并持久化新应用位点;
   - **槽迁移与范围卸载**: `InstallSlotRange`/`PurgeMigratedSlot` 应用涉及外部 SST 导入与范围删除, 返回前须保证对应数据与位点的持久顺序, 避免被后续 purge 越过;
   - **`MetaRaft` 状态机**: 路由快照与应用位点位于 `RaftMetaCF`, 关闭 WAL 后 `persist_state` 必须通过屏障或显式刷盘 `RaftMetaCF` 保证持久; `MetaRaft` 日志裁剪同样遵守屏障;
   - **离组清理**: `cleanup_group_data` 删除位点与槽位范围后必须刷盘, 不得在崩溃后复活已清理元数据.
4. **启动恢复与故障保护**:
   - 启动时读取各组持久化应用水位作为状态机初始 `last_applied`; 若 `RaftLogDB` 日志范围不足以覆盖其后的所有已提交日志且无可用快照, 必须显式失败或触发从 Leader 安装快照, 严禁静默以陈旧状态继续服务;
   - 指标与 `INFO` 暴露持久化水位, 已应用水位差 (`applied - durable`), 屏障耗时与本地 WAL 节省字节; 配置校验包含快照阈值与日志保留约束.
5. **验证与灰度**:
   - `AiDb` 侧补充多列族刷盘屏障/持久水位白盒测试;
   - `AiKv` 侧以极小 `snapshot_logs_threshold` 强制触发快照与日志裁剪, 覆盖 `kill -9` 在数据刷盘前, 数据刷盘后位点刷盘前, 位点刷盘后日志裁剪前, 快照安装与槽迁移中途等故障点;
   - 回归集群模式下写吞吐, P99 延迟, 重启恢复时间与本地 WAL 字节下降; 灰度默认关闭, 通过容错黑盒后再开启.

## 3. 否决的备选方案

- **备选方案 A: 直接把 `disable_wal` 改为 `true` 并依赖现有 `RaftMetaCF` 位点**:
  - **放弃原因**: 正是 `ADR-0010` 已否决的方案; 独立刷盘会让位点领先数据, 且日志裁剪后无法回放, 导致 `kill -9` 静默丢数.
- **备选方案 B: 仅对业务列族关闭 WAL, 保留 `RaftMetaCF`/`MetaRaft` 走本地 WAL**:
  - **放弃原因**: 位点与业务数据仍分属 WAL 与无 WAL 两条持久路径, 失去跨列族一致性; 日志裁剪与快照安装仍存竞态, 且保留大部分 WAL 管理复杂度.
- **备选方案 C: 定时后台刷盘后推进位点, 但不与 `purge` 耦合**:
  - **放弃原因**: 两次刷盘之间若发生日志裁剪与宕机仍有丢数窗口; 仅适合作为降级容错, 不能满足强一致持久性.
- **备选方案 D: 单机模式也关闭 WAL**:
  - **放弃原因**: 单机没有共识日志冗余, 关闭 WAL 会直接丢失最后刷盘后的已确认写入.
- **备选方案 E: 依赖 `openraft` 快照本身作为持久存储**:
  - **放弃原因**: 当前实现快照从状态机 `DataDB` 视图实时构建, 并非独立于 `DataDB` 的持久副本; 若 `DataDB` 丢数与日志已裁剪, 快照同样缺失.

## 4. 影响与妥协代价

- 2026-12-21 状态: 默认关闭 `disable_data_wal`; 启用后后台协调器替代 RaftCore 内同步刷盘, purge 在慢刷盘下立即返回, 刷盘失败不推进水位且不删除日志; 热键缓存与无 WAL 试验独立开关 (`storage.hot_cache_bytes=0`, `cluster.disable_data_wal=false`).
- 2026-12-21 修复后远端验证 (`bench-host`, 6x2C/2G, v3.1-fixed 全量 24 阶段重复 3 次, `disable_data_wal=true`): 0 次协议错误/leader lease 超时; p0 阶段 QPS 几何均值 `0.980x`, 全阶段 `1.017x`; 6 容器内存峰值中位数 `3.3GB` vs 基线 `9.6GB`; 单次全量指标累计持久化刷盘 417 批, 失败 0, 待回收 0, DataDB 本地 WAL 写入 0 B 而 RaftLogDB 独立 WAL 约 7.17GB.
- 2026-12-21 P4 合批优化: 后台协调器增加 5ms 合批窗口, 全量单次刷盘批次由 417 降至 384 (-8%), 最大水位滞后由约 9.5k 降至约 7k; 6 个写/混合阶段对照 p0 QPS `1.048x`; 全量 24 阶段 vs 同期默认配置 p0 `1.009x` / 全阶段 `1.008x`, 内存约 `3.0-3.1GB` vs `9.7GB`, 仍 0 失败.
- 2026-12-24 T5 收尾: 新增黑盒故障矩阵覆盖无本地 WAL 下强杀前/后刷盘与 purge, follower 停机期间触发快照安装, 双节点强杀, 全节点优雅重启与迁槽中途强杀 (`.agents/tests/resilience/test_cluster_wal_free_crash_matrix.py`, 3 项通过), 并修复 Data/Meta 状态机 `get_current_snapshot()` 未随快照构建更新导致落后 follower 反复收到旧快照无法追平的缺陷. 无本地 WAL 下 `DataDB` 本地 WAL 指标保持 0 B, `raft_durable_flush_failures=0`, `raft_durable_pending_purges=0`, `raft_durable_applied_lag_max <= 512` (小阈值压测). 基于该验证, 内部集群模板 `cluster-6`/`cluster-3` 默认开启 `disable_data_wal = true`; 二进制默认仍为 `false` 并保留单机本地 WAL.

- **正面收益**: 消除集群写路径中重复的 `DataDB` 本地 WAL 编码, 写入与页缓存占用, 降低写放大与重启日志重放时间, 提升集群写吞吐与尾延迟稳定性.
- **妥协与限制**: 并非一行配置改动; 新增屏障协调, 多列族持久推进, 日志裁剪/快照/迁移钩子与恢复校验, 可能增加日志裁剪时延与实现复杂度; 强依赖 `RaftLogDB` 保留策略正确; 需完整故障注入与对照基准后才能默认启用.
