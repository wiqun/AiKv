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

- **物理资源隔离与 WAL 预零**: `RaftLogDB::open` 独立分配小配额 `BlockCache` (`ClusterConfig::raft_block_cache_bytes`) 与 `WriteBufferManager` (`ClusterConfig::raft_write_buffer_bytes`), 仅按需共享 `DataDB` 的 `TableCache`, 彻底防止业务 `WriteStall` 传导至共识日志刷盘; `ClusterConfig::raft_wal_preallocate_bytes` 默认 `32 MiB` (`0` 禁用), 非 0 时以 `DbOptions::wal_preallocate_size` 预分配并零填充活跃 WAL (使 ext4 块已写而非稀疏洞), 同时作为 `max_wal_size`, 并由 `WALManager` 后台构造下一预零文件, 轮转时原子 `rename` 接管, 避免写入路径同步预分配停顿.
- **单默认列族与键值布局**: 采用 `[group_id: 8B BE][tag: 1B][opt index: 8B BE]` 逻辑前缀区分投票状态 (`0x01`), 裁剪位点 (`0x02`), 提交位点 (`0x03`) 与日志条目 (`0x10`).
- **日志 SST 关闭 Bloom 保留 Lz4**: `RaftLogDB` 默认列族显式设置 `compression=Lz4` 与 `bloom_false_positive_rate=0.0`, 避免顺序追加且短生命周期的共识日志在刷盘时构建无收益的 Bloom Filter; 保留 Lz4 是因为 116 实测关闭压缩会使 RaftLog SST 字节约扩大 `3.8x-6.2x` 且未带来稳定写吞吐收益. 旧 Lz4/Bloom SST 仍按块 Trailer 与属性兼容读取, WAL 强刷, 预零预分配与持久化屏障语义不变.
- **异步有界队列与组隔离缓存**: `RaftLogDB` 为每个 `DataGroup` 持有独立隔离的热尾缓存句柄避免跨组锁竞争 (单组上限 `256` 条与 `8MiB` 数据载荷预算, 超限仅淘汰已落盘最旧条目), 并由专用 OS 线程 (`aikv-raft-log`) 通过有界 `tokio::sync::mpsc` 队列与按脏标记合并的 `SaveCommitted` 覆写槽接收请求 (严禁在 `ConsensusRuntime` 上同步阻塞). 收到首条追加后, 在 `effective_raft_log_coalesce()` (`raft_log_coalesce_us` 优先于 `raft_log_coalesce_ms`, 默认 `0` 时跳过唤醒锁直接排空) 内继续收集已排队的跨组 `append` 与 `save_committed` (零轮询休眠), 凑满 `256` 条或遇到 `save_vote` / `truncate_after` / `purge` 屏障时提前结束, 然后合并为预分配容量的单次 `WriteBatch` 并按 `WriteOptions { sync: has_append && raft_sync_log }` 落盘; 队列未满时发送路径走 `try_send` 快路径, 热尾缓存连续序号追加跳过冲突尾部拆分与建表, 同一合批写中每组 `Notify` 回调共享完成水位 watch 仅回调最新一条, `Signal` 回调逐条完成 (不丢弃独立 oneshot), 随后推进热尾缓存持久化水位. 屏障本身按 FIFO 强制 `sync = true` 执行 (并在 `save_vote` 时顺带冲洗脏提交位点); 其中 `truncate_after` 与 `purge` 采用半开区间 `delete_range_cf`, 并在 `purge` / `purge_group_all` 后通过专用 `aikv-raft-gc` 后台线程异步调用 `delete_files_in_range_cf` 释放 `L1+` 日志文件而不阻塞其余组.
- **持续自动均衡**: 通过 `ClusterConfig` 配置 `snapshot_logs_threshold` (默认 `10_000`) 与 `auto_balance_leaders`, 开启时冷启动按 `200ms` 步进快速均摊各组 Leader 直至 `max - min < 2`, 稳态切回 `10s` 巡检与 `30s` 冷却期持续自动将过载节点的 Leader 迁移至已追平的最小负载成员.
- **连续性不变量**: `save_vote`, `truncate_after` (逆序删尾部) 与 `purge` (先落盘 `last_purged_log_id` 再删旧区间) 均保证日志严禁出现空洞.

