# 共识状态机, 节点级共享 WAL 与安全快照规约

本规约定义 `AiKv` 唯一共识内核: 同步 `Ready`-Loop 批驱动 MultiRaft (`RaftCore` + `ReadyDriver`), 节点级共享单预零 WAL (`NodeSharedWal`), 原子状态机应用与在线安全 `Slot` 区间流式快照管线 (`ADR-0027`).

## 1. 同步 `Ready`-Loop 与节点级共享单 WAL (`NodeSharedWal`)

```mermaid
flowchart LR
    Req["propose / read / inbound"] --> Drv["ReadyDriver 分片 OS 线程"]
    Drv -->|"Step 1: 并行发网 (Raft §10.2.1)"| Net["ReadyNetDispatcher (MultiRaftBatch)"]
    Drv -->|"Step 2: 单次 write + 至多 1 次 fdatasync"| Wal["NodeSharedWal (8 MiB 预零段)"]
    Drv -->|"Step 3: 零拷贝应用 + 位点"| DataDB["DataDB (MetaCF/SubkeyCF/RaftMetaCF)"]
    Drv -->|"Step 4: 重操作异步卸载"| Pool["spawn_blocking (迁槽 SST / 快照)"]
    Read["线性读校验"] -->|"Lease 失效或切主"| ReadIdx["自动回退 ReadIndex"]
```

- **同步批驱动 `ReadyDriver` 与零 per-group 异步任务群**: 按 `(group_id % shard_count)` (`2..=4` 条固定 OS 线程) 同步批量驱动全部挂载的 `MetaRaft` (`group_id = 0`) 与 `DataGroup` (`group_id = 1..=N`). 纯同步 `RaftCore` 零 `unsafe` 零外部共识依赖, 支持 `PreVote`, 租约保护防扰动选主, 快速冲突回退 (`conflict_index`/`conflict_term`), `StateProbe` 防抖, `emitted_index` 去重防单轮 `O(N^2)` 重复应用, 以及重启清零 `current_leader` 与 `seed_applied_state` 恢复已应用位点避免 `MetaRaft` 重复重放. `DriverQueue` 保留 `128` 次纯自旋与 `500us` 有界短自旋覆盖低并发 RTT, 每 `4096` 次 `spin_loop` 主动 `yield` 给同节点 `2C` 的 Raft/Worker 线程并每 `1024` 次低频采样时钟.
- **节点级共享单预零顺序 WAL (`NodeSharedWal`)**: 全节点全部组共享单条顺序段文件 (默认 `8 MiB` 活跃段 + 后台预零备文件 `rename` 接管, 备文件未就绪时 `ftruncate` 快速开段绝不在热路径锁内清零; 闭段上限 `DEFAULT_MAX_SEALED_SEGMENTS = 2`, 经单后台线程 `aikv-wal-purge` 批量回收与长尾组重写防止旧段泄漏). 单轮 `Ready` 合并多组日志与状态为 1 次顺序写 + 至多 1 次 `sync_data`; 凡含 `META_GROUP_ID (0)`, `HardState` (`vote`/`term`) 或 `TruncateAfter`/`Purge`/`PurgeGroupAll`, 无论 `raft_sync_log` 取值如何均强制 `sync_data`. 当 `raft_sync_log = false` 且 `raft_log_async_sync_interval_ms > 0` 时, 后台定时线程周期 `sync_data()` 并在停机时强刷.
- **分级 RPO 与同名空盘恢复**: 默认 `raft_sync_log = true` 全场景 `RPO = 0`; opt-in `raft_sync_log = false` 下进程 `kill -9`, 单节点整机断电, 单节点毁盘与切主均 `RPO = 0`. 当同名节点清盘重启回报 `conflict_index = 0` 时, Leader 安全将其匹配进度重置为 `0` 并重新复制日志或下发全量快照; 对新加入 `Learner` (`join=true`), `sync_progress_peers` 直接从 `purged_index + 1` 起始复制, 避免首包鸡生蛋地址死锁.

## 2. 状态机应用, 异步重操作隔离与线性读

