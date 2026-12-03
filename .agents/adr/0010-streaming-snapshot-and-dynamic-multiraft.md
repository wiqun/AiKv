---
status: Accepted
date: 2026-12-03
components: [cluster, storage, server, common]
related: [0002-dual-db-and-three-cf-storage-layout, 0004-multiraft-pipeline-and-lightweight-rpc, 0008-reuseport-direct-worker-and-consensus-runtime]
supersedes:
superseded_by:
reason:
---

# ADR-0010: 流式分块快照, 集群热路径收敛与方案 A 动态 MultiRaft 演进

## 1. 问题与背景

重构后的 `AiKv` 集群已跑通静态对称 MultiRaft 闭环, 但在迈向大容量与多机弹性扩展生产环境时, 源码审计暴露出以下结构性瓶颈与缺陷:
1. **快照构建竞态与 `64 MiB` 内存天花板**: `DataStateMachine::get_snapshot_builder` 未同步锁定 `DataDB` `Snapshot`, 导致异步导出可能混入晚于 `last_applied` 的新写入; 同时 `RpcTransport` `64 MiB` 单帧硬上限与 `current_snap` 内存常驻导致单 `DataGroup` 超 `64 MiB` 即同步失败或 OOM;
2. **日志裁剪毛刺与热路径冗余跨池跳转**: `RaftLogDB` 队列无界且 `purge` 逐条扫描上万日志键执行点删阻塞全节点 `LogIoWorker`; `ClusterBackend` 将全部常规集群读写均卸载至 `StorageWorkerPool`, 叠加多余跨线程调度;
3. **静态对称拓扑阻塞横向扩缩容**: `ClusterNode` 启动时将全部 `DataGroup` 以不可变 `FxHashMap` 全量挂载并固化 `RF = N_nodes`, `RpcClientPool` 独立维护静态节点表而未对齐 `RouteStore`, Leader 均衡仅执行一次, 且缺少安全的多阶段成员变更对账机制.

## 2. 最终决策

将集群生产化演进切分为两个独立可上线里程碑 (**M1 3 节点大容量稳定版** 与 **M2 方案 A 在线扩缩容**), 通过深模块边界收口复杂度:

1. **M1: 一致性快照构建 + `SnapshotTransfer` 流式分块传输**:
   - `DataStateMachine::get_snapshot_builder` 同步阶段立即捕获 `DataDB::owned_snapshot()` 与 `RouteSnapshot::group_slot_ranges`, 根除快照元数据与 SST 内容竞态;
   - 移除 `current_snap` 内存 `Vec<u8>` 常驻, 新增深模块 `SnapshotTransfer` 与磁盘句柄 `StagedSnapshot` (`Drop` 自动清理暂存目录), 在 `ChannelKind::Snapshot` 上以 `4 MiB` 分块 + 逐块 CRC32C 落盘传输, 同时服务 `OpenRaft` `full_snapshot` 与 `SlotMigration`;
   - `SlotMigration` 不再把 SST 二进制写入 `RaftLogDB`, 改为预推送流式文件至目标成员暂存目录, Raft 日志仅提交轻量清单元信息; 目标 Leader 在 `InstallSlotRange` 应用完成后主动触发 `raft.trigger().snapshot()` 并保留暂存文件至快照覆盖或容量/TTL 淘汰, 落后 Follower 缺失暂存文件时经补拉 RPC 获取原始文件 (或重启极端场景从目标 Leader `DataDB` 兜底重导出), 绝不依靠 `apply()` 返回 `io::Error` 触发 Fatal 停机;
   - 迁后与离组数据回收接入上游 `AiDb` `DB::delete_files_in_range_cf` (详见上游 `AiDb` `ADR-0011`), 秒级卸载完全落入区间的 `MetaCF` / `SubkeyCF` `L1+` `SSTable`.
2. **M1: `RaftLogDB` 范围裁剪, 异步有界背压, 持续 Leader 均衡与热路径收敛**:
   - `RaftLogDB::run_purge` 与 `run_truncate_after` 改用单条 `WriteBatch::delete_range_cf` (半开区间 `[start, end_exclusive)`, 其中 `purge` 上界为 `upto_idx + 1`, `u64::MAX` 边界上界采用 `(group_id, TAG_ENTRY + 1)`); `LogIoWorker` 队列改用有界异步 `tokio::sync::mpsc` 与 `SaveCommitted` 覆写槽 (严禁在 2 线程 `ConsensusRuntime` 上调用同步 `Condvar::wait`);
   - 持续周期性 Leader 均衡: 移除 `sync.rs` 一次性 `balanced` 集合, 冷启动按 `200ms` 步进快速收敛至 `max - min < 2`, 稳态维持 `10s` 巡检, `30s` 冷却期与 Leader 数差值 `>= 2` 阈值的周期自动 `transfer_leader`;
   - `ClusterBackend` 对非阻塞命令 (`!meta.is_blocking_offload()`) 在完成线性读/路由校验后改为 `WorkerRuntime` 原地同步访问 `DataDB`, 消除冗余 `StorageWorkerPool` 跨池跳转; 延后高危 `DataDB` `disable_wal = true` 直至 `lab/` 同规格实测证实 `DataDB` WAL 确为瓶颈且补齐安全 `flushed_seq` 门控.
3. **M2 (后续演进): 方案 A 动态副本调度 (`GroupRegistry` + `MembershipChange` + 单源 RPC 路由)**:
   - 引入 `GroupRegistry` 封装 `DataGroup` 动态启停与 `AppendWorkerPool` 增删, `MetaRaft` Voter 封顶 (`3`/`5`) 并让新节点以 Learner 加入, `GroupTopology` 显式隔离已生效 `members` 与变更中 `pending_change`, 并由 `RpcClientPool` 直读 `RouteStore` 对齐单源路由.

## 3. 否决的备选方案

- **备选方案 A: 依赖 `DataStateMachine::apply()` 返回 `io::Error` 触发 `OpenRaft` 快照追平**:
  - **放弃原因**: `openraft` 将 `apply()` 错误视为 `Fatal::StorageError` 直接停机该组共识循环, 必须通过主动触发快照与补拉 RPC 闭环解决.
- **备选方案 B: `LogIoWorker` 使用同步 `Condvar::wait` 实施队列背压**:
  - **放弃原因**: `ConsensusRuntime` 仅配置 `2` 条 OS 线程, 同步阻塞会卡死同运行时上全部共识组心跳与选主.
- **备选方案 C: M1 同步开启 `DataDB` `disable_wal = true`**:
  - **放弃原因**: 当前 `DataDB` 中 `RaftMetaCF` 写缓冲 (`4 MiB`) 远小于 `MetaCF`/`SubkeyCF` (`32 MiB`), 异步独立刷盘下 `last_applied` 极易领先业务数据落盘导致 `kill -9` 静默丢数.

## 4. 影响与妥协代价

- **获得收益**: M1 彻底解除 `64 MiB` 容量上限与快照竞态, 消除 `Purge` 全节点毛刺与读热路径多余线程切换, 并赋予 3 节点集群故障恢复自动均衡能力; 为后续 M2 方案 A 在线扩容铺平存储与传输底座.
- **妥协与限制**: `ADR-0002` 中关于 `AiDb` 多 CF 写组串行的过时表述须同步修正; `SnapshotTransfer` 需自行维护暂存目录超时回收与分块 CRC32C 校验测试; 单 `Slot` 极端写热点与跨 `Slot` 分布式事务仍维持 Redis 协议固有边界, 不纳入本次改造.