## 2. `MetaRaft` 与 `DataGroup` 状态机

- **`ClusterTypeConfig`**: 关闭 `openraft` `runtime-stats` 与 `clap` feature, 仅保留 `tokio-rt` + `serde`; `RaftPayload` 承载 `Meta(MetaCommand)` 与零拷贝共享编码切片 `DataBatch(bytes::Bytes)`.
- **`MetaStateMachine` (`group_id = 0`)**: 将权威 `RouteSnapshot` 持久化至 `DataDB` `RaftMetaCF` (`b"meta:0:state"`), 每批提交同步更新 `RouteStore`.
- **`DataStateMachine` (`group_id = 1..=N`)**: 流式消费 `apply()` 全部在途条目, 通过 `StorageBatch::visit_encoded_bytes` 直接以零拷贝切片装填底层 `WriteBatch`, 经无锁槽位归属围栏 (`should_apply_slot`) 过滤过期槽写; `last_applied` 与 `last_membership` 分别持久化至 `data:{gid}:meta` 与 `data:{gid}:membership` (仅成员变更或快照安装时写入 `membership` 键; 位点值以栈上小缓冲直接编码写入 `WriteBatch`), 普通批次使用小容量 `WriteBatch` 原地提交 `DataDB` (迁移安装或范围卸载走阻塞线程池), 随后唤醒全部 `EntryResponder`.
- **并发与线性读**: 直接利用 `OpenRaft` 原生批处理与流式消费 (零 `in-flight = 1` 瓶颈); 启用 `enable_local_lease_read = Some(true)`, 通过 `get_local_read_linearizer` 配置 `LeaseRead` 优先并在租约缺失或过期时自动广播心跳回退 `ReadIndex` (`LinearizerOption::new(None, true)`).

## 3. 在线安全 `Slot` 区间 `Snapshot`

- **导出**: `DataStateMachine::get_snapshot_builder` 在同步阶段立即捕获 `DataDB::owned_snapshot()` 与当前 `RouteSnapshot::group_slot_ranges(group_id)`, 随后在阻塞池调用 `storage::export_slot_ranges_staged` 直出暂存目录 `StagedSnapshot` 并计算 CRC32C.
- **流式传输与安装**: `SnapshotTransfer` 在隔离 `ChannelKind::Snapshot` 通道上以 `4 MiB` 分块与逐块 CRC32C 流式推送至对端 `SnapshotReceiver`, 接收端校验完整后直接在 `install_snapshot` 内调用 `storage::install_slot_range_from_ssts`, 全程保持 `DataDB` 打开与 `MetaFilter`/`SubkeyFilter` 挂载, 绝不误删其他 `DataGroup` 的槽位数据.

## 4. 动态共识组, `MetaRaft` Voter 上限与安全换副本
- **`GroupRegistry` 动态生命周期**: 按需挂载本地所属 `DataGroup` (`ensure_group`); 离组清理 (`remove_group`) 严格遵循 `Raft::shutdown` -> 摘除 `AppendWorkerPool` -> `RaftLogDB::purge_group_all` -> 清理 `DataDB` 对应槽位区间与 `RaftMetaCF` 位点键并触发 `delete_files_in_range`.
- **`MetaRaft` Voter 上限**: 受 `ClusterConfig::meta_voter_cap` (默认 `3`) 约束, 额外扩容节点先以 Learner 加入 `MetaRaft`; 摘除 Voter 时若存在存活 Learner 则自动递补为 Voter, 避免 `MetaRaft` 多数派膨胀.
- **`MembershipReconciler` 三阶段安全换副本**: 周期对比 `RouteSnapshot` 自动挂载/卸载本地 `DataGroup`, 并以固定 `replication_factor` (默认 `3`) 驱动 `MembershipChange` 按 `AddingLearner -> PromotingVoter -> RemovingOld -> CommitMembershipChange` 三阶段安全推进副本均衡与节点排空, 与 `SlotMigration` 严格互斥.

## 5. 集群无本地 WAL 应用与 `DurableApplyBarrier`

