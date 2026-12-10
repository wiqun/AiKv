# 外部黑盒测试总览

本目录存放与 `AiKv` 内部源码彻底解耦的外部协议黑盒测试套件, 仅通过公开的 `RESP2` / `RESP3` 网络协议 (`JSON.*`, `ATOM.EXEC`, `Lua`, `Streams`, `Pub/Sub` 与 `Cluster`), `TOML` 配置与外部可执行文件对系统进行验收.

- **领域术语与决策**: 统一维护于仓根 [GLOSSARY.md](../../GLOSSARY.md) 与 `.agents/adr/`.

## 1. 层级递进与按需执行路由

测试严格遵循 `doc-as-code` **三层从快到慢递进**与**按变更范围靶向触发**原则:

| 递进层级 | 测试分类 | 所在目录 | 适用场景与触发时机 | 执行命令 |
| :--- | :--- | :--- | :--- | :--- |
| **第 1 级** | 常规功能黑盒 | [functional/](./functional/README.md) | 在线安全执行; 涵盖核心契约 (`6` 条 `[FC]`) 与业务剧本 (`37` 条 `[FB]`) | `uv run --project .agents/tests pytest .agents/tests/functional/` |
| **第 2 级** | 容错稳定性黑盒 | [resilience/](./resilience/README.md) | 危险运维, `SIGKILL` 切主, 并发迁槽, 在线扩缩容与热键/随机状态机 (`4` `[RF]` + `2` `[RS]`) | `uv run --project .agents/tests pytest .agents/tests/resilience/` |
| **第 3 级** | 性能基准 | [benchmark/](./benchmark/README.md) | 纯协议自研 Python 六阶段性能压测, 支持单机/集群与 Grafana 联动 | `uv run --project .agents/tests python .agents/tests/benchmark/cli.py run --profile smoke` |

## 2. 环境变量配置

| 变量名 | 默认值 | 说明 |
| :--- | :--- | :--- |
| `BLACKBOX_HOST` / `BLACKBOX_PORT` | `127.0.0.1` / `6379` | 第 1 级 `ExternalEndpoint` 在线目标地址 |
| `BLACKBOX_MANAGED` | 未设置 | 设为 `standalone` 或 `cluster` 时由 `ManagedCluster` 自动拉起独占实例跑第 1 级 |
| `BLACKBOX_BIN` | 自动探测 `target/release/aikv` | `ManagedCluster` 使用的外部可执行文件路径 |
| `BLACKBOX_BITFIELD_MODE` | `msb` | `BITFIELD` 位序模式 (`msb` 或编译期 `lsb`) |
| `BLACKBOX_PREFIX` / `BLACKBOX_CLEANUP` | `bb` / `1` | `IsolationPrefix` 标识与结束全节点 `SCAN` + `DEL` 清理开关 |

## 3. 前置环境检查与隔离总则

1. **统一目标接缝**: `TargetContext` 统一挂接 `ExternalEndpoint` 与 `ManagedCluster` 两个适配器; 第 1 级启动时自动完成 `PING`, 拓扑探测与探针读写删自检, 结束时遍历全部主节点按 `IsolationPrefix` 清理, **严禁执行 `FLUSHALL` / `FLUSHDB`**.
2. **纯外部可观测容错**: 第 2/3 级通过 `ManagedCluster` 在独占临时目录与动态端口拉起被测进程, 基于进程存活, 退出码与协议读写一致性校验健康 (节点日志仅在失败时输出诊断), 结束后自动回收清理目录.
3. **回归归属**: 严禁新建 `regression/` 目录, 历史缺陷回归用例就地并入对应盒子并标注 `[Regression]`.