- **热路径零拷贝与控制面隔离**: `RaftPayload::DataBatch(Bytes)` 零拷贝直写 `WalRecordKind::EntryNormal`, 经无锁 `SlotOwnerFence` (`should_apply_slot`) 过滤过期槽写后写入 `DataDB` (`ReadyDataMeta` 与业务写同批原子提交, `HotKeyCache` 失效受 `hot_cache_enabled()` 守卫). `InstallSlotRange` / `PurgeMigratedSlot` 编码为 `WalRecordKind::EntrySlotControl = 8`, 通过组级 `heavy_op_inflight` + `pending_apply_queue` + `DriverCmd::HeavyApplyDone` 异步卸载至阻塞线程池, 不阻塞同分片 `MetaRaft` 与其余 `DataGroup`.
- **`MetaRaft` (`group_id = 0`)**: 权威 `RouteSnapshot` 与 `(last_applied_index, last_applied_term, voters, learners)` 持久化于 `RaftMetaCF` (`ready:meta:0:state`), 每次提交原子发布 `RouteStore` 并同步 `SlotOwnerFence`.
- **`LeaseRead` 优先与 `ReadIndex` 回退**: 写路径与读路径统一走 `GroupHandle`; `LeaseRead` 租约失效或切主瞬间自动发起心跳回退 `ReadIndex`, 切主/降级时立即唤醒退回全部未提交的读写等待者.

## 3. 在线安全 `Slot` 区间流式快照 (`ReadyFullSnapshot`)

- **发送端**: `ReadyDriver` 消费 `need_send_snapshot_to`, `TriggerSnapshot` 与 `snapshot_logs_threshold` 自动触发 (保留 `64` 条尾日志). `MetaRaft` 编码 `RouteSnapshot`; `DataGroup` 按角色分流 (`Witness` 发送零 SST `WitnessMeta`, `DataReplica` 同步捕获 `db.owned_snapshot()` 后异步调用 `export_slot_ranges_staged`). 100% 复用 `ChannelKind::Snapshot` `4 MiB` 分块与逐块 CRC32C 传输协议, 结束后回投 `DriverCmd::SnapshotSent` 清理 `snapshot_inflight` 并推进水位.
- **接收端崩溃安全原子顺序**: `GroupRegistry::install_ready_snapshot` 先执行 `snapshot_precheck(gid, leader_term)` 防止过期快照污染 `DataDB`; 随后调用 `persist_ready_snapshot_to_db` 完成 SST 安装 / `ReadyMetaState` 持久化与无 WAL 屏障刷盘; 最后投递 `DriverCmd::InstallCommittedSnapshot` 同步强刷 `NodeSharedWal` (`Purge + SaveHardState(force_sync=true)`), **全部持久化成功后才推进 `RaftCore` 并向 Leader 返回 `Ok(())`**.
- **`Log-Only Witness` 轻仲裁副本**: `witness_replicas > 0` (`RF >= 3` 且至少保留 `2` 个完整数据副本) 时, `Witness` 参与投票与日志确认但跳过 `MetaCF`/`SubkeyCF` 写入与业务 SST 安装; 拒绝 `READONLY` 读与客户端流量, 若意外当选 Leader 则由后台同步循环禅让给存活数据副本.

## 4. 动态组生命周期与无本地 WAL 屏障

- **`GroupRegistry`**: 按需挂载 (`ensure_group`) 与卸载 (`remove_group`): 摘除 `ReadyDriver` 组 -> 无 WAL 屏障刷盘 -> `WalWriteOp::PurgeGroupAll` -> 删除 `ready:data:{gid}:meta` 与对应槽位区间并卸载 SST.
- **`DurableApplyBarrier` 与指标兼容**: `disable_data_wal = true` 时集群以 `DataDB::open_with_wal_mode(..., true)` 运行, 普通批次仅写内存表; `GroupRegistry::fill_ready_raft_log_metrics` 将 `NodeSharedWal` 与 `DurableApplyBarrier` 指标填充至 `RaftLogMetrics` (`INFO aidb` 与 `/metrics` 保持 `raft_log_wal_written_bytes`, `raft_log_meta_forced_syncs`, `raft_log_unsynced_append_batches`, `raft_log_async_sync_*`, `raft_durable_*` 字段兼容).
- **`MembershipReconciler` 与 `MetaRaft` Voter 上限**: 受 `meta_voter_cap` (默认 `3`) 约束, 扩容节点先以 `Learner` 加入; 周期对比 `RouteSnapshot` 以三阶段 (`AddingLearner -> PromotingVoter -> RemovingOld -> CommitMembershipChange`) 安全推进副本均衡与节点排空.

对应组件白盒测试见 [consensus-and-logdb-test.md](./consensus-and-logdb-test.md).
