# cluster 组件

MultiRaft 分布式共识与节点间通信组件, 基于 `openraft v0.10.2` 构建全局唯一 `MetaRaft` (`group_id = 0`) 与 `N` 个 `DataGroup` (`group_id = 1..=N`), 负责节点级独立 `RaftLogDB` 异步攒批刷盘, 单源 `RouteSnapshot` 原子发布, 多路复用二进制 `RpcTransport`, `AppendBatcher` 心跳合批, `Slot` 区间 SST `Snapshot` 安全安装以及集群 `Pub/Sub` 广播.

## 1. 职责与边界

- **做什么**:
  - 打开并管理节点级物理隔离 `RaftLogDB` (独占 `BlockCache` 与 `WriteBufferManager`, 仅共享 `DataDB` 的 `TableCache`), 每组独立热尾缓存隔离跨组竞争, 通过专用异步刷盘线程与可配置 `raft_log_coalesce_us` / `raft_sync_log` 合批刷盘后回调 `IOFlushed`, 并把 `Purge` 物理文件回收卸载至异步清理线程;
  - 维护 `MetaRaft` + `DataGroup` 状态机 (`GroupStateMachine`), 将零拷贝 `RaftPayload::DataBatch(Bytes)` 经无锁归属围栏直落 `DataDB`, 并在集群无本地 WAL 模式 (`disable_data_wal=true`, 内部集群模板默认开启) 下通过 `DurableApplyBarrier` 后台协调线程异步完成业务列族刷盘与 `RaftMetaCF` 水位持久化后再延迟回收日志, 通过 `storage::export_slot_ranges_staged` / `install_slot_range_from_ssts` 实现在线零关库 `Snapshot` 安装;
  - 无锁原子发布唯一权威 `RouteSnapshot`, 提供 `MOVED`/`ASK`/`CLUSTERDOWN` 路由判定, 在线动态 `SlotMigration`, 线性一致 `LeaseRead` 校验与 `PubSubHub` 全节点广播;
  - 提供通道隔离的轻量二进制 TCP `RpcTransport` 与 `AppendBatcher` 批量心跳聚合.
- **不做什么**:
  - 不解析 `RESP2`/`RESP3` 客户端协议 (`protocol`/`server`), 不执行 Redis 数据命令 (`engine`/`script`), 不管理客户端连接或 `SlotLock`/`KeyLock` (`server`).

## 2. 依赖关系

- **下游依赖**: `common`, `codec`, `storage`, `pubsub`, 以及外部依赖 `openraft`, `arc-swap`, `postcard`, `futures-util`, `tokio`.

## 3. 核心对外抽象

- 集群节点与标识: `ClusterNode`, `NodeId`, `GroupId`, `NodeEndpoint`, `GroupRole`, `META_GROUP_ID`, `data_group_id`
- 路由与迁移: `RouteSnapshot`, `RouteStore`, `SlotEntry`, `SlotState`, `GroupTopology`, `MetaCommand`, `MigrationSummary`, `MigrationStatus`
- 动态扩缩容与连接池: `GroupRegistry`, `MembershipChange`, `MembershipReconciler`, 单源 `RpcClientPool`
- 日志与传输: `RaftLogDB`, `AppendBatcher`

## 4. 关联决策与详细契约导航

- 关联决策: [ADR-0002](../../.agents/adr/0002-dual-db-and-three-cf-storage-layout.md), [ADR-0004](../../.agents/adr/0004-multiraft-pipeline-and-lightweight-rpc.md), [ADR-0010](../../.agents/adr/0010-streaming-snapshot-and-dynamic-multiraft.md), [ADR-0017](../../.agents/adr/0017-cluster-hotpath-buffered-rpc-and-group-coalescing.md).
- 共识状态机, 双库日志与安全快照规约: [specs/consensus-and-logdb.md](./specs/consensus-and-logdb.md) | 对应组件白盒: [specs/consensus-and-logdb-test.md](./specs/consensus-and-logdb-test.md)
- 轻量 RPC, 心跳合批与单源路由规约: [specs/rpc-and-routing.md](./specs/rpc-and-routing.md) | 对应组件白盒: [specs/rpc-and-routing-test.md](./specs/rpc-and-routing-test.md)
- 在线 `SlotMigration` 规约: [specs/slot-migration.md](./specs/slot-migration.md) | 对应组件白盒: [specs/slot-migration-test.md](./specs/slot-migration-test.md)