- **配置与打开模式**: `ClusterConfig::disable_data_wal` 二进制默认 `false`, 内部集群模板 (`cluster-6`/`cluster-3`) 默认显式开启; 开启时集群服务以 `DataDB::open_with_wal_mode(..., true)` 打开状态机存储 (`use_wal = false`), 普通 `DataBatch` 应用只写内存表并依赖多数派 `RaftLogDB` 持久性; 单机模式保持本地 WAL 不变.
- **后台持久化协调与延迟日志回收**: 关闭本地 WAL 时普通 `DataStateMachine::apply` 不每批写入 `RaftMetaCF` 应用位点与成员键, 而是向节点级 `DurableApplyBarrier` 后台协调线程登记内存最新已应用位点与成员配置. `GroupLogStore::purge` 只异步入队 `purge` 请求并立即返回 `RaftCore`, 不等待刷盘或同步日志持久化; 后台线程以短暂合批窗口合并多个组请求, 统一执行 `DataDB::flush_data_cfs`, 批量写入各覆盖组 `data:{gid}:meta` 与 `data:{gid}:membership` 并调用 `flush_raft_meta_cf`, 成功后才回调触发 `LogIoWorker` 物理裁剪日志. 失败时不推进水位/不删除日志并记录失败计数; `purge` 入队失败或控制面路径保留同步 `flush_group_until`/`flush_group_latest` 回退.
- **持久化边界接入**:
  - `GroupLogStore::purge` 在无 WAL 模式登记 `upto_index` 并立即返回; 后台协调器确认持久化后异步执行物理日志裁剪; `META_GROUP_ID` 走 `MetaPurge` 刷 `RaftMetaCF` 后裁剪; `RaftLogDB::purge_group_all` 仍同步 `flush_group_latest` 后清理组, 旧组缓存句柄对应的延迟回收在 `LogIoWorker` 校验当前组缓存指纹不一致时跳过以避免复活墓碑;
  - `DataStateMachine::apply` 中 `InstallSlotRange` 等 `need_sync` 批次在回调 `EntryResponder` 前同步 `flush_group_latest`; `install_snapshot` 在返回成功前完成持久化屏障并更新屏障内存状态;
  - `MetaStateMachine::persist_state` 在无本地 WAL 模式下每次持久化状态后显式刷盘 `RaftMetaCF`; 离组清理 `cleanup_group_data` 在无 WAL 模式下刷盘全部列族后再卸载文件; 日志裁剪写入 `TAG_PURGED` 保持单调不回退, 乱序回收不会覆盖更高已裁剪位点.
- **可观测性与告警**: `# AiDb` `INFO` 与 `/metrics` 暴露 `raft_durable_flush_batches`, `raft_durable_flush_failures`, `raft_durable_pending_purges`, `raft_durable_applied_lag_max` 及对应 `aidb_raft_durable_*` 指标. 告警参考: `raft_durable_flush_failures` 增量 `> 0` 立即告警 (水位不推进且日志保留); `raft_durable_pending_purges` 持续 `> 0` 超过 `30s` 或超过 `data_group_count` 告警; `raft_durable_applied_lag_max` 持续大于 `snapshot_logs_threshold + max_in_snapshot_log_to_keep(64) + 128` 或长时间不下降告警; 同步关注 `raft_log_wal_bytes`/`raft_log_wal_files` 与 `raft_log_sst_bytes` 增长上界.
- **快照发布与重启恢复**: `DataStateMachine`/`MetaStateMachine` 的 `get_snapshot_builder().build_snapshot()` 必须把最新构建的快照同步发布到共享 `current_snap`, 保证落后 follower 补快照时 `get_current_snapshot()` 返回最新水位而非启动时旧缓存; `DataStateMachine::open` 从 `data:{gid}:meta` 读取已持久化应用位点与成员配置并注回屏障; `DataDB` 以 `use_wal = false` 启动跳过本地 WAL 重放, 由 `openraft` 从 `RaftLogDB` 重放位点之后的已提交日志; 延迟回收前崩溃时 `TAG_PURGED` 保留旧值且日志仍在, 重启重放安全; `DataDB::flush_data_cfs`/`flush_raft_meta_cf` 对应 AiDb 多列族刷盘屏障与 `flushed_sequence_cf` 持久化水位.

对应组件白盒测试见 [consensus-and-logdb-test.md](./consensus-and-logdb-test.md).
