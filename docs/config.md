# 配置

配置结构在 `src/common/config.rs`. 未知字段会被拒绝. 下表是代码里的 `Default`. 这些字节数是缓存和写缓冲预算, 不是进程 RSS 上限.

`lab/databases/aikv/single.toml` 只覆盖 `server.bind` 与 `storage.data_dir`. 其余沿用下表.

## server

| 字段 | 默认值 |
| :--- | :--- |
| `bind` | `127.0.0.1:6379` |
| `max_clients` | `10000` |
| `worker_threads` | `0` |
| `storage_worker_threads` | `8` |
| `script_worker_threads` | `4` |
| `key_lock_buckets` | `4096` |
| `proto_max_bulk_len` | `512 MiB` |
| `proto_max_buffer_size` | `64 MiB` |
| `proto_max_parse_depth` | `64` |
| `read_timeout_ms` | `0` |
| `idle_timeout_ms` | `0` |
| `tcp_nodelay` | `true` |
| `tcp_keepalive_secs` | `60` |
| `requirepass` | 未设置 |

## storage

| 字段 | 默认值 |
| :--- | :--- |
| `data_dir` | `./data` |
| `sync_wal` | `false` |
| `block_cache_bytes` | `256 MiB` |
| `write_buffer_manager_bytes` | `128 MiB` |
| `table_cache_capacity` | `256` |
| `meta_cf_write_buffer_bytes` | `32 MiB` |
| `subkey_cf_write_buffer_bytes` | `32 MiB` |
| `compression` | `Lz4` |
| `periodic_compaction_secs` | `86400` |
| `tombstone_grace_secs` | `300` |

`block_cache_bytes` 与 `write_buffer_manager_bytes` 必须各自不小于 `1 MiB`.

## script

| 字段 | 默认值 |
| :--- | :--- |
| `timeout_ms` | `5000` |
| `memory_limit_bytes` | `64 MiB` |
| `cache_max_scripts` | `4096` |

## 集群模式使用

AiKv 集群基于原生 MultiRaft (`1` 个 `MetaRaft` + `N` 个 `DataGroup`, 默认 `16`), 通过 **静态 TOML 配置文件** 组建集群, 不依赖运行时 `CLUSTER MEET` 或 `ADDSLOTS`:

1. **节点准备**: 为每个节点分配唯一 `node_id` (`1`, `2`, `3`), 独立 `storage.data_dir` 与 `cluster.raft_log_dir`.
2. **仅首节点开启引导**: `node 1` 设置 `bootstrap = true`, 其余节点保持 `bootstrap = false`.
3. **填写全量 `peers` 与地址映射**:
   - 容器或跨机部署时务必配置 `advertise_client_addr` 与 `advertise_raft_addr` (供 `MOVED`/`ASK` 重定向与节点间 Raft RPC 建连).
   - 示例 (`node 1` 片段):

```toml
[server]
bind = "0.0.0.0:6379"

[cluster]
enabled = true
node_id = 1
data_group_count = 16
raft_bind = "0.0.0.0:16379"
advertise_client_addr = "192.168.1.101:6379"
advertise_raft_addr = "192.168.1.101:16379"
bootstrap = true

[[cluster.peers]]
node_id = 1
client_addr = "192.168.1.101:6379"
raft_addr = "192.168.1.101:16379"

[[cluster.peers]]
node_id = 2
client_addr = "192.168.1.102:6379"
raft_addr = "192.168.1.102:16379"

[[cluster.peers]]
node_id = 3
client_addr = "192.168.1.103:6379"
raft_addr = "192.168.1.103:16379"
```

4. **客户端与运维命令**: 支持标准 Redis Cluster 客户端 (`CLUSTER SLOTS` / `CLUSTER NODES` / `CLUSTER SHARDS` / `READONLY` / `ASKING`); 缩扩容迁槽使用 `CLUSTER MIGRATE` / `CLUSTER MIGRATION STATUS`.

## 关键可调节参数与内存调优

- **`server.worker_threads`**: 默认 `0` (按可用 CPU 核数自动创建 `SO_REUSEPORT` `current_thread` `WorkerRuntime`); 高核数机器若需限制网络线程数可显式指定正整数.
- **`storage.sync_wal`**: 默认 `false` (异步 OS 页缓存刷盘, 对齐 Kvrocks 默认 `sync no`); 强持久化场景设为 `true` (每次写批 `fdatasync`).
- **内存预算与 `2 GB` 容器调优**:
  - `block_cache_bytes` (`256 MiB`) 与 `write_buffer_manager_bytes` (`128 MiB`) 为引擎内部账本配额, **不等于进程 `RSS` 上限**.
  - 实际 `Anon` 内存会叠加 `Block::restarts` (`~10%–20%`), `SkipList` 节点元数据放大 (`~1.6x–2.0x`), `TableCache` 常驻的 Bloom/Index (`table_cache_capacity = 256`) 以及 `ZREM` 等大删除触发的 Compaction 临时缓冲.
  - 在 `2C / 2G` 容器实测中, 默认值 (`256 MiB / 128 MiB / 256 / 32 MiB`) 配合 `Dockerfile` `MALLOC_CONF="dirty_decay_ms:500,muzzy_decay_ms:500,background_thread:true"` 可将 `Anon` 峰值压在 `~867 MB`; 大内存宿主机可按总可用内存的 `35%–45%` 放大 `block_cache_bytes`, 并相应调高 `table_cache_capacity`.
  - 可通过 `INFO storage` 里的 `block_cache_usage_bytes`, `write_buffer_manager_used_bytes` 与 `table_cache_entries` 实时观测各子系统占用.

## cluster

| 字段 | 默认值 |
| :--- | :--- |
| `enabled` | `false` |
| `node_id` | `1` |
| `data_group_count` | `16` |
| `raft_log_dir` | `./raft_log` |
| `raft_write_buffer_bytes` | `32 MiB` |
| `raft_block_cache_bytes` | `16 MiB` |
| `heartbeat_interval_ms` | `100` |
| `election_timeout_min_ms` | `300` |
| `election_timeout_max_ms` | `600` |
| `rpc_connect_timeout_ms` | `1000` |
| `rpc_request_timeout_ms` | `3000` |
| `raft_bind` | `127.0.0.1:16379` |
| `advertise_client_addr` | 未设置 |
| `advertise_raft_addr` | 未设置 |
| `snapshot_logs_threshold` | `10000` |
| `auto_balance_leaders` | `true` |
| `bootstrap` | `false` |
| `peers` | 空 |

`peers` 的每一项包含 `node_id`, `client_addr`, `raft_addr`. `raft_write_buffer_bytes` 与 `raft_block_cache_bytes` 在启用集群时必须各自不小于 `1 MiB`.
