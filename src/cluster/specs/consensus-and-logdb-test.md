# 共识状态机, 双库日志与安全快照白盒测试

本测试契约验证 [consensus-and-logdb.md](./consensus-and-logdb.md) 中的 `RaftLogDB` 异步刷盘, 三节点 MultiRaft 选举/复制/切主以及安全 `Snapshot` 安装.

## 运行命令

```sh
cargo test --lib cluster::
```

## 场景清单

| 场景名称 | 测试输入与前置条件 | 预期结果 |
| :--- | :--- | :--- |
| [W] `RaftLogDB` 攒批刷盘与恢复 | 并发执行 `append`, `save_vote`, `truncate_after` 与 `purge` 后关库重开 | `append` 正常触发 `IOFlushed`, 日志索引连续无空洞, 重开恢复状态完全一致 |
| [W] `RaftLogDB` SST 保留 Lz4 且关闭 Bloom | 写入日志并 `flush` 生成 SST, 以 `SSTableReader` 读取属性 | `compression_name` 为 `lz4`, `filter_policy_name` 为空且 `filter_size` 为 `0`, 重启恢复数据一致 |
| [W] `RaftLogDB` 跨组合批写与热缓存读 | 多组并发 `append` 合并写盘后分别执行热缓存读与关库冷读 | 热缓存命中数据与冷读恢复结果完全一致 |
| [W] `RaftLogDB` 合批窗口内追加一起确认 | 将 `raft_log_coalesce_ms` 设为 `80`, 追加一条日志后在 `20 ms` 时再追加下一条 | 首条在窗口结束前尚未 `IOFlushed`, 两条在窗口结束后一起可读 |
| [W] `RaftLogDB` 屏障不等待合批窗口结束 | 将 `raft_log_coalesce_ms` 设为 `80`, 追加一条后在窗口内执行 `truncate_after` | 屏障在窗口结束前完成, 且已追加的日志仍可读 |
| [W] 三节点 MultiRaft 复制, `LeaseRead` 与故障切主 | 3 节点启动并选举 `MetaRaft` 与 `DataGroup` Leader, 校验写复制, 副本拒绝线性读与停主重选 | 并发写入全节点落盘, Leader 线性读成功而 Follower 拒绝, 切主后剩余节点重选主并继续可写 |
| [W] 切主新 Leader 租约缺失自动回退 `ReadIndex` [Regression] | 主动切主后在新 Leader 尚未建立本地租约窗口时立即发起线性读 | 自动通过心跳确认并回退 `ReadIndex` 正常完成, 不返回 `not enough for a quorum` |
| [W] 安全 `Slot` 区间 SST `Snapshot` 安装 | 构造含 `String` 与 `Hash` 数据的节点快照导出并在目标节点执行在线安装 | `MetaCF`/`SubkeyCF` 完整恢复且 `DataDB` 全程保持打开, 不干扰同库其他 `DataGroup` 数据 |
| [W] `SnapshotBuilder` 并发写视图隔离 [Regression] | `get_snapshot_builder` 后立即写入新键再执行 `build_snapshot` | 导出的 `StagedSnapshot` 仅含获取构建器时刻的数据, 绝不混入后续写入 |
| [W] `SnapshotTransfer` 超 `64 MiB` 流式传输与校验 | 在 `ChannelKind::Snapshot` 传输 `80 MiB` 文件并注入分块 CRC32C 篡改 | `80 MiB` 分块校验落盘成功; 篡改分块立即拒收并在 `abort` 后回收临时目录 |
| [W] `RaftLogDB` 半开裁剪与持续 Leader 均衡 | 验证 `purge(5)`/`purge(u64::MAX)` 与邻组隔离, 2 线程运行时异步背压及 Leader 倾斜恢复 | 半开上界精确删除不越界, 异步背压不死锁, 倾斜 Leader 在冷却后自动切回均衡 |
| [W] `GroupRegistry` 动态启停与离组存储清理 | 动态 `ensure_group` 写入后执行 `remove_group` 卸载组实例 | 共识组停机并摘除 `AppendWorkerPool`, `RaftLogDB` 与 `DataDB` 对应槽位及 `RaftMetaCF` 彻底清空 |
| [W] `MetaRaft` Voter 上限与 Learner 递补 | 3 节点集群加入第 4 节点后移除 1 个 Voter | 第 4 节点以 `MetaRaft` Learner 加入; 摘除 Voter 时剩余 Learner 自动递补为 Voter |
| [W] `MembershipReconciler` 在线扩缩容 3->4->3 | 4 节点加入后触发均衡扩容, 随后排空第 4 节点并摘除 | 并发写入下 6 个 `DataGroup` 均保持 3 副本均衡分布, 排空后第 4 节点副本归零且数据零丢失 |
| [W] 合批窗口内多条独立 `Signal` 回调完整确认 | 设置 `raft_log_coalesce_us = 20_000` 后连续追加 8 条日志并等待全部独立 `Signal` 回调 | 8 条日志回调全部成功且关库重开后索引与提交位点完整恢复 |
| [W] `RaftLogDB` 微秒合批, 异步日志开关与非阻塞 `Purge` | 设置 `raft_log_coalesce_us = 3_000` 与 `raft_sync_log = false`, 并发多组 `append` 与 `save_committed`, 并穿插 `purge` 与邻组追加后重开 | 合并刷盘与非阻塞异步物理文件回收互不阻塞邻组追加, 重开后两组索引与提交位点完整恢复 |
| [W] 快照构建发布最新水位供复制使用 | 分别对 `DataStateMachine` 与 `MetaStateMachine` 连续构建两个快照并读取 `get_current_snapshot()` | 每次构建后 `get_current_snapshot()` 的 `last_log_id` 与最新构建快照一致, 不返回旧缓存 |
| [W] `DataStateMachine` 零拷贝流式应用与元信息拆键恢复 | 分别写入 `Membership` 变更与含跨组过滤键的 `DataBatch(Bytes)`, 删除后验证 `DataBatch` 不重写成员键并重开状态机 | 本组键正常落盘, 异组过期键被无锁围栏跳过, `data:{gid}:meta` 与 `data:{gid}:membership` 重开准确恢复 |
| [W] 无本地 WAL 状态机应用在持久化屏障后重开恢复 | 以 `open_with_wal_mode(..., true)` 打开 `DataDB` 并经 `DataStateMachine::open_with_barrier` 应用批次, 断言本地 WAL 字节为 `0` 后执行屏障再重开 | 普通应用不写本地 WAL; 屏障前仅内存可见, 屏障后业务数据与 `data:{gid}:meta` 位点完整恢复 |
| [W] 日志裁剪屏障先刷盘业务数据与位点 [Regression] | 在无 WAL `DataDB` 写入键并注册组应用位点后经 `RaftLogDB::open_with_barrier` 的 `GroupLogStore::purge` 执行裁剪并等待延迟回收完成 | 物理日志裁剪前先完成业务列族刷盘与位点持久化, 重开后业务键与应用位点均可见 |
| [W] 慢刷盘期间 `purge` 不阻塞 RaftCore [Regression] | 持有屏障刷盘锁模拟慢刷盘后调用 `GroupLogStore::purge` | `purge` 100ms 内返回, 日志在持久化完成后才被回收 |
| [W] 多组 purge 合批刷盘 | 在刷盘锁保护下同一窗口向两个组入队延迟裁剪请求后释放 | 后台协调器仅执行 1 个刷盘批次并完成两组持久化水位与日志回收 |
| [W] 屏障刷盘失败保留日志并可重试 [Regression] | 注入首次刷盘失败后执行 `purge`, 随后再次 `purge` | 首次失败不推进持久化位点且不删除日志; 重试成功后日志正常回收 |
| [W] 屏障拒绝位点落后于裁剪索引 | 向屏障注册较早应用位点后对更晚日志索引执行 `flush_group_until` | 屏障返回错误且不提交 `RaftMetaCF` 位点, 阻止日志提前裁剪 |
| [W] 乱序日志裁剪水位单调 | 对同一组先 `purge(10)` 再下发较小的 `purge(5)` 并读取日志状态 | 已持久化 `TAG_PURGED` 保持 `10` 不回退, `11..=20` 日志保持完整 |
| [W] 旧组句柄延迟回收跳过 | 追加组日志后执行 `purge_group_all`, 再从旧组句柄发起 `purge(5)` | 旧缓存句柄不再匹配当前组, 跳过物理回收且不重写 `TAG_PURGED` |
| [W] 集群状态机应用失效热缓存 | 启用 `hot_cache_bytes` 的 `DataDB` 经 `DataStateMachine::apply` 连续应用同键不同值批次 | 预热缓存命中后应用新批次返回新值, 缓存失效计数递增 |
