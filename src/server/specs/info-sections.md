# server: `INFO` 输出分段与字段规约

> 对齐 Redis `8.8.4` 与 Apache Kvrocks `2.17.0` 编写, 引擎底层指标收敛于 `# AiDb`.
> `INFO [section ...]` 支持按分段名过滤 (大小写不敏感), 分段间以 `\r\n\r\n` 空行分隔; 无参数或 `default` 返回 11 个核心分段 (含 `# AiDb`, 省略 `Commandstats` 与 `Latencystats`); `all` / `everything` 返回全量 13 分段; 未识别分段将被忽略. 对应白盒测试见 [info-sections-test.md](./info-sections-test.md).

```mermaid
flowchart LR
    Req["INFO [section ...]"] --> Parse["解析 section 参数 (大小写不敏感)"]
    Parse -->|"空 / default"| Def["输出 11 核心分段 (含 # AiDb)"]
    Parse -->|"all / everything"| All["输出全量 13 分段"]
    Parse -->|"指定分段"| Filter["按分段名过滤"]
    Def --> Out["采集 ServerMetrics + StorageMetrics + /proc"]
    All --> Out
    Filter --> Out
```

---

## 分段总览与三引擎对比

| 分段 | AiKv (`default`) | AiKv (`all`) | Kvrocks (2.17.0) | Redis (8.8.4) | 核心对齐说明 |
| :--- | :---: | :---: | :---: | :---: | :--- |
| `Server` | ✓ | ✓ | ✓ | ✓ | 暴露 `aikv_version`, `redis_version` (`8.8.4`), `aidb_version`, `aikv_git_sha1`, `bitfield_mode`, `run_id`, `uptime_*` 等 |
| `Clients` | ✓ | ✓ | ✓ | ✓ | `connected_clients`, `maxclients`, `blocked_clients:0`, `pubsub_clients` |
| `Memory` | ✓ | ✓ | ✓ | ✓ | 纯 Safe Rust `/proc` + `ScriptRuntime`, 对齐 Kvrocks `used_memory_rss*`, `used_memory_peak*`, `used_memory_lua*`, `total_system_memory*` |
| `Persistence` | ✓ | ✓ | ✓ | ✓ | 真实追踪 `SAVE`/`BGSAVE` (`loading`, `bgsave_in_progress`, `last_bgsave_*`, `sync_wal`) |
| `Stats` | ✓ | ✓ | ✓ | ✓ | `total_connections_received`, `total_commands_processed`, `instantaneous_*`, `total_net_*`, `keyspace_hits/misses`, `eval_cache_*`, `redirect_*` |
| `Replication` | ✓ | ✓ | ✓ | ✓ | 固定输出 `role:master` 与 `connected_slaves:0` (MultiRaft 摘要在 `Cluster`) |
| `CPU` | ✓ | ✓ | ✓ | ✓ | Linux `/proc/self/stat` 采集 `used_cpu_{sys,user,sys_children,user_children}` |
| `Commandstats` | ✗ | ✓ | ✓ | ✓ | 仅输出 `calls > 0` 的命令: `cmdstat_<cmd>:calls=...,usec=...,usec_per_call=...,failed_calls=...` |
| `Latencystats` | ✗ | ✓ | ✗ | ✓ | 仅输出 `calls > 0` 的命令: `latency_percentiles_usec_<cmd>:p50=...,p95=...,p99=...,p99.9=...,max=...` |
| `Errorstats` | ✓ | ✓ | ✗ | ✓ | 按 13 类 RESP 错误前缀输出 `count > 0` 的 `errorstat_<CODE>:count=...` |
| `Cluster` | ✓ | ✓ | ✓ | ✓ | `cluster_enabled`; 集群模式追加 `cluster_node_id`, `route_version`, `meta_raft_role`, `raft_groups_total`, `raft_leader_groups` 等 |
| `Keyspace` | ✓ | ✓ | ✓ | ✓ | `last_dbsize_scan_timestamp`, `db0:keys=...,expires=...,avg_ttl=...` (缓存 `DBSIZE` 精确扫描), `sequence`, `used_db_size` |
| `AiDb` | ✓ | ✓ | ✗ (`RocksDB`) | ✗ | 暴露 `DataDB` 缓存, `MemTable`, `levels`, `estimate_keys[cf]`, `flush_count`, `compaction_count`, `write_stall_*`, `db_op_*`; 集群追加 7 项 `raft_log_*` |

---

## 核心字段与语义边界

- **`# Server` / `# Clients` / `# Memory` / `# Persistence` / `# CPU`**:
  - `Server` 同时输出 `aikv_version` 与 `redis_version` (`8.8.4`), 确保 Redis 生态客户端与监控探针兼容;
  - `Memory` 在 `#![forbid(unsafe_code)]` 下仅基于 `/proc/self/status` (`VmRSS`), `/proc/meminfo` (`MemTotal`) 与 `ScriptRuntime::used_memory_bytes()`, 不伪造逻辑 `used_memory` 与碎片率.
- **`# Stats` / `# Commandstats` / `# Latencystats` / `# Errorstats`**:
  - `total_connections_received` 归位 `# Stats`; `instantaneous_ops_per_sec` 与 `instantaneous_{input,output}_kbps` 由 200ms 16 槽滑动窗口采样计算;
  - `Commandstats` 与 `Latencystats` 仅在 `INFO all` / `INFO everything` 或显式请求时输出.
- **`# Cluster` / `# Keyspace` / `# AiDb`**:
  - `# Keyspace` 的 `db0` 严格缓存最近一次 `DBSIZE` 扫描结果, 与 `# AiDb` 的瞬时 `estimate_keys[cf]` 解耦;
  - `# AiDb` 对每个存活 `ColumnFamily` (`default`, `subkey`, `raft_meta`) 输出 `estimate_keys[cf]`, `num_files_at_level[cf]`, `sst_bytes[cf]` 与 `estimate_pending_compaction_bytes[cf]`, 集群模式下追加 `raft_log_sst_bytes`, `raft_log_mem_tables`, `raft_log_num_files_at_level`, `raft_log_block_cache_usage`, `raft_log_write_buffer_used_bytes`, `raft_log_wal_written_bytes`, `raft_log_write_stall_count`.
