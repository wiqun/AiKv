# 常规功能黑盒测试

本目录存放**不中断服务, 不破坏运行环境, 可在线安全重复执行**的 `AiKv` 常规功能黑盒测试 (第 1 级), 按职责划分为两大子目录:

- [core/](./core/README.md): 面向 `AiKv` 基础产品契约 (`RESP2` / `RESP3` 线格式, 全类型二进制安全, 错误语义与集群拓扑) 的核心契约 (`[FC]`, `4` 条).
- [business/](./business/README.md): 从 32 个生产仓库提炼的高保真业务剧本 (`[FB]`, `8` 模块共 `37` 条用例).

## 1. 前置环境检查与数据预热

- **环境检查**: 通过 `BLACKBOX_HOST` / `BLACKBOX_PORT` 连接就绪实例, 启动时自动执行 `PING`, Single / Cluster 拓扑探测与探针读写删检查.
- **数据预热与隔离**: 所有用例使用唯一 `IsolationPrefix` 并在结束时通过 `SCAN` + `DEL` 清理, **严禁使用 `FLUSHALL` / `FLUSHDB`**.

## 2. 按模块靶向执行命令

```sh
uv run --project .agents/tests pytest .agents/tests/functional/           # 运行全部 41 条常规功能黑盒
uv run --project .agents/tests pytest .agents/tests/functional/core/      # 仅运行核心协议契约
uv run --project .agents/tests pytest .agents/tests/functional/business/  # 仅运行 37 条业务剧本
```

## 3. 测试套件与场景清单

| 场景分类 | 子目录 | 当前规模与状态 | 覆盖契约范围 |
| :--- | :--- | :--- | :--- |
| `[FC]` 核心功能契约 | [core/](./core/README.md) | 已完成 (`4` 条) | 基础数据类型, `RESP2` / `RESP3` 线格式, 二进制安全, 错误语义与集群拓扑 |
| `[FB]` 业务组合剧本 | [business/](./business/README.md) | 已完成 (`37` 条) | 文档事务, 时序分段, 位图分片, 多 Key Lua, 游标计数, 离线队列, 集群大集合与扩展能力 |
