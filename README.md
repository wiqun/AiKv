# AiKv

基于 `AiDb` 嵌入式存储引擎构建的 Rust 持久化键值服务端与原生 MultiRaft 分布式集群, 兼容 Redis `RESP2` / `RESP3` 协议.

## 核心设计立场

- **单一同步命令引擎**: 普通命令, `Lua 5.1` (`redis.call`) 与 `ATOM.EXEC` 100% 复用唯一一套同步 `CommandEngine` (`StoreView` + `TxOverlay` -> `WriteBatch`), 单机与集群仅在异步 `ExecutionBackend` 分流.
- **节点级双库物理隔离**: 节点级 `DataDB` (`MetaCF` / `SubkeyCF` / `RaftMetaCF`) 与 `RaftLogDB` 物理隔离并各自独立 `WriteBufferManager` 与 `BlockCache` (仅按需共享 `TableCache`), 隔离共识刷盘与业务 `WriteStall` 故障域; 集合统一 `MetaKey` + `CollectionVersion` + `Subkey` 实现 O(1) `DEL`, String 支持 `32 KiB` 阈值 `InlineString` / `4 KiB` 稀疏 `ChunkedString` 局部读写.
- **异步网络与阻塞计算解耦**: `tokio` 网络层零 `$O(N^2)$` 拷贝增量解析, `AiDb` 磁盘 I/O 与线程独占 `LuaSandbox` 均隔离在专用工作线程池; 集群采用 `OpenRaft` 流水线与轻量复用 TCP `RpcTransport`.
- **独立黑盒持续验收**: 协议级黑盒验收套件与 `src/` 物理隔离, 支持按常规功能, 容错稳定性与性能基准三级递进验证.

## 架构分层

```mermaid
flowchart LR
    PROTO["protocol<br>RESP2 / RESP3"] --> SERVER["server<br>连接与并发调度"]
    SERVER --> ENGINE["engine / script<br>同步命令与 Lua 5.1"]
    SERVER --> CLUSTER["cluster<br>MultiRaft 与 RpcTransport"]
    ENGINE --> STORAGE["storage / codec<br>DataDB 三列族"]
    CLUSTER --> STORAGE
    CLUSTER --> RAFTLOG["RaftLogDB<br>独立共识日志库"]
    CLUSTER --> PUBSUB["pubsub<br>轻量广播"]
```

## 明确不做什么

- 不自研底层 LSM-Tree 存储引擎, 所有持久化读写严格通过 `AiDb` 公开 API 完成.
- 不为单机, 集群与脚本维护多套命令逻辑或适配层.
- 不将 Redis 协议, `16384` `Slot` 或业务语义下沉至 `AiDb`.
- 不承担旧版本内部键编码或存量集群元数据的迁移兼容; 服务端固定单库 `DB 0`.

## 快速开始

### 环境依赖

- Rust >= 1.100 (最新稳定版)
- 上游 `AiDb` 引擎 (`Cargo.toml` 默认锁定 Git `rev`, 本地联调可通过 `.cargo/config.toml` patch 指向同级 `../aidb`)
- Python >= 3.15 与 `uv` >= 0.13 (用于文档门禁, 工程看板与 `.agents/tests/` 黑盒验收)
- 容器镜像构建另需 Docker Engine 23+ (BuildKit). 本机黑盒仍使用 `cargo build --release` 的二进制.

### 构建与测试

```sh
cargo build --release
cargo test
```

### 容器

```sh
docker build -t aikv:dev .
```

## 文档导航

- 仓级工程红线与常用命令: [AGENTS.md](./AGENTS.md)
- 领域术语词典: [GLOSSARY.md](./GLOSSARY.md)
- 系统架构与组件目录: [ARCHITECTURE.md](./ARCHITECTURE.md)
- 装配顺序与验收标准: [ROADMAP.md](./ROADMAP.md)
- 外部黑盒测试总览: [.agents/tests/README.md](./.agents/tests/README.md)
