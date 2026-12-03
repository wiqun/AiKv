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
| [W] `RaftLogDB` 跨组合批写与热缓存读 | 多组并发 `append` 合并写盘后分别执行热缓存读与关库冷读 | 热缓存命中数据与冷读恢复结果完全一致 |
| [W] 三节点 MultiRaft 复制, `LeaseRead` 与故障切主 | 3 节点启动并选举 `MetaRaft` 与 `DataGroup` Leader, 校验写复制, 副本拒绝线性读与停主重选 | 并发写入全节点落盘, Leader 线性读成功而 Follower 拒绝, 切主后剩余节点重选主并继续可写 |
| [W] 切主新 Leader 租约缺失自动回退 `ReadIndex` [Regression] | 主动切主后在新 Leader 尚未建立本地租约窗口时立即发起线性读 | 自动通过心跳确认并回退 `ReadIndex` 正常完成, 不返回 `not enough for a quorum` |
| [W] 安全 `Slot` 区间 SST `Snapshot` 安装 | 构造含 `String` 与 `Hash` 数据的节点快照导出并在目标节点执行在线安装 | `MetaCF`/`SubkeyCF` 完整恢复且 `DataDB` 全程保持打开, 不干扰同库其他 `DataGroup` 数据 |
| [W] `SnapshotBuilder` 并发写视图隔离 [Regression] | `get_snapshot_builder` 后立即写入新键再执行 `build_snapshot` | 导出的 `StagedSnapshot` 仅含获取构建器时刻的数据, 绝不混入后续写入 |
| [W] `SnapshotTransfer` 超 `64 MiB` 流式传输与校验 | 在 `ChannelKind::Snapshot` 传输 `80 MiB` 文件并注入分块 CRC32C 篡改 | `80 MiB` 分块校验落盘成功; 篡改分块立即拒收并在 `abort` 后回收临时目录 |
| [W] `RaftLogDB` 半开裁剪与持续 Leader 均衡 | 验证 `purge(5)`/`purge(u64::MAX)` 与邻组隔离, 2 线程运行时异步背压及 Leader 倾斜恢复 | 半开上界精确删除不越界, 异步背压不死锁, 倾斜 Leader 在冷却后自动切回均衡 |
