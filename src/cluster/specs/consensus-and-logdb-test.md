# 共识状态机, 双库日志与安全快照白盒测试

本测试契约验证 [consensus-and-logdb.md](./consensus-and-logdb.md) 中的 `RaftLogDB` 异步刷盘, 三节点 MultiRaft 选举/复制/切主以及安全 `Snapshot` 安装.

## 运行命令

```sh
cargo test --lib cluster::
```

## 场景清单

| 用例编号 | 覆盖目标 | 核心断言 |
| :--- | :--- | :--- |
| `CLU-LOG-01` | `RaftLogDB` 攒批刷盘与恢复 | 并发 `append` 正常触发 `IOFlushed`, `save_vote`/`truncate_after`/`purge` 无空洞, 关库重开状态一致 |
| `CLU-LOG-02` | `RaftLogDB` 跨组合批写与热缓存读 | 多组并发 `append` 合并写盘后热缓存命中一致, 关库重开冷读恢复完整 |
| `CLU-RAFT-01` | 三节点 MultiRaft 复制, `LeaseRead` 与故障切主 | 3 节点成功选举 `MetaRaft` 与 `DataGroup` Leader, 并发写入全节点落盘, Leader `LeaseRead` 成功且 Follower 拒绝, 停掉 Leader 后剩余节点重选主并继续写入 |
| `CLU-SNAP-01` | 安全 `Slot` 区间 SST `Snapshot` | 多类型数据 (`String` + `Hash`) 快照导出并在目标节点安装, `MetaCF`/`SubkeyCF` 完整恢复且 `DataDB` 未关闭, 不干扰同库其他 `DataGroup` 数据 |
