# 黑盒验收与基准术语

本文件定义 `AiKv` 外部黑盒测试与性能基准套件专属术语, 仅作仓根 [GLOSSARY.md](../../GLOSSARY.md) 的单向增量补充, 严禁重定义或覆盖仓根已有术语.

## 核心概念

| 术语 / 代码标识 | 中文名称 | 严格定义与边界约束 | 禁用同义词 |
| :--- | :--- | :--- | :--- |
| `TargetContext` | 黑盒目标上下文 | 封装外部被测服务端连接, 集群路由客户端, 隔离前缀与前置健康检查的黑盒会话句柄 | `ServerHandle`, `DbCtx` |
| `CaseNamespace` | 用例键命名空间 | 绑定单条用例唯一后缀与同 `Slot` `HashTag` 的逻辑键生成器, 确保并行/重复执行零串键 | `KeyPrefix`, `CaseScope` |
| `ManagedCluster` | 独占受管集群 | 仅通过外部二进制, `TOML` 配置, 临时目录与网络端口拉起并回收单机或 3 节点集群的黑盒进程编排器 | `TestServer`, `InProcNode` |
| `IsolationPrefix` | 隔离键前缀 | 由 `BLACKBOX_PREFIX` 与运行时间戳随机串组成的 `{prefix:run_id:idx}` 前缀, 用于替代全库清空 | `TestTag`, `CleanTag` |
| `ClusterFailoverProbe` | 故障切主探针 | 通过 `SIGKILL` 强杀目标 `Slot` 主节点并校验切主写入, `READONLY` 追赶与日志零帧错误的外部验证流程 | `KillProbe`, `HaCheck` |
| `BenchProfile` | 基准压测档位 | 控制并发度, 采样轮次与数据规模的分级运行档位 (`quick`, `dev`, `full`), 报告统一披露双端落盘口径差异 | `LoadLevel`, `TestTier` |
