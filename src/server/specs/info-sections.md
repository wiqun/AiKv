# server: `INFO` 输出分段与字段规约

> 参照 Apache Kvrocks INFO 分段组织方式编写.
> `INFO [section ...]` 支持按分段名过滤 (大小写不敏感); 无参数或传入 `all` / `default` / `everything` 时返回全部分段; 未识别的分段名将被忽略. 对应白盒测试见 [info-sections-test.md](./info-sections-test.md).

```mermaid
flowchart LR
    Req["INFO [section ...]"] --> Parse["解析 section 参数 (大小写不敏感)"]
    Parse -->|"空 / all / default"| All["汇总全部分段"]
    Parse -->|"指定分段"| Filter["按分段名过滤"]
    All --> Out["采集 ServerMetrics + DataDB 统计并格式化"]
    Filter --> Out
```

---

## 分段总览与三引擎对比

| 分段 | AiKv | Kvrocks (2.17.0) | Redis (8.8.4) | 核心差异 |
| :--- | :---: | :---: | :---: | :--- |
| `Server` | ✓ | ✓ | ✓ | AiKv 仅输出 `aikv_version` 与 `bitfield_mode` |
| `Clients` | ✓ | ✓ | ✓ | AiKv 无阻塞客户端计数 (`blocked_clients`) |
| `Memory` | ✓ | ✓ | ✓ | AiKv 输出进程 `VmRSS`, 无逻辑分配 `used_memory` |
| `Stats` | ✓ | ✓ | ✓ | AiKv 在此汇总命令分类, `BlockCache` 与重定向计数 |
| `Latency` | ✓ | ✗ (`CommandStats`) | ✗ (`Commandstats` + `Latencystats`) | AiKv 原生输出 6 类操作的 `avg_us`/`p50`/`p95`/`p99`/`max_us` |
| `Storage` | ✓ | ✗ (`RocksDB`) | ✗ | AiKv 暴露 `AiDb` 缓存, 内存账本, WAL, Compaction 与 `db_op_*` |
| `Cluster` | ✓ | ✓ | ✓ | `cluster_enabled` (`0` 或 `1`) |
| `Keyspace` | ✓ | ✓ | ✓ | AiKv 当前固定返回 `db0:keys=0` 占位, 不全库扫描 |
| `Persistence` | ✗ | ✓ | ✓ | AiKv 无 RDB/AOF 分段, WAL/Flush 指标在 `Storage` |
| `Replication` | ✗ | ✓ | ✓ | AiKv 采用 MultiRaft, 集群拓扑状态见 `CLUSTER INFO` |
| `CPU` | ✗ | ✓ | ✓ | AiKv 暂不输出进程 CPU 时间统计 |

---

## 1. Server

记录服务端版本与编译期特性开关.

```text
# Server
aikv_version:2.0.0-rc.1
bitfield_mode:msb
```

| 字段 | 类型 | 含义 | 与 Kvrocks 2.17.0 / Redis 8.8.4 差异 |
| :--- | :--- | :--- | :--- |
| `aikv_version` | string | `Cargo.toml` 中的包版本号 | 对应 `kvrocks_version` / `redis_version` |
| `bitfield_mode` | string | `msb` 或 `lsb`, 由编译期特性 `bitfield-lsb` 决定 | AiKv 独有 (Kvrocks 无 `BITFIELD`, Redis 固定支持 `BITFIELD`) |

---

## 2. Clients

记录当前与历史客户端连接数量.

```text
# Clients
connected_clients:1
total_connections_received:5205
```

| 字段 | 类型 | 含义 | 与 Kvrocks 2.17.0 / Redis 8.8.4 差异 |
| :--- | :--- | :--- | :--- |
| `connected_clients` | u64 | 当前活跃客户端连接数 | 一致 |
| `total_connections_received` | u64 | 启动以来累计接受的 TCP 连接数 | 对应 Redis/Kvrocks `Stats` 分段的 `total_connections_received` |

---

## 3. Memory

