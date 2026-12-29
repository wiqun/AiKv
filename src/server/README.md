# server 组件

异步网络编排与并发控制组件, 负责 `tokio` TCP 连接接入与零 `$O(N^2)$` 拷贝协议流水线, `SlotLock` -> 升序 `KeyLock` 无死锁并发控制, 专用 `StorageWorkerPool`, 统一 `ExecutionBackend` 契约 (`StandaloneBackend` 与 `ClusterBackend`), 连接态/运维/集群路由命令, `PubSubHub` 推送桥接及 `ServerState` 生命周期管理.

## 1. 职责与边界

- **做什么**:
  - 监听 TCP 端口并基于 `RespParser` / `encode` 执行流式增量解码与批量响应写回, 支持 `RESP2`/`RESP3` (`HELLO`) 与 `max_clients`/`read_timeout_ms`/`idle_timeout_ms` 护栏;
  - 对纯只读命令与 `EVAL_RO`/`EVALSHA_RO` 零锁直读快照 (集群模式默认执行 `LeaseRead` 线性读校验并在租约失效或切主窗口自动回退 `ReadIndex`, `READONLY` 连接可读取副本快照); 对普通/多键/`ATOM.EXEC` 写命令及严格校验 (`reject`) 模式下的写型 `Lua` 获取 `SlotLock::read` -> 去重升序 `KeyLock` (单机 `allow`/`warn` 兼容模式写型 `Lua` 回退 `SlotLock::write`), 集群带键写型 `Lua` 经 `ClusterScriptCoalescer` 按 `DataGroup` 跨连接合批, 并持锁直至 `ExecutionBackend` 提交应用完成;
  - 通过专用 OS `StorageWorkerPool` 隔离 `AiDb` 同步磁盘 I/O 与 `DataDB::apply_batch` / `DataGroup` 提案提交, 绝不阻塞 `tokio` 网络事件循环;
  - 实现 `AUTH`, `SELECT 0`, `CLIENT`, `INFO`, `CONFIG GET`, `COMMAND`, `SAVE`/`BGSAVE`, `SHUTDOWN`, `CLUSTER` (单机禁用提示, 集群输出拓扑与槽位), `PubSubHub` 实时推送 (`OBJECT` 经 `Dispatcher` 路由至 `CommandEngine`), 以及可选只读 HTTP `/metrics` (`/healthz`) 端点与慢日志结构化 JSON 输出;
  - 管理 `ServerState` (`Initializing` -> `Recovering` -> `Running` -> `Draining` -> `Closed`) 与配置文件加载 (`load_config_file`).
- **不做什么**:
  - 不自研或复写数据命令逻辑 (`engine`), 不操作底层 `MetaKey`/`Subkey` 编码 (`codec`/`storage`), 不承载 MultiRaft 共识状态机 (`cluster`).

## 2. 依赖关系

- **下游依赖**: `common`, `protocol`, `pubsub`, `storage`, `engine`, `script`, `cluster`.

## 3. 核心对外抽象

- 服务端与状态机: `AiKvServer`, `ServerState`, `load_config_file`
- 执行后端与工作池: `ExecutionBackend`, `StandaloneBackend`, `ClusterBackend`, `StorageWorkerPool`
- 并发锁管理器: `LockManager`, `WriteLockGuard`

## 4. 关联决策与详细契约导航

- 关联决策: [ADR-0001](../../.agents/adr/0001-layered-dag-and-sync-command-engine.md), [ADR-0004](../../.agents/adr/0004-multiraft-pipeline-and-lightweight-rpc.md), [ADR-0005](../../.agents/adr/0005-slot-key-concurrency-and-linearizability.md), [ADR-0006](../../.agents/adr/0006-lua-sandbox-isolation-and-scope-boundaries.md), [ADR-0007](../../.agents/adr/0007-standalone-hotpath-and-2c-memory-governance.md), [ADR-0011](../../.agents/adr/0011-info-observability-alignment.md), [ADR-0012](../../.agents/adr/0012-http-metrics-and-slowlog-json-observability.md), [ADR-0017](../../.agents/adr/0017-cluster-hotpath-buffered-rpc-and-group-coalescing.md), [ADR-0018](../../.agents/adr/0018-lua-zero-alloc-cjson-lockfree-cache-and-script-pipeline.md), [ADR-0020](../../.agents/adr/0020-sharded-hot-key-cache-with-commit-invalidation.md), [ADR-0021](../../.agents/adr/0021-cluster-strong-consistency-write-path-optimization.md), [ADR-0025](../../.agents/adr/0025-lua-cluster-key-contract-and-script-coalescing.md), [ADR-0026](../../.agents/adr/0026-memory-quorum-multiraft-fast-log-and-witness.md).
- 并发锁, 工作池与执行后端规约: [specs/concurrency-and-backend.md](./specs/concurrency-and-backend.md) | 对应组件白盒: [specs/concurrency-and-backend-test.md](./specs/concurrency-and-backend-test.md)
- 网络流水线, 运维命令与生命周期规约: [specs/network-and-lifecycle.md](./specs/network-and-lifecycle.md) | 对应组件白盒: [specs/network-and-lifecycle-test.md](./specs/network-and-lifecycle-test.md)
- `INFO` 输出分段与字段规约: [specs/info-sections.md](./specs/info-sections.md) | 对应组件白盒: [specs/info-sections-test.md](./specs/info-sections-test.md)
- HTTP `/metrics` 与慢日志观测规约: [specs/metrics-http.md](./specs/metrics-http.md) | 对应组件白盒: [specs/metrics-http-test.md](./specs/metrics-http-test.md)
- 集群执行后端与 `CLUSTER *` 协议规约: [specs/cluster-backend.md](./specs/cluster-backend.md) | 对应组件白盒: [specs/cluster-backend-test.md](./specs/cluster-backend-test.md)
