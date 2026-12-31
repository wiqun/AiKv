# common: 错误, 配置与编译期开关规约

定义 `AiKv` 统一类型化错误 `Error`, RESP 错误映射, 共享存储编码常量, 编译期 `BITFIELD` 位序开关以及四模块分层配置 `AiKvConfig`. 对应测试见 [error-and-config-test.md](./error-and-config-test.md).

## 1. 核心流程与边界

```mermaid
flowchart LR
    Input["配置加载或命令执行"] --> Check["validate / 错误构造"]
    Check -->|"合法"| Ok["产出 AiKvConfig"]
    Check -->|"配置越界"| CfgErr["Error::Config"]
    Check -->|"协议/路由/存储异常"| Map["to_resp_error 清洗 \\r\\n"]
    Map --> Resp["标准 RESP 错误回复"]
```

- **零 Panic 错误模型**: 非测试代码严禁 `unwrap()`, `expect()` 与 `panic!()`; 系统 I/O, 存储引擎, 协议解析, 类型冲突与集群重定向均通过 `Error` 显式向上返回.
- **RESP 帧注入防护**: `Error::to_resp_error()` 必须清洗错误文本中的 `\r` 与 `\n` (替换为空格), 防止异常信息破坏 RESP 行帧边界.
- **编译期开关约束**: `BITFIELD` 位序仅通过 Cargo feature `bitfield-lsb` 在编译期切换 (`MsbFirst` 为默认内核行为, `LsbFirst` 为兼容分支), 不暴露运行时配置项.

## 2. 错误类型与共享常量

### `Error` 与 `Result`

```rust
#[derive(Debug, thiserror::Error)]
pub enum Error {
    Io(#[from] std::io::Error),
    Storage(#[from] aidb::Error),
    Protocol(String),
    Config(String),
    Codec(String),
    WrongType,
    CrossSlot,
    Moved { slot: u16, addr: String },
    Ask { slot: u16, addr: String },
    TryAgain(String),
    ClusterDown(String),
    NoScript(String),
    BusyKey,
    NoAuth,
    ReadOnly(String),
    WrongArity(String),
    UnknownCommand(String),
    Syntax(String),
    NotInteger,
    NotFloat,
    Command(String),
    Script(String),
    Cluster(String),
}

pub type Result<T> = std::result::Result<T, Error>;
```

- `resp_code(&self) -> &'static str`: 返回标准 RESP 错误码前缀 (`WRONGTYPE`, `CROSSSLOT`, `MOVED`, `ASK`, `TRYAGAIN`, `CLUSTERDOWN`, `NOSCRIPT`, `BUSYKEY`, `NOAUTH`, `READONLY`, `ERR`).
- `to_resp_error(&self) -> String`: 返回不带前导 `-` 与尾部 `\r\n` 的完整清洗后 RESP 错误正文.
- `is_redirect(&self) -> bool`: 仅 `Moved` 与 `Ask` 返回 `true`.

### 编译期开关与共享常量

| 标识 | 类型 / 值 | 说明 |
| :--- | :--- | :--- |
| `BitfieldBitOrder` | `MsbFirst` / `LsbFirst` | `BITFIELD` 字节内位序枚举 |
| `BITFIELD_BIT_ORDER` | `BitfieldBitOrder` | 默认 `MsbFirst`, 启用 `bitfield-lsb` feature 时为 `LsbFirst` |
| `is_bitfield_lsb_first()` | `bool` | 编译期常量函数, 返回当前是否启用 `LsbFirst` |
| `DEFAULT_DB_INDEX` | `usize = 0` | 服务端固定暴露逻辑库编号 |
| `INLINE_STRING_THRESHOLD_BYTES` | `usize = 32 * 1024` | `InlineString` 与 `ChunkedString` 晋升阈值 (`32 KiB`) |
| `CHUNKED_STRING_SEGMENT_BYTES` | `usize = 4 * 1024` | `ChunkedString` 固定稀疏分块大小 (`4 KiB`) |
| `MAX_COLLECTION_ELEMENT_BYTES` | `usize = 65_535` | 集合元素最大允许字节长度 |
| `COLLECTION_KEY_FORBIDDEN_BYTE` | `u8 = 0x01` | 集合逻辑主名禁止包含的保留字节 |

