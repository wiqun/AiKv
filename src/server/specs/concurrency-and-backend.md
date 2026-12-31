# 并发锁, 工作池与执行后端规约

本规约定义 `LockManager` 两级全序无死锁写锁, 专用 OS `StorageWorkerPool` 以及单机/集群统一的 `ExecutionBackend` 契约.

## 1. 无锁读与 `SlotLock` -> 升序 `KeyLock` 写锁

```mermaid
flowchart LR
    Req["Dispatcher 请求入口"] -->|"纯只读 / EVAL_RO"| Read["零锁直读 StoreView 快照"]
    Req -->|"显式目标键写"| KeyW["去重升序 SlotLock::read -> KeyLock"]
    Req -->|"写型 Lua 脚本"| LuaW["兼容模式 SlotLock::write / Reject 声明 key 锁"]
    KeyW --> Pool["StorageWorkerPool OS 线程"]
    LuaW --> Pool
    Pool --> Backend["ExecutionBackend 提交并释放锁"]
```

- **纯只读零锁**: 所有带 `CommandFlags::READONLY` 的数据命令 (`GET`, `HGET`, `ZRANGEBYSCORE`, `JSON.GET` 等) 及 `EVAL_RO`/`EVALSHA_RO` 不获取任何应用层读写锁, 直接读取 `DataDB` 一致快照.
- **按模式隔离的无死锁写锁 (`LockManager`)**:
  - **单机模式**: 维护 `16_384` 个 `SlotLock` 与统一 `key_lock_buckets` 个异步 `KeyLock`; 显式目标键写优先 `try_lock_*` 零等待快路径获取 `SlotLock::read -> 去重升序 KeyLock` (`with_keys_write_sync` 内部封装快路径与异步回退); 写型 `Lua` 在 `key_validation != reject` 时获取 `SlotLock::write` 覆盖派生键, 在 `reject` 严格声明模式下改为 `SlotLock::read + 去重升序 KeyLock`, 与普通写共享同一锁域;
  - **集群模式**: 遵循 Redis Cluster 显式 `KEYS[]` 规范仅分配异步 `KeyLock` (`new_cluster`), 零 `SlotLock` 分配与持有; 写型 `Lua` 按声明 `KEYS` 获取 `KeyLock` 并由 `ClusterScriptCoalescer` 跨连接合批;
  - **锁条带序**: 所有多 key 路径按 hash 条带下标升序去重加锁, 禁止按 key 字节序乱序锁条带; 写型 `Lua` 与普通写共享同一 `KeyLock` 互斥域;
  - `WriteLockGuard` 析构严格遵循先释放 `KeyLock` 再释放 `SlotLock`, 并在请求生命周期内持锁直至 `ExecutionBackend` 返回提交结果 (`ADR-0005` 零脏读线性一致).

## 2. `StorageWorkerPool` 与 `ExecutionBackend`

- **专用阻塞工作池**: `StorageWorkerPool` 启动 `ServerConfig::storage_worker_threads` 条专用 OS 线程 (`aikv-io-{idx}`), 通过并发安全任务队列调度阻塞 I/O 并异步唤醒 `tokio` 协程, 同时提供 `spawn` 后台异步无等待派发供 `DBSIZE` Stale-While-Revalidate + Singleflight 刷新 (`dbsize_cache_ttl_ms > 0` 时冷却期内 `O(1)` 返回快照, 过期后仅单飞后台刷新并立即返回旧快照/估算值, `DBSIZE SCAN` 强制后台刷新并返回 `OK`).
- **统一后端契约 (`ExecutionBackend`)**: 收敛为闭合 2 变体枚举 (`Standalone` / `Cluster`), 将路由, 锁策略, 合批与提交收口至模式后端内部:
  - `StandaloneBackend`: 内部持有 `LockManager`, `StandaloneCoalescer`, `StandaloneScriptCoalescer` 与 `DataDB`, 承接单键同步直通, 热点键合批, 流水线连段批执行及写型 `Lua` 脚本在脚本工作线程原地经 `apply_batch_owned` 零拷贝提交; 兼容模式单槽写型 `Lua` 跨连接按槽队列聚合 (`StandaloneScriptCoalescer` 保持 `SlotLock::write` 串行边界, 空闲首请求零等待执行, 在途期间聚合下一批, 批内单次工作线程 `submit_eval_batch` 与单次 `apply_batch_owned`), `reject` 严格模式继续走声明 key 级 `KeyLock` 并发路径; 连续 `EVAL*` 流水线在兼容模式聚合同槽 `SlotLock::write`, 在 `reject` 严格模式聚合声明 key 的 `KeyLock`, 单次工作线程批执行 (支持单条保存点报错隔离) 与单次批量提交;
  - `ClusterBackend`: 内部持有 `ClusterNode`, `LockManager`, `StorageWorkerPool` 与 `ClusterScriptCoalescer`, 承接 `RouteSnapshot` / `CROSSSLOT` 校验, 去重升序 `KeyLock`, 写路径单次 `authorize_slot` -> `prepare_authorized_write` 准入与 `commit_slot_batch` / `commit_group_batch` 共识提交; 写型 Lua 单请求按 `DataGroup` 队列跨连接合批 (空闲首个请求零等待, 在途期间聚下一批, 条数/输入字节上限, 批内 `TxOverlay` 保存点隔离, 单条 Raft 提案 apply 返回后释放锁), 集群 `EVAL*` 流水线按 `DataGroup` 分桶并发合批;
  - 只读 Pipeline (`execute_pipeline_batch` / `execute_readonly_pipeline`) 复用单次 `now_ms`, 对连续同质 `GET` 段调用 `CommandEngine::execute_get_batch` 单次 `multi_get_pinned` 读取并按原顺序/错误隔离返回; 集群在 `LeaseRead` 与路由鉴权/`group_errs` 校验通过后执行, 混合命令与错误项保持原逐条语义;
  - 单机混合写 Pipeline (`execute_pipeline_batch` / `StandaloneBackend`) 直接从 `items` 中 `Bytes` 借用切片提取锁键避免键字节深拷贝, 并在单批共享 `TxOverlay::new_direct_indexed` 上逐条执行; 每条命令前记录 `op_len`, 失败时 `truncate_to(mark)` 精确回滚该命令写集, 后续健康命令可读取前序成功写入且单条错误不污染后续可见状态; 批尾合并为单次 `apply_batch_owned` 提交;
  - `MGET`/`ZMSCORE`/`SMISMEMBER`/`EXISTS` 携带 `NO_READ_SNAPSHOT`, 由执行后端直读 `DataDB` 单次 `multi_get_pinned` (单 `committed_seq`/`SuperVersion`), 不再为每次只读请求创建 `DataSnapshot`; `GETRANGE` 等跨分块读取命令仍走快照视图;
  - 统一对外暴露 `execute_data_cmd`, `execute_atom_cmd`, `execute_script_eval`, `execute_script_pipeline`, `execute_pipeline_batch`, `handle_cluster_command`, `publish_message` 与 `data_db` 接口.

对应组件白盒测试见 [concurrency-and-backend-test.md](./concurrency-and-backend-test.md).
