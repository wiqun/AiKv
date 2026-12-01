# 并发锁, 工作池与执行后端白盒测试

本测试契约验证 [concurrency-and-backend.md](./concurrency-and-backend.md) 中的 `LockManager` 全序加锁无死锁, 写型脚本同槽互斥以及 `StandaloneBackend` 单跳持久化提交.

## 运行命令

```sh
cargo test --lib server::
```

## 场景清单

| 场景名称 | 测试输入与前置条件 | 预期结果 |
| :--- | :--- | :--- |
| [W] 并发多键写与 AB-BA 零死锁 | `8` 并发任务高频 `INCR`/`HINCRBY`, 反向键序 `MSET`/`ATOM.EXEC`, 并发写型 `Lua` 与 `EVAL_RO` | 计数值零丢失, 反向多键无死锁, 写型 `Lua` 与同槽写严格串行且不阻塞只读 `EVAL_RO` |
| [W] `StorageWorkerPool` 任务调度与优雅退出 | 多任务并发派发至工作池后触发 `Drop` | 全部任务准确返回结果, `Drop` 时优雅排空待办任务并 `join` 全工作线程 |
