# 并发锁, 工作池与执行后端规约

本规约定义 `LockManager` 两级全序无死锁写锁, 专用 OS `StorageWorkerPool` 以及单机/集群统一的 `ExecutionBackend` 契约.

## 1. 无锁读与 `SlotLock` -> 升序 `KeyLock` 写锁

```mermaid
flowchart LR
    Req["Dispatcher 请求入口"] -->|"纯只读 / EVAL_RO"| Read["零锁直读 StoreView 快照"]
    Req -->|"显式目标键写"| KeyW["去重升序 SlotLock::read -> KeyLock"]
    Req -->|"写型 Lua 脚本"| LuaW["去重升序 SlotLock::write"]
    KeyW --> Pool["StorageWorkerPool OS 线程"]
    LuaW --> Pool
    Pool --> Backend["ExecutionBackend 提交并释放锁"]
```

- **纯只读零锁**: 所有带 `CommandFlags::READONLY` 的数据命令 (`GET`, `HGET`, `ZRANGEBYSCORE`, `JSON.GET` 等) 及 `EVAL_RO`/`EVALSHA_RO` 不获取任何应用层读写锁, 直接读取 `DataDB` 一致快照.
- **两级固定锁序 (`LockManager`)**:
  - 维护 `16_384` 个 `SlotLock` (支持读共享与写独占) 与 `key_lock_buckets` 个互斥 `KeyLock` (按 FNV-1a 64-bit 哈希取模映射);
  - **显式目标键写 (`SET`, `MSET`, `DEL`, `ATOM.EXEC` 等)**: 先按去重升序 `Slot` 获取 `SlotLock::read`, 再按去重升序桶下标获取 `KeyLock`, 彻底消除 AB-BA 死锁与同桶自死锁;
  - **写型 `Lua` 脚本 (`EVAL` / `EVALSHA`)**: 按去重升序 `Slot` 获取 `SlotLock::write`, 覆盖脚本内基于 `HashTag` 前缀动态派生的全部同槽键;
  - `WriteLockGuard` 析构严格遵循先释放 `KeyLock` 再释放 `SlotLock`, 并在请求生命周期内持锁直至 `ExecutionBackend` 返回提交结果 (`ADR-0005` 零脏读线性一致).

## 2. `StorageWorkerPool` 与 `ExecutionBackend`

- **专用阻塞工作池**: `StorageWorkerPool` 启动 `ServerConfig::storage_worker_threads` 条专用 OS 线程 (`aikv-io-{idx}`), 通过并发安全任务队列调度阻塞 I/O 并异步唤醒 `tokio` 协程.
- **统一后端契约 (`ExecutionBackend`)**:
  - `check_route(slot, is_write, asking, readonly_conn)`: 校验集群路由归属与跨槽约束 (`CROSSSLOT`);
  - `prepare_read(slot, asking, readonly_conn)`: 读前校验节点路由与线性一致读状态 (透传 `asking` 标志);
  - `read_snapshot()`: 返回线程安全的 `Arc<dyn StoreView>` 只读快照;
  - `execute_and_commit(engine, route, cmd, args)`: 执行单条同步命令并原子提交产出的 `StorageBatch`;
  - `commit_batch(slot, asking, batch)`: 将脚本产出的 `StorageBatch` 原子提交至持久化后端 (透传 `asking` 标志);
  - `publish_message(channel, payload)`: 投递内存 `PubSubHub` (集群模式下扩展全节点广播).
- **`StandaloneBackend` 单跳与合批优化**: 在 `StorageWorkerPool` 同一次线程调度内完成命令执行与 `DataDB::apply_batch()`, 对无锁点查与持锁单键写跳过 `DataDB::snapshot()` 全局锁; 面向 `Standalone` 模式支持流水线连段批量调度, 同键并发写合批, 以及持 `SlotLock::write` 写型脚本在脚本工作线程原地单跳提交并跳过无竞争快照锁.

对应组件白盒测试见 [concurrency-and-backend-test.md](./concurrency-and-backend-test.md).
