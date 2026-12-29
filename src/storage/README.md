# storage 组件

业务存储底座组件, 负责 `DataDB` 三列族 (`MetaCF`, `SubkeyCF`, `RaftMetaCF`) 装配与显式缓存注入, 统一同步读写视图 `StoreView`, 内存事务覆盖层 `TxOverlay`, 稀疏脏段缓存 `SegmentCache`, `CompactionFilter` 异步 GC 以及 `Slot` 区间 SST 快照导入导出.

## 1. 职责与边界

- **做什么**:
  - 装配节点级 `DataDB` 实例, 显式注入 `BlockCache`, `TableCache` 与 `WriteBufferManager`, 绑定 `MetaFilter` 与 `SubkeyFilter`, 支持可选有界语义热键缓存 `HotKeyCache` (二次命中准入/频率淘汰/原子代际失效);
  - 定义 `CfKind`, `StorageOp` 与可序列化的 `StorageBatch`, 将逻辑批量操作原子提交至 `DataDB`;
  - 定义极简同步读契约 `StoreView`, 正反向归并写缓冲 `TxOverlay` 与 `4 KiB` 稀疏脏段 `SegmentCache`;
  - 提供无本地 WAL 打开模式, 多列族数据/元数据刷盘方法与显式持久化序列号查询, 供集群持久化应用边界使用; 热缓存键共享 `Bytes` 存储并按分片分散统计与代际控制;
  - 提供按 `Slot` 区间导出外部 SST, `install_slot_range_from_ssts` 零重写安全安装与 `delete_files_in_range` 整文件卸载能力;
  - 按 `StorageConfig::io_backend` 装配 `PosixFs`/`DirectIoFs`/`IoUringFs`, 注入 `DataDB` 并通过 `IoRuntime` 暴露后端, 批量读, 回退与读放大统计.
- **不做什么**:
  - 不实现 Redis 命令解析与参数校验, 不管理 `NodeSharedWal` 或 MultiRaft 节点生命周期, 不执行网络 RPC 或并发锁.

## 2. 依赖关系

- **下游依赖**: `common`, `codec`, 以及上游存储引擎 `aidb`.

## 3. 核心对外抽象

- 存储实例与快照: `DataDB`, `DataSnapshot`, `OwnedDataSnapshot`, `StagedSlotRangeFiles`, `export_slot_ranges_staged`, `install_slot_range_from_ssts`, `append_slot_range_deletes`, `unload_slot_ranges_ssts`
- 读写视图与批量: `CfKind`, `StorageOp`, `StorageBatch`, `StoreView`, `TxOverlay`, `SegmentCache`
- 热键缓存与 WAL 模式: `HotKeyCache`, `HotCacheStats`, `CacheInvalidation`, `DataDB::open_with_wal_mode`, `DataDB::flush_data_cfs`, `DataDB::flush_raft_meta_cf`
- I/O 适配观测: `IoRuntime`, `IoBackend`, `DataDB::io_runtime`, `DataDB::file_system`
- 压实过滤器: `MetaFilter`, `SubkeyFilter`

## 4. 关联决策与详细契约导航

- 关联决策: [ADR-0001](../../.agents/adr/0001-layered-dag-and-sync-command-engine.md), [ADR-0002](../../.agents/adr/0002-dual-db-and-three-cf-storage-layout.md), [ADR-0003](../../.agents/adr/0003-slot-prefixed-encoding-and-adaptive-string.md), [ADR-0004](../../.agents/adr/0004-multiraft-pipeline-and-lightweight-rpc.md), [ADR-0007](../../.agents/adr/0007-standalone-hotpath-and-2c-memory-governance.md), [ADR-0019](../../.agents/adr/0019-cluster-wal-free-apply-with-flush-barrier.md), [ADR-0020](../../.agents/adr/0020-sharded-hot-key-cache-with-commit-invalidation.md), [ADR-0021](../../.agents/adr/0021-cluster-strong-consistency-write-path-optimization.md), [ADR-0023](../../.agents/adr/0023-data-db-layered-bottommost-compression.md), [ADR-0024](../../.agents/adr/0024-raft-logdb-bloom-off-keep-lz4.md), [ADR-0026](../../.agents/adr/0026-memory-quorum-multiraft-fast-log-and-witness.md).
- 实例装配, 过滤器与槽快照规约: [specs/data-db-and-filters.md](./specs/data-db-and-filters.md) | 对应组件白盒: [specs/data-db-and-filters-test.md](./specs/data-db-and-filters-test.md)
- 读写视图, 覆盖层与脏段缓存规约: [specs/view-overlay-and-segments.md](./specs/view-overlay-and-segments.md) | 对应组件白盒: [specs/view-overlay-and-segments-test.md](./specs/view-overlay-and-segments-test.md)
- 语义层有界热键缓存规约: [specs/hot-cache.md](./specs/hot-cache.md) | 对应组件白盒: [specs/hot-cache-test.md](./specs/hot-cache-test.md)