## 3. 分层配置模型 `AiKvConfig`

所有配置结构体均标注 `#[serde(default, deny_unknown_fields)]`, `for_testing()` 构造低资源测试预设, `validate()` 在越界或约束冲突时返回 `Err(Error::Config(_))`.

### `ServerConfig`

| 字段 | 类型 | 默认值 | 合法边界 |
| :--- | :--- | :--- | :--- |
| `bind` | `String` | `"127.0.0.1:6379"` | 非空字符串 |
| `max_clients` | `usize` | `10_000` | `>= 1` |
| `worker_threads` | `usize` | `0` | `0` 按模式自动解析 `SO_REUSEPORT` `WorkerRuntime` 数量: 单机 `available_parallelism().clamp(2, 8)`, 集群 `(cpus / 2).clamp(1, 8)`; 显式非零按配置; `bind` 端口为 `0` 时保持单监听 |
| `storage_worker_threads` | `usize` | `8` | `>= 1` |
| `script_worker_threads` | `usize` | `4` | `>= 1` |
| `key_lock_buckets` | `usize` | `4096` | `>= 64` 且为 2 的幂 |
| `proto_max_bulk_len` | `usize` | `512 MiB` | `>= 1024` |
| `proto_max_buffer_size` | `usize` | `64 MiB` | `>= proto_max_bulk_len.min(64 KiB)` 且 `>= 4096` |
| `proto_max_parse_depth` | `usize` | `64` | `>= 1` |
| `read_timeout_ms` | `u64` | `0` | `0` 表示禁用 |
| `idle_timeout_ms` | `u64` | `0` | `0` 表示禁用 |
| `tcp_nodelay` | `bool` | `true` | - |
| `tcp_keepalive_secs` | `u64` | `60` | - |
| `requirepass` | `Option<String>` | `None` | 若为 `Some("")` 报错 |
| `slowlog_log_slower_than` | `i64` | `5_000` | 微秒阈值 (`< 0` 禁用, `0` 全量记录; 支持 `CONFIG SET`) |
| `slowlog_max_len` | `usize` | `2048` | 环形队列最大条数 (`0` 不保留; 支持 `CONFIG SET`) |
| `dbsize_cache_ttl_ms` | `u64` | `10_000` | `DBSIZE` 缓存冷却毫秒 (`0` 表示每次同步全扫) |
| `metrics_bind` | `Option<String>` | `None` | 可选只读 HTTP `/metrics` 与 `/healthz` 监听地址 (`None` 关闭) |

### `StorageConfig`

| 字段 | 类型 | 默认值 | 合法边界 |
| :--- | :--- | :--- | :--- |
| `data_dir` | `String` | `"./data"` | 非空字符串 |
| `sync_wal` | `bool` | `false` | 单机默认异步 WAL, 集群 `NodeSharedWal` 独立强刷 |
| `block_cache_bytes` | `usize` | `384 MiB` | `>= 1 MiB` |
| `write_buffer_manager_bytes` | `usize` | `128 MiB` | `>= 1 MiB` |
| `table_cache_capacity` | `usize` | `1024` | `>= 16` |
| `meta_cf_write_buffer_bytes` | `usize` | `32 MiB` | `>= 64 KiB` |
| `subkey_cf_write_buffer_bytes` | `usize` | `32 MiB` | `>= 64 KiB` |
| `compression` | `CompressionType` | `Lz4` | `Zstd` 仅在启用 `zstd` feature 时允许 (工程默认已启用 `zstd` feature) |
| `bottommost_compression` | `CompressionType` | `Lz4` | `MetaCF`/`SubkeyCF` 最底层 (`Lmax`) 压缩算法; `L0-L1` 固定 `None`, 中间层使用 `compression`; `Zstd` 可显式开启且 116 实测底部压实字节 `-30.5%` 但冷 L6 读有明显回退, 默认保持 `Lz4` |
| `periodic_compaction_secs` | `u64` | `86_400` | `0` 表示禁用周期压实 |
| `tombstone_grace_secs` | `u64` | `300` | `>= 0` (`Subkey` 过期宽限期秒数) |
| `hot_cache_bytes` | `usize` | `0` | 存储语义层有界热点缓存总字节上限 (`0` 禁用) |
| `hot_cache_max_entry_bytes` | `usize` | `4096` | 单条热缓存条目最大键值字节数; `hot_cache_bytes > 0` 时须 `>= 64` |
| `io_backend` | `IoBackend` | `Posix` | `posix`/`direct`/`io_uring`; 仅 `direct`/`io_uring` 对 `.sst` 只读句柄启用 Direct I/O |
| `io_queue_depth` | `usize` | `32` | `1..=4096` (`io_uring` 队列深度与单批提交上限) |
| `io_alignment_bytes` | `usize` | `0` | `0` 表示按 `STATX_DIOALIGN` 自动探测; 非零须为 `512..=65536` 的 2 的幂 |

