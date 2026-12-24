# 容错与稳定性黑盒测试

本目录存放**需要重启进程, 故障注入或并发随机状态机模拟**的容错与稳定性黑盒测试 (第 2 级, `[RF]` + `[RS]`). 必须在[常规功能黑盒测试](../functional/README.md)通过后, 通过 `ManagedCluster` 在独占临时目录与动态空闲端口上自动隔离执行.

## 1. 前置安全与环境检查

- **二进制准备**: 需先编译 `aikv` 可执行文件 (`cargo build --release` 或通过 `BLACKBOX_BIN` 指定);
- **隔离环境确认**: 所有用例均在独立 `tempfile.TemporaryDirectory` 与动态分配端口上运行, 严禁指向生产或共享环境;
- **事后恢复**: 用例结束时 `ManagedCluster` 自动终止全部子进程, 基于纯外部进程状态与 `PING` 校验健康并清理临时目录 (节点日志仅在失败时输出用于诊断).

## 2. 按需执行命令

```sh
uv run --project .agents/tests pytest .agents/tests/resilience/
AIKV_ORACLE_SEED=0xA1002026 AIKV_ORACLE_OPS=200 uv run --project .agents/tests pytest .agents/tests/resilience/ -m sim
```

## 3. 容错与稳定性场景清单 (`7` `[RF]` + `2` `[RS]`)

| 场景名称 | 被测功能 | 对应应用场景 | 破坏 / 故障注入方式 | 恢复动作与预期验收结果 |
| :--- | :--- | :--- | :--- | :--- |
| `[RF] 危险全局命令隔离验证` | `FLUSHDB`, `SAVE`, `SHUTDOWN` | 独立隔离单机实例运维指令 | 清空库, 刷盘后执行 `SHUTDOWN` 并原地重启 | 进程优雅退出 (`exit code == 0`), 重启后持久化键值与集合完整恢复 |
| `[RF] 主节点 SIGKILL 强杀切主与追平` | MultiRaft 选主, `READONLY` 与重启恢复 | 单节点进程崩溃或宕机 | `SIGKILL` 强杀目标 `Slot` 当前 Leader | 剩余节点存活并自动重选主继续读写, 原节点重启通过 `READONLY` 追平增量 |
| `[RF] 并发写入期在线 SlotMigration` | `CLUSTER MIGRATE` / `MIGRATION` 与 `ASK`/`MOVED` | 集群在线扩缩容与动态均衡 | 并发持续写入期迁移含 `64 KiB` / `1.5 MiB` `ChunkedString` 与集合的 `Slot` | 切主成功, 全部已确认并发写零丢失, 大分块局部读写与邻槽隔离完整 |
| `[RF] 并发写入期在线扩缩容 3->4->3` | `--join`, `CLUSTER ADDNODE`/`REBALANCE [DRAIN]`/`DELNODE` | 集群在线扩容与节点下线缩容 | 并发持续写入期扩容第 4 节点并均衡副本, 随后排空并摘除第 4 节点 | 扩容后 4 节点均衡维持 `RF=3`, 排空并摘除后恢复 3 节点且全量与并发写入零丢失 |
| `[RF] 无本地 WAL 强杀与 follower 快照安装矩阵` | 无本地 `DataDB` WAL, `disable_data_wal=true` 与小 `snapshot_logs_threshold` | 强杀已确认写入后的 Leader, follower 停机期间继续写同槽触发快照/purge, 双节点 SIGKILL 与优雅重启 | WAL 指标保持 `0 B`, follower 重新安装最新快照并追平, 全部已确认键与集合格零丢失, `flush_failures=0` 且 `pending_purges=0` |
| `[RF] 无本地 WAL 全节点优雅 SHUTDOWN 重启` | 无本地 `DataDB` WAL, 小快照阈值, 全节点 `SHUTDOWN` | 全部节点顺序优雅退出 (`exit code == 0`) 后原地重启 | 全量已确认数据与多类型恢复一致, 持久化屏障指标有界且 Raft 日志目录占用受控 |
| `[RF] 无本地 WAL 迁槽中途强杀` | 无本地 `DataDB` WAL, 在线 `CLUSTER MIGRATE` 大载荷 | 迁移执行中断开目标节点, 重启后必要时重试迁移 | 迁移恢复/重试完成后全量数据一致, 集群槽位 `cluster_state:ok`, 节点健康 |
| `[RS] 单机共享热键竞争与 SIGKILL 模拟` | `KeyLock`/`SlotLock` 与 `sync_wal` 崩溃恢复 | 多线程热键争抢叠加进程强杀 | `4` 线程共享热键原子写 + 分区 `GoldenOracle` 后 `SIGKILL` 重启 | 热键累计总和与全量状态 `100%` 一致, 节点健康恢复 |
| `[RS] 集群共享热键竞争与节点重启模拟` | MultiRaft 并发写与副本节点重启恢复 | 集群高并发同槽竞争与单节点滚动重启 | `4` 线程同槽共享热键 + 分区 `GoldenOracle` 后重启节点 | 热键累计总和与全量状态 `100%` 一致, 全集群节点健康 |
