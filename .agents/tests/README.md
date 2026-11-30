# 外部黑盒测试总览

本目录存放与 `AiKv` 内部源码彻底解耦的外部协议黑盒测试套件, 仅通过公开的 `RESP2` / `RESP3` 网络协议 (含 `JSON.*`, `ATOM.EXEC`, `Lua`, `Streams`, `Pub/Sub` 与 `Cluster`) 对系统进行验收. 当项目从零重构时, 本目录保持不变作为判定产品等价性的标尺.

- **黑盒扩展**: 可选黑盒专属术语维护于同级 `GLOSSARY.md` (仅单向增量补充仓根术语, 严禁重定义冲突); 纯黑盒测试决策维护于同级 `adr/` 目录并遵循统一 ADR 模板.

## 1. 层级递进与按需执行路由

测试严格遵循 `doc-as-code` **三层从快到慢递进**与**按变更范围靶向触发**原则:

```mermaid
flowchart LR
    F["1. functional/<br>常规功能黑盒 (core + business)"] --> R["2. resilience/<br>容错稳定性黑盒 (独占隔离)"]
    R --> B["3. benchmark/<br>性能基准测试 (独占低噪)"]
```

| 递进层级 | 测试分类 | 所在目录 | 适用场景与触发时机 | 执行命令 |
| :--- | :--- | :--- | :--- | :--- |
| **第 1 级** | 常规功能黑盒 | [functional/](./functional/README.md) | 在线安全执行; 涵盖基础用户契约 (`core/`, 待建设) 与高保真业务剧本 (`business/`, `37` 条) | `uv run --project .agents/tests pytest .agents/tests/functional/` |
| **第 2 级** | 容错稳定性黑盒 | [resilience/](./resilience/README.md) | 故障注入与并发随机模拟; 须在独占隔离环境执行 (待建设) | `uv run --project .agents/tests pytest .agents/tests/resilience/` |
| **第 3 级** | 性能基准测试 | [benchmark/](./benchmark/README.md) | 吞吐量, 尾延迟与资源开销对比; 仅在性能优化或重构总验收时触发 (待建设) | `uv run --project .agents/tests python .agents/tests/benchmark/run.py` |

## 2. 环境变量配置

| 变量名 | 默认值 | 说明 |
| :--- | :--- | :--- |
| `BLACKBOX_HOST` | `127.0.0.1` | 目标服务 IP 或主机名 |
| `BLACKBOX_PORT` | `6379` | 目标服务端口 (单机或集群入口端口) |
| `BLACKBOX_PASSWORD` | 空 | 可选鉴权密码 |
| `BLACKBOX_USERNAME` | 空 | 可选 ACL 用户名 |
| `BLACKBOX_DB` | `0` | 逻辑 DB 编号 (集群模式自动忽略) |
| `BLACKBOX_BITFIELD_MODE` | `msb` | `BITFIELD` 位序模式 (`msb` 默认或过渡期编译兼容 `lsb`) |
| `BLACKBOX_PREFIX` | `bb` | 隔离键前缀标识 |
| `BLACKBOX_CLEANUP` | `1` | 设为 `0` 或 `false` 时保留本轮测试键以便排错 |

## 3. 前置环境检查与隔离总则

1. **前置健康检查**: 会话启动时自动探测 Single / Cluster 模式, 执行 `PING`, `CLUSTER INFO` 校验以及探针键读写删自检, 异常立即退出.
2. **数据预热与隔离**: 每轮生成唯一 `{bb:<run_id>:<slot>}` Hash Tag, 确保多 Key Lua 与 `ATOM.EXEC` 同槽路由; 结束后通过 `SCAN` 精确清理本轮前缀, **严禁执行 `FLUSHALL` / `FLUSHDB`**.
3. **回归归属**: 严禁新建 `regression/` 目录, 历史缺陷回归用例就地并入对应模块并标注 `[Regression]`.