### `ScriptConfig` 与 `ClusterConfig`

| 结构与字段 | 类型 | 默认值 | 合法边界 |
| :--- | :--- | :--- | :--- |
| `ScriptConfig::timeout_ms` | `u64` | `5_000` | `>= 1` |
| `ScriptConfig::memory_limit_bytes` | `usize` | `64 MiB` | `>= 1 MiB` |
| `ScriptConfig::cache_max_scripts` | `usize` | `4_096` | `>= 1` |
| `ScriptConfig::key_validation` | `ScriptKeyValidation` | `warn` | `allow`/`warn`/`reject`; `warn` 灰度观测未声明 key (逐次累计指标并按 `1000ms` 窗口聚合限流日志), `reject` 严格 fatal 中止 |
| `ClusterConfig::enabled` | `bool` | `false` | - |
| `ClusterConfig::node_id` | `u16` | `1` | `<= 1023` (10-bit `CollectionVersion` 节点标识) |
| `ClusterConfig::data_group_count` | `u16` | `16` | `1..=16_384` |
| `ClusterConfig::raft_log_dir` | `String` | `"./raft_log"` | 非空字符串 |
| `ClusterConfig::raft_write_buffer_bytes` | `usize` | `32 MiB` | `>= 1 MiB` |
| `ClusterConfig::raft_block_cache_bytes` | `usize` | `16 MiB` | `>= 1 MiB` |
| `ClusterConfig::heartbeat_interval_ms` | `u64` | `100` | `>= 1` |
| `ClusterConfig::election_timeout_min_ms` | `u64` | `300` | `> heartbeat_interval_ms` |
| `ClusterConfig::election_timeout_max_ms` | `u64` | `600` | `> election_timeout_min_ms` |
| `ClusterConfig::rpc_connect_timeout_ms` | `u64` | `1_000` | `>= 1` |
| `ClusterConfig::rpc_request_timeout_ms` | `u64` | `3_000` | `>= 1` |
| `ClusterConfig::raft_bind` | `String` | `"127.0.0.1:16379"` | 非空字符串 (`RpcTransport` 监听地址) |
| `ClusterConfig::advertise_client_addr` | `Option<String>` | `None` | 非空时覆盖对外通告的客户端地址 |
| `ClusterConfig::advertise_raft_addr` | `Option<String>` | `None` | 非空时覆盖对外通告的 Raft 地址 |
| `ClusterConfig::bootstrap` | `bool` | `false` | 为 `true` 时负责初始化 `MetaRaft` 与全部 `DataGroup` 成员 |
| `ClusterConfig::peers` | `Vec<ClusterPeerConfig>` | `[]` | 集群启用时校验无重复 `node_id` 且各 `client_addr`/`raft_addr` 非空 |
| `ClusterConfig::snapshot_logs_threshold` | `u64` | `10_000` | `>= 1` (触发 Raft 日志快照阈值) |
| `ClusterConfig::raft_log_coalesce_ms` | `u64` | `0` | `<= 100` (共识日志追加合批窗口毫秒, `0` 表示不等待, 收到即刻排空队列已有跨组条目并刷盘) |
| `ClusterConfig::raft_log_coalesce_us` | `u64` | `0` | `<= 100_000` (共识日志微秒合批窗口, 非 `0` 时优先于 `raft_log_coalesce_ms`) |
| `ClusterConfig::raft_sync_log` | `bool` | `true` | - (数据面普通 `Append` 写入是否调用 `sync_data`; `META_GROUP_ID` 与投票/裁剪屏障始终强制刷盘) |
| `ClusterConfig::raft_log_async_sync_interval_ms` | `u64` | `0` | `<= 5_000` (`raft_sync_log=false` 时后台周期执行 `sync_data()` 的毫秒间隔, `0` 禁用, 停机始终强刷) |
| `ClusterConfig::witness_replicas` | `u16` | `0` | `0` 禁用; 非 `0` 时须满足 `replication_factor >= 3`, `witness_replicas < replication_factor` 且 `replication_factor - witness_replicas >= 2` |
| `ClusterConfig::raft_wal_preallocate_bytes` | `u64` | `32 MiB` | `0` 禁用或 `1..=64 MiB`; `NodeSharedWal` 活跃段预分配并零填充的字节数, 非 0 时同时作为段轮转阈值并通过后台预构造下一文件隐藏预分配耗时 |
| `ClusterConfig::disable_data_wal` | `bool` | `false` | 集群模式关闭 `DataDB` 本地 WAL 并由 `DurableApplyBarrier` 后台协调器推进持久化水位与延迟日志回收 (`false` 回退本地 WAL); 二进制默认 `false`, 内部集群部署模板 `cluster-6`/`cluster-3` 经 T5 故障矩阵验证后显式设为 `true` |
| `ClusterConfig::consensus_threads` | `usize` | `0` | `0` 表示按可用 CPU 核数自动伸缩到 `2..=8` 驱动 `ConsensusRuntime` |
| `ClusterConfig::auto_balance_leaders` | `bool` | `true` | - (节点启动后自动将 `DataGroup` Leader 均匀迁移至各节点) |
| `ClusterConfig::replication_factor` | `u16` | `3` | `>= 1` (每个 `DataGroup` 目标副本数) |
| `ClusterConfig::meta_voter_cap` | `u16` | `3` | `>= 1` (`MetaRaft` 最大 Voter 数量, 超出节点以 Learner 加入) |
| `ClusterConfig::join` | `bool` | `false` | 为 `true` (或命令行 `--join`) 时以空节点启动并等待 `CLUSTER ADDNODE` 接入 |

