# 系统架构与组件目录

本文件仅描述 `AiKv` **当前生效**的全局架构与 `9` 组件单向无环依赖拓扑 (DAG), 不保留历史演进记录.

## 全局架构

- 全局架构按传递约简展示组件层级依赖骨架 (上层可沿有向路径依赖下游), 各组件精确直连依赖与内部契约见对应 `README.md` 及 `specs/`.

```mermaid
flowchart TD
    server --> engine
    server --> script
    server --> cluster
    server --> protocol
    script --> engine
    engine --> storage
    engine --> protocol
    engine --> pubsub
    cluster --> storage
    cluster --> pubsub
    storage --> codec
    protocol --> common
    codec --> common

    classDef orch fill:#e5dbff,stroke:#7950f2,color:#3b1f82
    classDef coord fill:#ffe8cc,stroke:#f76707,color:#7c2d00
    classDef atomic fill:#d0ebff,stroke:#1c7ed6,color:#0b3d70
    classDef base fill:#f1f3f5,stroke:#868e96,color:#343a40

    class server orch
    class engine,script,cluster coord
    class protocol,codec,storage,pubsub atomic
    class common base
```

> 图例: 紫 = 编排组件 | 橙 = 协同组件 | 蓝 = 原子组件 | 灰 = 基础组件

## 架构不变量

- **严格单向无环分层**: 遵循 `基础层 -> 原子层 -> 协同层 -> 编排层` 自上而下依赖, 严禁同层循环依赖或底层反向引用上层.
- **单一同步命令引擎**: 普通命令, `Lua 5.1` (`redis.call`) 与 `ATOM.EXEC` 100% 复用唯一一套同步 `CommandEngine`, 统一读写 `StoreView` + 内存 `TxOverlay` 并产出 `WriteBatch`; 单机与集群仅在 `ExecutionBackend` 提交层分流.
- **业务存储与共识日志物理隔离**: 节点级 `DataDB` (`MetaCF`, `SubkeyCF`, `RaftMetaCF`) 与节点级共享单预零顺序 WAL (`NodeSharedWal`) 物理隔离, 彻底消除 LSM 日志写放大并隔离业务 `WriteStall` 故障域.
- **统一二进制安全编码与 O(1) 删除**: 单机与集群共用 `[slot_id: 2B BE]` 前置 `MetaKey` 与长度定界 `Subkey`; 集合统一走 `MetaKey` + `CollectionVersion` + `Subkey`, `DEL` 恒为 O(1) 删 `MetaKey` 并由后台 `CompactionFilter` 异步回收; String 采用 `32 KiB` 阈值的 `InlineString` / `4 KiB` 稀疏 `ChunkedString` 双模自适应布局.
- **异步网络与阻塞计算解耦**: `tokio` `WorkerRuntime` 仅做增量零 `$O(N^2)$` 拷贝协议编解码, 异步连接调度与单机/集群非阻塞常规读写直通; 同步 `Ready`-Loop MultiRaft (`RaftCore` + `ReadyDriver`) 运行于固定分片独立 OS 线程, `LuaSandbox` 与 `KEYS`/`SCAN`/运维命令运行在专用工作线程池.
- **无死锁并发与零脏读线性一致**: 纯只读请求无锁直读 `SuperVersion`; 写请求遵守固定锁序 (`SlotLock` -> 升序 `KeyLock`) 并持锁至 `ExecutionBackend` 提交完成, 零全局 STW 锁与零未提交脏读.
- **单源路由与精简依赖**: 集群拓扑以 `MetaRaft` 发布的 `RouteSnapshot` 为唯一事实源, 节点间通信走轻量复用 TCP `RpcTransport`, 服务端仅暴露固定单库 `DB 0`.

## 组件目录

- **调用其他组件时**: 仅需阅读目标组件的 `README.md`.
- **开发或重构某组件时**: 阅读目标组件的 `README.md` 及其 `specs/` 目录.

| 组件名称 | 类型 | 所在路径 | 核心职责边界 | 契约入口 |
| :--- | :--- | :--- | :--- | :--- |
| `common` | 基础组件 | `src/common/` | 类型化错误, 配置模型, `Slot` 与 `HashTag` 计算, 命令元数据表, 原子指标与编译期开关 | [README.md](./src/common/README.md) |
| `protocol` | 原子组件 | `src/protocol/` | 零 `$O(N^2)$` 拷贝的 `RESP2` / `RESP3` 流式增量解析器与编码器 | [README.md](./src/protocol/README.md) |
| `codec` | 原子组件 | `src/codec/` | `MetaKey`, `Subkey`, 9B 定长头, `CollectionVersion`, `InlineString`/`ChunkedString`, `DUMP`/`RESTORE` 与边界校验 | [README.md](./src/codec/README.md) |
| `pubsub` | 原子组件 | `src/pubsub/` | 轻量非持久化 `PubSubHub` 频道订阅管理与本地实时分发 | [README.md](./src/pubsub/README.md) |
| `storage` | 原子组件 | `src/storage/` | `DataDB` 三列族装配, `StoreView`, `TxOverlay`, `SegmentCache`, `CompactionFilter` 异步 GC 与 `Slot` 快照读写 | [README.md](./src/storage/README.md) |
| `engine` | 协同组件 | `src/engine/` | 唯一同步 `CommandEngine` (`String`/`Bitmap`, `Hash`, `Set`, `ZSet`, `List`, `Streams`, `JSON.*`, `Key`, `ATOM.EXEC`) | [README.md](./src/engine/README.md) |
| `script` | 协同组件 | `src/script/` | 线程独占 `Lua 5.1` VM 池, `LuaSandbox`, `cjson`/`bit` 内置库与 `EVALSHA` LRU 缓存 (复用 `engine`) | [README.md](./src/script/README.md) |
| `cluster` | 协同组件 | `src/cluster/` | 同步 `Ready`-Loop MultiRaft (`RaftCore` + `ReadyDriver`), `MetaRaft` + `DataGroup`, `GroupRegistry`, `MembershipReconciler`, `NodeSharedWal`, 跨组单帧 `MultiRaftBatch` RPC, `RouteSnapshot`, `SlotMigration` 与在线扩缩容 | [README.md](./src/cluster/README.md) |
| `server` | 编排组件 | `src/server/` | `tokio` TCP 接入, Pipeline 调度, `SlotLock`/`KeyLock` 并发控制, 工作线程池与单机/集群 `ExecutionBackend` | [README.md](./src/server/README.md) |