记录服务端进程的物理常驻内存 (`VmRSS`).

```text
# Memory
used_memory_rss:852578304
used_memory_rss_human:813.08M
```

| 字段 | 类型 | 含义 | 与 Kvrocks 2.17.0 / Redis 8.8.4 差异 |
| :--- | :--- | :--- | :--- |
| `used_memory_rss` | u64 (bytes) | 进程 `/proc/self/status` `VmRSS` 字节数; 非 Linux 平台返回 `0` | 一致; AiKv 不提供逻辑 `used_memory` 与 `mem_fragmentation_ratio` |
| `used_memory_rss_human` | string | `used_memory_rss` 的人类可读格式 | 一致 |

---

## 4. Stats

记录命令分类执行计数, 缓存命中与集群路由统计.

```text
# Stats
total_commands_processed:5149908
total_errors:0
read_commands:2277720
write_commands:2689659
script_commands:182433
atom_exec_commands:0
pubsub_commands:0
cluster_admin_commands:96
eval_cache_hits:182432
eval_cache_misses:0
block_cache_hits:6693339
block_cache_misses:803849
cross_slot_rejects:0
redirect_moved:0
redirect_ask:0
pubsub_published:0
```

| 字段 | 类型 | 含义 |
| :--- | :--- | :--- |
| `total_commands_processed` | u64 | 累计已处理命令总数 |
| `total_errors` | u64 | 累计返回错误的命令数 |
| `read_commands` / `write_commands` | u64 | 只读 / 写入类命令计数 |
| `script_commands` | u64 | `EVAL`/`EVALSHA`/`SCRIPT` 等脚本命令计数 |
| `atom_exec_commands` | u64 | `ATOM.EXEC` 原子批命令计数 |
| `pubsub_commands` / `pubsub_published` | u64 | PubSub 命令计数 / `PUBLISH` 发布次数 |
| `cluster_admin_commands` | u64 | `CLUSTER` 管理命令计数 |
| `eval_cache_hits` / `eval_cache_misses` | u64 | Lua 字节码缓存命中 / 未命中次数 |
| `block_cache_hits` / `block_cache_misses` | u64 | `DataDB` `BlockCache` 总命中 / 总未命中次数 |
| `cross_slot_rejects` | u64 | 集群模式下因跨 Slot 被拒绝的请求数 |
| `redirect_moved` / `redirect_ask` | u64 | 返回 `MOVED` / `ASK` 重定向的次数 |

---

## 5. Latency

按 6 类操作汇总服务端执行耗时直方图 (微秒 `us`).

```text
# Latency
cmd_latency_read:count=2277720,avg_us=29,p50_us=16,p95_us=256,p99_us=256,max_us=33809
cmd_latency_write:count=2689659,avg_us=63,p50_us=64,p95_us=256,p99_us=1000,max_us=67910
cmd_latency_script:count=182433,avg_us=7510,p50_us=4000,p95_us=250000,p99_us=250000,max_us=80844
```

- 操作类型 `<op>` 包括: `read`, `write`, `script`, `atom_exec`, `pubsub`, `cluster_admin`.
- 每行固定包含 `count`, `avg_us`, `p50_us`, `p95_us`, `p99_us`, `max_us` (对标 Redis `Commandstats` + `Latencystats`, 直接以分位形式输出).

---

## 6. Storage

记录底层 `AiDb` 存储引擎的缓存使用量, 内存账本, Bloom 过滤, WAL/Flush/Compaction 流量, Write Stall 与底层存储操作耗时 (对标 Kvrocks `RocksDB` 分段).

