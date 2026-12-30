# AiKv

基于 `AiDb` 嵌入式存储引擎构建的 Rust 持久化键值服务端与原生 MultiRaft 分布式集群, 兼容 Redis `RESP2` / `RESP3` 协议.

## 核心设计立场

- **单一同步命令引擎**: 普通命令, `Lua 5.1` (`redis.call`) 与 `ATOM.EXEC` 100% 复用唯一一套同步 `CommandEngine` (`StoreView` + `TxOverlay` -> `WriteBatch`), 单机与集群仅在异步 `ExecutionBackend` 分流.
- **业务存储与共识日志物理隔离**: 节点级 `DataDB` (`MetaCF` / `SubkeyCF` / `RaftMetaCF`) 与节点级共享单预零顺序 WAL (`NodeSharedWal`) 物理隔离, 彻底隔离共识刷盘与业务 `WriteStall` 故障域; 集合统一 `MetaKey` + `CollectionVersion` + `Subkey` 实现 O(1) `DEL`, String 支持 `32 KiB` 阈值 `InlineString` / `4 KiB` 稀疏 `ChunkedString` 局部读写.
- **异步网络与阻塞计算解耦**: `tokio` 网络层零 `$O(N^2)$` 拷贝增量解析. 单机与集群非阻塞常规命令均在 `WorkerRuntime` 内直通执行. `LuaSandbox` 仍使用独立脚本线程. 集群写走共识提交.
- **独立黑盒持续验收**: 协议级功能与容错黑盒与 `src/` 物理隔离. `v3.1-fixed` 多库对齐吞吐基准由 `../ops-tools/debug/bench.sh` (`databases/aikv/bench/`) 承接.

## 架构分层

```mermaid
flowchart LR
    PROTO["protocol<br>RESP2 / RESP3"] --> SERVER["server<br>连接与并发调度"]
    SERVER --> ENGINE["engine / script<br>同步命令与 Lua 5.1"]
    SERVER --> CLUSTER["cluster<br>MultiRaft 与 RpcTransport"]
    ENGINE --> STORAGE["storage / codec<br>DataDB 三列族"]
    CLUSTER --> STORAGE
    CLUSTER --> RAFTLOG["NodeSharedWal<br>节点级共享单 WAL"]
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
- 上游 `AiDb` 引擎 (`Cargo.toml` 固定指向 `main` 分支, 开发期由工作区根 `.cargo/config.toml` 自动 patch 到同级 `../aidb`)
- Python >= 3.15 与 `uv` >= 0.13 (用于文档门禁, 工程看板与 `.agents/tests/` 黑盒验收)
- 容器镜像构建另需 Docker Engine 23+ (BuildKit). 本机黑盒仍使用 `cargo build --release` 的二进制.

### 构建与测试

```sh
cargo build --release
cargo test
```

### 容器

```sh
docker build -t aikv:dev .   # 单仓拉取 AiDb@main 构建; 联调未推送本地 ../aidb 请在 ../ops-tools 下执行 ./debug/build.sh
```

## 文档导航

- 仓级工程红线与常用命令: [AGENTS.md](./AGENTS.md)
- 领域术语词典: [GLOSSARY.md](./GLOSSARY.md)
- 系统架构与组件目录: [ARCHITECTURE.md](./ARCHITECTURE.md)
- 装配顺序与验收标准: [ROADMAP.md](./ROADMAP.md)
- 当前优化任务与状态: [TODO.md](./TODO.md)
- 2C 单机与集群部署配置指南: [DEPLOYMENT.md](./DEPLOYMENT.md)
- 外部黑盒测试总览: [.agents/tests/README.md](./.agents/tests/README.md)
- 命令支持矩阵: [src/common/specs/command-matrix.md](./src/common/specs/command-matrix.md)
- `INFO` 输出字段: [src/server/specs/info-sections.md](./src/server/specs/info-sections.md)
- 配置默认值与边界: [src/common/specs/error-and-config.md](./src/common/specs/error-and-config.md)
