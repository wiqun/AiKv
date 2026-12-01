# 共识状态机, 双库日志与安全快照规约

本规约定义 `openraft v0.10.2` MultiRaft 装配, 节点级物理隔离 `RaftLogDB` 与异步刷盘, 跨 CF 原子 `apply()` 以及在线安全 `Slot` 区间 SST `Snapshot` 管线.

## 1. 节点级物理隔离 `RaftLogDB`

```mermaid
flowchart LR
    LogReq["append / save_committed / vote"] --> Writer["专用 OS 合批刷盘线程"]
    Writer -->|"WriteOptions sync"| LogDB["RaftLogDB (独立资源池)"]
    LogDB -->|"IOFlushed"| Raft["OpenRaft 共识推进"]
    Raft -->|"apply()"| SM["DataStateMachine 跨 CF 原子提交"]
    SM -->|"WriteBatch + 位点"| DataDB["DataDB (MetaCF/SubkeyCF/RaftMetaCF)"]
    Read["线性读校验"] -->|"Lease 失效或切主"| ReadIdx["自动回退 ReadIndex"]
```

- **物理资源隔离**: `RaftLogDB::open` 独立分配小配额 `BlockCache` (`ClusterConfig::raft_block_cache_bytes`) 与 `WriteBufferManager` (`ClusterConfig::raft_write_buffer_bytes`), 仅按需共享 `DataDB` 的 `TableCache`, 彻底防止业务 `WriteStall` 传导至共识日志刷盘.
- **单默认列族与键值布局**: 采用 `[group_id: 8B BE][tag: 1B][opt index: 8B BE]` 逻辑前缀区分投票状态 (`0x01`), 裁剪位点 (`0x02`), 提交位点 (`0x03`) 与日志条目 (`0x10`).
- **单线程合批落盘与热尾缓存**: `RaftLogDB` 为每个 `DataGroup` 维护有界内存热尾缓存, 并由专用 OS 线程顺序消费写队列, 将并发跨组 `append` 与 `save_committed` 合并为单次 `WriteBatch` 并按 `WriteOptions { sync: has_append }` 同步刷盘后再统一触发 `IOFlushed` 回调; `save_vote`, `truncate_after` 与 `purge` 作为严格 FIFO 屏障执行.
- **快照阈值与初始均衡**: 通过 `ClusterConfig` 配置 `snapshot_logs_threshold` (默认 `10_000`) 与 `auto_balance_leaders`, 支持按节点均匀迁移初始 `DataGroup` Leader.
- **连续性不变量**: `save_vote`, `truncate_after` (逆序删尾部) 与 `purge` (先落盘 `last_purged_log_id` 再删旧区间) 均保证日志严禁出现空洞.

## 2. `MetaRaft` 与 `DataGroup` 状态机

- **`ClusterTypeConfig`**: 关闭 `openraft` `runtime-stats` 与 `clap` feature, 仅保留 `tokio-rt` + `serde`; `RaftPayload` 承载 `Meta(MetaCommand)` 与单次编码 `DataBatch(Vec<u8>)`.
- **`MetaStateMachine` (`group_id = 0`)**: 将权威 `RouteSnapshot` 持久化至 `DataDB` `RaftMetaCF` (`b"meta:0:state"`), 每批提交同步更新 `RouteStore`.
- **`DataStateMachine` (`group_id = 1..=N`)**: 流式消费 `apply()` 全部在途条目, 合并全部 `StorageBatch` 并附加 `RaftMetaCF` 位点键后执行单次跨 CF `DataDB::apply_batch`, 随后唤醒全部 `EntryResponder`.
- **并发与线性读**: 直接利用 `OpenRaft` 原生批处理与流式消费 (零 `in-flight = 1` 瓶颈); 启用 `enable_local_lease_read = Some(true)`, 通过 `get_local_read_linearizer` 配置 `LeaseRead` 优先并在租约缺失或过期时自动广播心跳回退 `ReadIndex` (`LinearizerOption::new(None, true)`).

## 3. 在线安全 `Slot` 区间 `Snapshot`

- **导出**: 依据当前 `RouteSnapshot::group_slot_ranges(group_id)` 调用 `storage::export_slot_range_to_ssts` 打包每段 `MetaCF` / `SubkeyCF` 外部 SST 字节 (`RaftSnapshotPayload::DataSst`).
- **安装**: 在 `install_snapshot` 内将 SST 写入临时目录后调用 `storage::install_slot_range_from_ssts`, 全程保持 `DataDB` 打开与 `MetaFilter`/`SubkeyFilter` 挂载, 绝不误删其他 `DataGroup` 的槽位数据.

对应组件白盒测试见 [consensus-and-logdb-test.md](./consensus-and-logdb-test.md).
