# cluster 组件

MultiRaft 分布式共识与节点间通信组件, 基于零 `unsafe` 同步 `Ready`-Loop 批驱动内核 (`RaftCore` + `ReadyDriver`, [ADR-0027](../../.agents/adr/0027-ready-loop-multiraft-and-shared-wal.md)) 构建全局唯一 `MetaRaft` (`group_id = 0`) 与 `N` 个 `DataGroup` (`group_id = 1..=N`), 负责节点级共享单预零 WAL (`NodeSharedWal`), 单源 `RouteSnapshot` 原子发布, 跨组单帧 `MultiRaftBatch` RPC, `Slot` 区间 SST 流式 `Snapshot` 与迁槽安装以及集群 `Pub/Sub` 广播.

## 1. 职责与边界

- **做什么**:
  - 运行固定分片 `ReadyDriver` 线程同步批驱动全部挂载组 (`RaftCore`, 支持 `PreVote`, 租约保护防扰动选主, 快速冲突回退, Leader 并行发网与落盘及 `LeaseRead`/`ReadIndex`), 零 per-group 异步任务群;
  - 打开并管理节点级共享单预零顺序 WAL (`NodeSharedWal`, 默认 `8 MiB` 活跃段 + 后台预零备文件, `META_GROUP_ID` 与投票/裁剪屏障无论 `raft_sync_log` 取值均强制 `sync_data`, 纯 `committed_index` 推进不强刷, 后台线程 `aikv-wal-purge` 异步回收闭段与长尾重写);
  - 将零拷贝 `RaftPayload::DataBatch(Bytes)` 经 `EntryNormal` 与无锁 `SlotOwnerFence` 直落 `DataDB`; 迁槽控制载荷 (`InstallSlotRange` / `PurgeMigratedSlot`) 编码为 `WalRecordKind::EntrySlotControl = 8` 经组级 `heavy_op_inflight` 异步卸载至阻塞线程池; 无本地 WAL 模式 (`disable_data_wal=true`) 通过 `DurableApplyBarrier` 保障先刷业务列族与位点再回收日志;
  - 复用 `ChannelKind::Snapshot` `4 MiB` 分块 CRC32C 协议 (`SnapshotTransfer`/`SnapshotReceiver`) 执行在线迁槽 SST 与 `ReadyFullSnapshot` 全量快照 (`Witness` 走零 SST `WitnessMeta`), 接收端先校验任期预检, 持久化 `DataDB` 并强刷 `NodeSharedWal` 成功后才向 Leader ack;
  - 无锁原子发布唯一权威 `RouteSnapshot`, 提供 `MOVED`/`ASK`/`CLUSTERDOWN` 路由判定, 在线动态 `SlotMigration` 与 `PubSubHub` 全节点广播.
- **不做什么**:
  - 不解析 `RESP2`/`RESP3` 客户端协议 (`protocol`/`server`), 不执行 Redis 数据命令 (`engine`/`script`), 不管理客户端连接或 `SlotLock`/`KeyLock` (`server`).

## 2. 依赖关系

- **下游依赖**: `common`, `codec`, `storage`, `pubsub`, 以及外部依赖 `arc-swap`, `crc32c`, `postcard`, `futures-util`, `tokio`.

## 3. 核心对外抽象

- 集群节点与标识: `ClusterNode`, `NodeId`, `GroupId`, `NodeEndpoint`, `GroupRole`, `META_GROUP_ID`, `data_group_id`, `ClusterInfoSummary`, `RaftLogMetrics`
- 路由与迁移: `RouteSnapshot`, `RouteStore`, `SlotEntry`, `SlotState`, `GroupTopology`, `MetaCommand`, `MigrationSummary`, `MigrationStatus`
- 动态扩缩容与连接池: `GroupRegistry`, `MembershipChange`, `MembershipReconciler`, 单源 `RpcClientPool`
- 共识与日志: `RaftCore`, `ReadyDriver`, `NodeSharedWal`, `ReadyNetDispatcher`, `DurableApplyBarrier`

## 4. 关联决策与详细契约导航

- 关联决策: [ADR-0002](../../.agents/adr/0002-dual-db-and-three-cf-storage-layout.md), [ADR-0004](../../.agents/adr/0004-multiraft-pipeline-and-lightweight-rpc.md), [ADR-0010](../../.agents/adr/0010-streaming-snapshot-and-dynamic-multiraft.md), [ADR-0019](../../.agents/adr/0019-cluster-wal-free-apply-with-flush-barrier.md), [ADR-0025](../../.agents/adr/0025-lua-cluster-key-contract-and-script-coalescing.md), [ADR-0026](../../.agents/adr/0026-memory-quorum-multiraft-fast-log-and-witness.md), [ADR-0027 (Accepted)](../../.agents/adr/0027-ready-loop-multiraft-and-shared-wal.md).
- 共识状态机, 共享 WAL 与安全快照规约: [specs/consensus-and-logdb.md](./specs/consensus-and-logdb.md) | 对应组件白盒: [specs/consensus-and-logdb-test.md](./specs/consensus-and-logdb-test.md)
- 轻量 RPC, 跨组单帧合批与单源路由规约: [specs/rpc-and-routing.md](./specs/rpc-and-routing.md) | 对应组件白盒: [specs/rpc-and-routing-test.md](./specs/rpc-and-routing-test.md)
- 在线 `SlotMigration` 规约: [specs/slot-migration.md](./specs/slot-migration.md) | 对应组件白盒: [specs/slot-migration-test.md](./specs/slot-migration-test.md)
