# 外部黑盒测试总览

本目录存放与 `AiKv` 内部源码彻底解耦的外部协议黑盒测试套件, 仅通过公开的 `RESP2` / `RESP3` 网络协议 (`JSON.*`, `ATOM.EXEC`, `Lua`, `Streams`, `Pub/Sub` 与 `Cluster`), `TOML` 配置与外部可执行文件对系统进行验收.

- **黑盒扩展**: 黑盒专属术语维护于 [GLOSSARY.md](./GLOSSARY.md) (仅单向增量补充仓根 [GLOSSARY.md](../../GLOSSARY.md)); 隔离分层决策沉淀于 `adr/`.

## 1. 层级递进与按需执行路由

测试严格遵循 `doc-as-code` **三层从快到慢递进**与**按变更范围靶向触发**原则:

```mermaid
flowchart LR
    F["1. functional/<br>常规功能黑盒 (core + business)"] --> R["2. resilience/<br>容错稳定性黑盒 (ManagedCluster)"]
    R --> B["3. benchmark/<br>性能基准测试 (独占低噪)"]
```

| 递进层级 | 测试分类 | 所在目录 | 适用场景与触发时机 | 执行命令 |
| :--- | :--- | :--- | :--- | :--- |
| **第 1 级** | 常规功能黑盒 | [functional/](./functional/README.md) | 在线安全执行; 涵盖基础契约 (`core/`, `4` 条) 与业务剧本 (`business/`, `37` 条) | `uv run --project .agents/tests pytest .agents/tests/functional/` |
| **第 2 级** | 容错稳定性黑盒 | [resilience/](./resilience/README.md) | 危险运维, `SIGKILL` 切主, 并发迁槽与随机状态机 (`4` 条, 独占隔离) | `uv run --project .agents/tests pytest .agents/tests/resilience/` |
| **第 3 级** | 性能基准测试 | [benchmark/](./benchmark/README.md) | 单机 vs 集群 `[PG]`/`[PB]` 吞吐与尾延迟对比 (独占低噪按需触发) | `uv run --project .agents/tests python .agents/tests/benchmark/run.py --profile quick` |

## 2. 环境变量配置

| 变量名 | 默认值 | 说明 |
| :--- | :--- | :--- |
| `BLACKBOX_HOST` / `BLACKBOX_PORT` | `127.0.0.1` / `6379` | 第 1 级在线黑盒目标服务端地址 |
| `BLACKBOX_BIN` | 自动探测 `target/release/aikv` | 第 2/3 级 `ManagedCluster` 使用的可执行文件路径 |
| `BLACKBOX_BITFIELD_MODE` | `msb` | `BITFIELD` 位序模式 (`msb` 或编译期 `lsb`) |
| `BLACKBOX_PREFIX` / `BLACKBOX_CLEANUP` | `bb` / `1` | `IsolationPrefix` 标识与结束 `SCAN` 清理开关 |

## 3. 前置环境检查与隔离总则

1. **前置健康检查**: 第 1 级启动时自动探测 Single / Cluster 模式并执行 `PING`, `CLUSTER INFO` 与探针读写删自检; 结束时按 `IsolationPrefix` 清理, **严禁执行 `FLUSHALL` / `FLUSHDB`**.
2. **独占进程隔离**: 第 2/3 级通过 `ManagedCluster` 在独立临时目录与动态端口拉起被测进程, 结束后自动停止, 核查日志并清理目录.
3. **回归归属**: 严禁新建 `regression/` 目录, 历史缺陷回归用例就地并入对应盒子并标注 `[Regression]`.