```text
# Storage
block_cache_high_pri_hits:470
block_cache_high_pri_misses:518
block_cache_data_hits:6692869
block_cache_data_misses:803331
block_cache_evictions:202742
block_cache_usage_bytes:268435456
write_buffer_manager_used_bytes:33554432
table_cache_hits:262
table_cache_misses:157
table_cache_entries:48
bloom_useful:24749219
bloom_false_positive:255629
logical_write_bytes:1882303630
wal_written_bytes:1882303630
flush_written_bytes:1651751268
compaction_read_bytes:1922787958
compaction_written_bytes:566657015
tombstone_compactions:12
periodic_compactions:0
trivial_moves:0
write_stall_delayed_bytes:0
write_stall_no_slowdown_rejects:0
recovery_wal_replay_duration_us:0
recovery_wal_replayed_bytes:0
recovery_manifest_duration_us:0
```

### 6.1 缓存, 内存账本与过滤

| 字段 | 类型 | 含义 |
| :--- | :--- | :--- |
| `block_cache_high_pri_hits` / `_misses` | u64 | 高优先级缓存 (Index/Filter) 命中 / 未命中 |
| `block_cache_data_hits` / `_misses` | u64 | 数据块缓存命中 / 未命中 |
| `block_cache_evictions` | u64 | `BlockCache` 淘汰块次数 |
| `block_cache_usage_bytes` | usize (bytes) | `BlockCache` 当前账面已占用字节 |
| `write_buffer_manager_used_bytes` | usize (bytes) | `WriteBufferManager` 当前活跃 + 冻结 MemTable 账面字节 |
| `table_cache_hits` / `_misses` | u64 | `TableCache` SSTable 句柄命中 / 未命中 |
| `table_cache_entries` | usize | `TableCache` 当前常驻 SSTable 句柄数 |
| `bloom_useful` / `bloom_false_positive` | u64 | Bloom 过滤成功跳过次数 / 假阳性次数 |

### 6.2 写入, 压实与恢复统计

| 字段 | 类型 | 含义 |
| :--- | :--- | :--- |
| `logical_write_bytes` / `wal_written_bytes` | u64 (bytes) | 逻辑写入字节 / WAL 实际写入字节 |
| `flush_written_bytes` | u64 (bytes) | MemTable Flush 写入 SSTable 字节 |
| `compaction_read_bytes` / `compaction_written_bytes` | u64 (bytes) | Compaction 读取 / 写入字节 |
| `tombstone_compactions` / `periodic_compactions` / `trivial_moves` | u64 | 墓碑压实 / 周期压实 / 零拷贝层级迁移次数 |
| `write_stall_delayed_bytes` / `write_stall_no_slowdown_rejects` | u64 | 写停顿延迟字节 / `no_slowdown` 拒绝次数 |
| `recovery_wal_replay_duration_us` / `recovery_wal_replayed_bytes` / `recovery_manifest_duration_us` | u64 | 启动恢复时 WAL 回放耗时, 字节与 Manifest 加载耗时 |

### 6.3 写停顿与底层存储操作明细

- `write_stall_<kind>`: 按原因 (`memtable`, `l0_files`, `pending_compaction_bytes`, `write_buffer_manager`) 输出 `count`, `avg_us`, `p99_us`, `max_us`.
- `db_op_<op>`: 按 `AiDb` 底层操作 (`get`, `multi_get`, `key_exists`, `put`, `delete`, `delete_range`, `merge`, `write_batch`, `snapshot`) 输出 `count`, `avg_us`, `p50_us`, `p99_us`, `max_us`.

---

## 7. Cluster

```text
# Cluster
cluster_enabled:0
```

| 字段 | 类型 | 含义 | 与 Kvrocks 2.17.0 / Redis 8.8.4 差异 |
| :--- | :--- | :--- | :--- |
| `cluster_enabled` | u8 (`0` or `1`) | `1` 表示集群模式已启用, `0` 表示单机模式 | 一致 |

---

## 8. Keyspace

```text
# Keyspace
db0:keys=0
```

| 字段 | 类型 | 含义 | 与 Kvrocks 2.17.0 / Redis 8.8.4 差异 |
| :--- | :--- | :--- | :--- |
| `db0` | string | 当前固定输出 `keys=0` 占位, 不实时扫描全库键数 | Redis 实时精确统计; Kvrocks 需定期/手动 `DBSIZE` 扫描估算 |
