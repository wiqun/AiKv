# 共识状态机, 节点级共享 WAL 与安全快照白盒测试

本测试契约验证 [consensus-and-logdb.md](./consensus-and-logdb.md) 中的同步 `Ready`-Loop (`RaftCore` + `ReadyDriver`), 节点级共享单预零 WAL (`NodeSharedWal`), `DurableApplyBarrier`, `Witness` 与安全 `Snapshot` 流式安装.

## 运行命令

```sh
cargo test --lib cluster::
```

## 场景清单

| 场景名称 | 测试输入与前置条件 | 预期结果 |
| :--- | :--- | :--- |
| [W] `NodeSharedWal` 16 组单文件合批, 强刷隔离与异步刷盘 | 16 组单批写入, 写入 `META_GROUP_ID`, 等待定时 `async_sync` | 16 组共享 1 段文件; `META_GROUP_ID` 强刷 (`meta_forced_syncs >= 1`) 与定时 `async_sync` 计数递增 |
| [W] `NodeSharedWal` CRC 撕裂尾恢复与跨段截断 | 注入坏 CRC 尾与跨段 `TruncateAfter` 后关库重开 | 撕裂尾精确截断恢复, 有效前缀日志索引连续无空洞 |
| [W] `NodeSharedWal` 长尾重写防旧段无限膨胀 | 低频组钉住旧段并持续向高频组追加触发段轮转与压实 | 旧段活跃条目重写至新段后安全卸载旧段, 重开数据完整 |
| [W] `DurableApplyBarrier` 延迟裁剪与无 WAL 重开恢复 | 在 `disable_data_wal=true` 下写入业务数据并经屏障执行延迟裁剪后重开 | 物理日志裁剪前先完成业务列族刷盘与 `RaftMetaCF` 位点持久化, 重开数据与位点均可见 |
| [W] 慢刷盘与乱序裁剪水位保护 [Regression] | 模拟慢刷盘, 刷盘失败重试, 乱序 `purge(10)`/`purge(5)` 与旧组句柄裁剪 | `purge` 不阻塞共识线程, 失败保留日志可重试, 裁剪水位单调不回退 |
| [W] `GroupRegistry` 动态启停与离组存储清理 | 动态 `ensure_group` 写入后执行 `remove_group` 卸载组实例 | 共识组摘除 `ReadyDriver`, 清理 `NodeSharedWal` 与 `DataDB` 对应槽位及 `RaftMetaCF` 元数据 |
| [W] `MetaRaft` Voter 上限与 Learner 递补 | 3 节点集群加入第 4 节点后移除 1 个 Voter | 第 4 节点以 `MetaRaft` Learner 加入; 摘除 Voter 时剩余 Learner 自动递补为 Voter |
| [W] `MembershipReconciler` 在线扩缩容 3->4->3 | 4 节点加入后触发均衡扩容, 随后排空第 4 节点并摘除 | 并发写入下 6 个 `DataGroup` 均保持 3 副本均衡分布, 排空后第 4 节点副本归零且数据零丢失 |
| [W] `MembershipReconciler` `Witness` 排空, 均衡与 `DataReplica >= 2` 护栏 | 分别排空 `Witness`/数据副本, 构造过复制组并从承载 `Witness` 节点均衡迁移 | 排空与均衡保留 `ReplicaRole::Witness`, 过复制缩容优先摘除 `Witness` 且始终保持 `data_replica_count >= 2` |
| [W] 三节点 `Memory-Quorum` 切主与 `2 DataReplica + 1 Witness` 容错 | 3 节点 `raft_sync_log=false` 下分别测试 Leader 停机切主与 `2 DataReplica + 1 Witness` 停掉 1 个数据副本后继续写入 | 切主后全部历史键零丢失且 `meta_forced_syncs >= 1`; `Witness` 业务 `MetaCF` 严格为空, 单数据副本停机期间写入不断流且存活副本 30 键完整 |
| [W] 同名空盘节点重启后 `MetaRaft` 自动收敛 [Regression] | 4 节点 (`meta_voter_cap=3`) 分别将 Voter 与 Learner 停机清盘后以原 `node_id` 重启 | 零 panic/断言失败, 重启节点自动追平并收敛 `route_version >= 1` 且 Leader 稳定可见 |
| [W] `ReadyLoop` 3 节点读写, `LeaseRead`, `Witness` 切主与 `T25` 恢复 | 3 节点执行 30 写, 线性读, `Witness` 业务零写入校验, 停主重选主 (优先存活 `DataReplica`) 及同名清盘重入 | 切主后 30 键零丢失, `Witness` `MetaCF` 严格为空, `MultiRaftBatch` `msgs >= frames`, 清盘节点自动恢复 `route_version >= 1` |
| [W] `LeaseRead` 延迟 `AppendResp` 防过期读与静默心跳续租 [Regression] (`T35`) | 构造延迟返回 `AppendResp` 与静默空心跳两种场景, 随后触发 stepdown | 延迟响应不按收到时刻顺延租约 (`send_ms` 锚定 `t0`); 静默心跳正常续租, 降级瞬间清空租约 |
| [W] `ReadyLoop` 在线迁槽, `Witness` 保护与缺 SST 自动补拉 (`T31`) | 3 节点 2 组 (`witness_replicas=1`) 向 `slot 0` 写入后执行 `migrate_slots`; 另测 Follower 缺失暂存 SST 自动补拉与同分片不阻塞 | `slot 0` 归属切换且全部键在目标数据副本完整可读, `Witness` `MetaCF` 为空; 缺 SST 自动补拉成功且不阻塞同分片其余组 |
| [W] `ReadyLoop` 流式快照追平与过期快照拒绝 (`T32`) | 3 节点停掉 1 个 `DataReplica` 后写入 100 键并 `trigger_snapshot` 裁剪日志, 空盘重启该节点; 另单测 `leader_term < term` 快照提交 | 空盘节点经 `ChannelKind::Snapshot` 流式接收 SST 并恢复全部 100 键, `Witness` `MetaCF` 为空; 过期 `leader_term` 快照被拒且不推进 `committed_index` |
| [W] 安全 `Slot` 区间 SST `Snapshot` 安装与 `SnapshotTransfer` 校验 | 在线导出/安装含 `String`/`Hash` 的 SST 快照; 传输 `80 MiB` 分块文件并注入 CRC32C 篡改 | `DataDB` 全程保持打开不干扰他组; `80 MiB` 分块校验落盘成功, 篡改分块立即拒收并在 `abort` 后回收临时目录 |
| [W] 集群状态机应用失效热缓存 | 启用 `hot_cache_bytes` 的 `DataDB` 经集群应用路径连续应用同键不同值批次 | 预热缓存命中后应用新批次返回新值, 缓存失效计数递增 |
