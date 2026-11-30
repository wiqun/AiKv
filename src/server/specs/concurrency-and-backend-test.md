# 并发锁, 工作池与执行后端白盒测试

本测试契约验证 [concurrency-and-backend.md](./concurrency-and-backend.md) 中的 `LockManager` 全序加锁无死锁, 写型脚本同槽互斥以及 `StandaloneBackend` 单跳持久化提交.

## 运行命令

```sh
cargo test --lib server::
```

## 场景清单

| 用例编号 | 覆盖目标 | 核心断言 |
| :--- | :--- | :--- |
| `SRV-LOCK-01` | 并发多键写与 AB-BA 零死锁 | 8 并发任务高频 `INCR`/`HINCRBY` 零丢失, 反向多键 `MSET`/`ATOM.EXEC` 无死锁, 写型 `Lua` 与同槽写严格串行且不阻塞只读 `EVAL_RO` |
| `SRV-WORK-01` | `StorageWorkerPool` 任务调度与退出 | 多任务并发派发正常返回结果, `Drop` 时优雅排空并 `join` 全工作线程 |