#### `ClusterPeerConfig`

| 字段 | 类型 | 合法边界 |
| :--- | :--- | :--- |
| `node_id` | `u16` | `<= 1023`, 集群内唯一 |
| `client_addr` | `String` | 非空字符串 (`host:port`) |
| `raft_addr` | `String` | 非空字符串 (`host:port`) |

### 运行时调优与集群组网要点

- **内存预算区分**: `block_cache_bytes` 与 `write_buffer_manager_bytes` 为存储引擎内部账本配额, **不等于进程 `RSS` 上限**. 实际常驻内存会叠加 `Block::restarts` (`~10%–20%`), `SkipList` 节点元数据放大 (`~1.6x–2.0x`), `TableCache` 常驻 Bloom/Index 以及后台 Compaction 临时缓冲; 可通过 `INFO storage` 观测实际账面占用.
- **WAL 刷盘**: `storage.sync_wal` 默认 `false` (异步 OS 页缓存刷盘); 强持久化场景设为 `true` (每次写批 `fdatasync`).
- **静态 TOML 组网与在线扩缩容**: 初始集群通过静态配置文件引导 (不使用 `CLUSTER MEET` / `ADDSLOTS`):
  1. 为各节点分配唯一 `node_id` 与独立的 `storage.data_dir` / `cluster.raft_log_dir`;
  2. 仅首节点设置 `bootstrap = true`, 其余初始节点保持 `bootstrap = false`;
  3. 容器或跨机部署时显式填写 `advertise_client_addr`, `advertise_raft_addr` 与全量 `[[cluster.peers]]`;
  4. 后续在线扩容节点以 `join = true` (或命令行 `--join`) 无 `peers` 启动, 再由集群执行 `CLUSTER ADDNODE`, `CLUSTER REBALANCE [DRAIN <node_id>]` 与 `CLUSTER DELNODE` 完成扩缩容.

```toml
[server]
bind = "0.0.0.0:6379"

[cluster]
enabled = true
node_id = 1
data_group_count = 16
raft_bind = "0.0.0.0:16379"
advertise_client_addr = "203.0.113.101:6379"
advertise_raft_addr = "203.0.113.101:16379"
bootstrap = true

[[cluster.peers]]
node_id = 1
client_addr = "203.0.113.101:6379"
raft_addr = "203.0.113.101:16379"
```
