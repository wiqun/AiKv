# 容错与稳定性黑盒测试

本目录存放**需要重启进程, 故障注入或并发随机状态机模拟**的容错与稳定性黑盒测试 (第 2 级, `[RF]` + `[RS]`). 必须在[常规功能黑盒测试](../functional/README.md)通过后, 通过 `ManagedCluster` 在独占临时目录与动态空闲端口上自动隔离执行.

## 1. 前置安全与环境检查

- **二进制准备**: 需先编译 `aikv` 可执行文件 (`cargo build --release` 或通过 `BLACKBOX_BIN` 指定);
- **隔离环境确认**: 所有用例均在独立 `tempfile.TemporaryDirectory` 与动态分配端口上运行, 严禁指向生产或共享环境;
- **事后恢复**: 用例结束时 `ManagedCluster` 自动终止全部子进程, 核查节点日志无帧错误与超时并清理临时目录.

## 2. 按需执行命令

```sh
uv run --project .agents/tests pytest .agents/tests/resilience/
AIKV_ORACLE_SEED=0xA1002026 AIKV_ORACLE_OPS=200 uv run --project .agents/tests pytest .agents/tests/resilience/ -m sim
```

## 3. 容错与稳定性场景清单 (`3` `[RF]` + `1` `[RS]`)

| 场景名称 | 被测功能 | 对应应用场景 | 破坏 / 故障注入方式 | 恢复动作与预期验收结果 |
| :--- | :--- | :--- | :--- | :--- |
| `[RF]` 危险全局命令隔离验证 | `FLUSHDB`, `SAVE`, `SHUTDOWN` | 独立隔离单机实例运维指令 | 清空库, 刷盘后执行 `SHUTDOWN` 并原地重启 | 进程优雅退出, 重启后持久化键值与集合完整恢复 |
| `[RF]` 主节点 `SIGKILL` 强杀切主与追平 | MultiRaft 选主, `READONLY` 与重启恢复 | 单节点进程崩溃或宕机 | `SIGKILL` 强杀目标 `Slot` 当前 Leader | 剩余节点自动重选并继续读写, 原节点重启通过 `READONLY` 追平, 日志零帧错误与超时 |
| `[RF]` 并发写入期在线 `SlotMigration` | `CLUSTER MIGRATE` / `MIGRATION` 与 `ASK`/`MOVED` | 集群在线扩缩容与动态均衡 | 并发持续写入期跨节点迁移含大 `ChunkedString` 与集合的 `Slot` | 切主成功, 全部已确认并发写零丢失, 多类型数据完整, 邻槽隔离, 日志零帧错误 |
| `[RS]` 高并发随机状态机模拟 | 并发读写删与重启一致性 | 多线程混合负载叠加进程重启 | `4` 线程按固定种子随机混合写删后原地重启 (`GoldenOracle` 对照) | 重启前后全量 `String`/`Hash`/`ZSet` 与内存参考模型 100% 一致 |
