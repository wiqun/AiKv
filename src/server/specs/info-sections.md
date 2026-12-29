# server: `INFO` 输出分段与逐字段参考手册

> 对齐 Redis `8.12.0` 与 Apache Kvrocks `2.17.0` 编写, 引擎底层指标收敛于 `# AiDb`.
> `INFO [section ...]` 支持按分段名过滤 (大小写不敏感), 分段间以 `\r\n\r\n` 空行分隔; 无参数或 `default` 返回 11 个核心分段 (含 `# AiDb`, 省略 `Commandstats` 与 `Latencystats`); `all` / `everything` 返回全量 13 分段; 未识别分段将被忽略. 对应白盒与黑盒验收见 [info-sections-test.md](./info-sections-test.md).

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

## 分段总览

| 分段 | `default` | `all` | 核心职责 |
| :--- | :---: | :---: | :--- |
| `server` | ✓ | ✓ | 版本, Git SHA, 运行模式, OS, PID, 运行时长 |
| `clients` | ✓ | ✓ | 活跃连接数, `maxclients`, PubSub 连接数 |
| `memory` | ✓ | ✓ | Linux `/proc` 进程 RSS / 峰值内存, Lua 内存与系统总内存 |
| `persistence` | ✓ | ✓ | `SAVE`/`BGSAVE` 真实状态与 `sync_wal` 配置 |
| `stats` | ✓ | ✓ | 累计连接/命令数, 200ms 滑动窗口 OPS/带宽, 命中率与集群计数 |
| `replication` | ✓ | ✓ | Redis 主从兼容占位段 (MultiRaft 状态见 `cluster`) |
| `cpu` | ✓ | ✓ | Linux `/proc/self/stat` 进程用户态与内核态 CPU 累计耗时 |
| `commandstats` | ✗ | ✓ | 按命令累计调用次数, 总耗时, 平均耗时与失败次数 |
| `latencystats` | ✗ | ✓ | 按命令累计 P50/P95/P99/P99.9/Max 微秒延迟快照 |
| `errorstats` | ✓ | ✓ | 按 13 类 RESP 错误前缀统计 `count > 0` 的错误次数 |
| `cluster` | ✓ | ✓ | 集群开关, 节点 ID, `route_version`, `MetaRaft` 与 Group 分布 |
| `keyspace` | ✓ | ✓ | 最近一次 `DBSIZE` 扫描缓存 (`db0`), `sequence` 与 SST 总量 |
| `aidb` | ✓ | ✓ | `AiDb` 缓存, MemTable, 写放大, Stall, CF 层级与 `NodeSharedWal` |

---

## 1. `# Server`

```text
# Server
aikv_version:2.0.0-rc.1
redis_version:8.12.0
aidb_version:2.0.0-rc.1
aikv_git_sha1:abc1234
redis_mode:standalone
aikv_mode:standalone
bitfield_mode:msb
os:Linux 6.6.87 x86_64
arch_bits:64
multiplexing_api:epoll
process_id:12039
run_id:9f8e7d6c...
tcp_port:6379
server_time_usec:1796691220123456
uptime_in_seconds:3600
uptime_in_days:0
executable:/usr/local/bin/aikv
config_file:/etc/aikv/aikv.toml
```

| 字段名 | 类型/单位 | 精确语义与计算口径 | 备注 |
| :--- | :--- | :--- | :--- |
| `aikv_version` | string | `AiKv` 编译期 Crate 版本 (`CARGO_PKG_VERSION`) | — |
| `redis_version` | string | 兼容声明版本, 固定 `8.12.0` | Redis 生态探针兼容 |
| `aidb_version` | string | 底层 `aidb::VERSION` | — |
| `aikv_git_sha1` | string | 构建期注入的 Git 提交哈希 (`AIKV_GIT_SHA1`) | — |
| `redis_mode` / `aikv_mode` | enum | `standalone` 或 `cluster` | 取决于集群配置与后端 |
| `bitfield_mode` | enum | `msb` 或 `lsb` | — |
| `os` / `arch_bits` | string / int | 操作系统内核信息与指针位宽 (`64`) | — |
| `multiplexing_api` | string | 事件多路复用器名称 (`epoll` / `kqueue`) | — |
| `process_id` / `run_id` | int / hex | 当前进程 PID 与启动生成的随机 `run_id` | — |
| `tcp_port` | int | 服务端 RESP 监听端口 | — |
| `server_time_usec` | int (us) | 当前系统 Unix 微秒时间戳 | — |
| `uptime_in_seconds` / `uptime_in_days` | int (s / d) | 进程启动以来的运行时长 | — |
| `executable` / `config_file` | path | 可执行文件路径与配置文件路径 | — |

---

## 2. `# Clients`

```text
# Clients
connected_clients:12
maxclients:10000
blocked_clients:0
pubsub_clients:2
```

| 字段名 | 类型/单位 | 精确语义与计算口径 | 备注 |
| :--- | :--- | :--- | :--- |
| `connected_clients` | gauge | 当前活跃 RESP 客户端连接数 (`ServerMetrics::active_connections`) | 实时准确 |
| `maxclients` | int | 配置允许的最大并发客户端数 (`server.max_clients`) | — |
| `blocked_clients` | int | 固定输出 `0` | **Redis 兼容占位** |
| `pubsub_clients` | gauge | 当前处于 Pub/Sub 订阅态的客户端数 (`PubSubHub`) | 实时准确 |

---

## 3. `# Memory`

> 在 `#![forbid(unsafe_code)]` 下基于 `/proc/self/status` (`VmRSS`), `/proc/meminfo` (`MemTotal`), `/sys/fs/cgroup` 当前值与 `ScriptRuntime` 采集, 不伪造逻辑 `used_memory` 与碎片率.

| 字段名 | 类型/单位 | 精确语义与计算口径 | 备注 |
| :--- | :--- | :--- | :--- |
| `used_memory_rss` / `*_human` | gauge (bytes) | 进程物理常驻内存 (`VmRSS`) | `/proc/self/status` |
| `used_memory_peak` / `*_human` | gauge (bytes) | 运行期进程 RSS 历史峰值 (`VmHWM` 与进程内峰值取大) | — |
| `used_memory_startup` | int (bytes) | 服务启动完成时刻记录的初始 RSS | — |
| `used_memory_lua` / `*_human` | gauge (bytes) | Lua VM 沙箱当前占用内存 (`ScriptRuntime::used_memory_bytes`) | — |
| `used_memory_cgroup` / `*_human` | gauge (bytes) | 当前 cgroup 内存用量 (`memory.current` / cgroup v1 `memory.usage_in_bytes`, 不可读时为 `0`) | — |
| `number_of_cached_scripts` | gauge | 当前缓存的 Lua 脚本数量 | — |
| `total_system_memory` / `*_human` | int (bytes) | 宿主机物理内存总量 (`MemTotal`) | `/proc/meminfo` |
| `mem_allocator` | string | 当前内存分配器名称 | — |

---

## 4. `# Persistence`

| 字段名 | 类型/单位 | 精确语义与计算口径 | 备注 |
| :--- | :--- | :--- | :--- |
| `loading` | int | 固定输出 `0` | **Redis 兼容占位** |
| `bgsave_in_progress` | gauge (`0/1`) | 当前是否有 `BGSAVE` 后台任务正在执行 | 真实状态 |
| `last_bgsave_time` | int (s) | 最近一次 `SAVE`/`BGSAVE` 完成的 Unix 秒时间戳 | — |
| `last_bgsave_status` | enum | `ok` 或 `err` | — |
| `last_bgsave_time_sec` | int (s) | 最近一次持久化耗时 (秒) | — |
| `sync_wal` | int (`0/1`) | `storage.sync_wal` 配置开关 | — |

---

## 5. `# Stats`

| 字段名 | 类型/单位 | 精确语义与计算口径 | 备注 |
| :--- | :--- | :--- | :--- |
| `total_connections_received` | counter | 累计接收连接总数 | — |
| `rejected_connections` | counter | 因达到 `maxclients` 拒绝的连接总数 | — |
| `total_commands_processed` | counter | 累计处理的命令总数 | — |
| `instantaneous_ops_per_sec` | gauge (ops/s) | 200ms 16 槽滑动窗口估算的瞬时 OPS | — |
| `total_net_input_bytes` / `output_bytes` | counter (bytes) | RESP 读入与写出字节累计总量 | — |
| `instantaneous_input_kbps` / `output_kbps` | gauge (KiB/s) | 200ms 16 槽滑动窗口估算的瞬时网络速率 | — |
| `keyspace_hits` / `keyspace_misses` | counter | 点查命中与未命中次数 | 含类型检查命中 |
| `pubsub_channels` / `pubsub_patterns` | gauge | 活跃订阅频道数与模式订阅数 | — |
| `pubsub_published` | counter | 累计发布的消息总数 | — |
| `total_error_replies` | counter | 累计返回的 RESP 错误响应总数 | — |
| `eval_cache_hits` / `eval_cache_misses` | counter | **`EVALSHA`/`EVALSHA_RO`** 脚本缓存命中与 `NOSCRIPT` 未命中次数 | 不含 `EVAL` |
| `script_key_warnings` / `script_key_rejects` | counter | `ScriptConfig::key_validation` 为 `warn` 时的未声明 key 告警次数与 `reject` 时的 fatal 拒绝次数 | — |
| `cross_slot_rejects` | counter | 集群跨槽请求被拒绝次数 (`CROSSSLOT`) | — |
| `redirect_moved` / `redirect_ask` | counter | 集群返回的 `MOVED` 与 `ASK` 重定向次数 | — |

---

## 6. `# Replication`

| 字段名 | 类型/单位 | 精确语义与计算口径 | 备注 |
| :--- | :--- | :--- | :--- |
| `role` | string | 固定输出 `master` | **Redis 兼容占位** (集群复制在 `Cluster` 段) |
| `connected_slaves` | int | 固定输出 `0` | **Redis 兼容占位** |

---

## 7. `# CPU`

| 字段名 | 类型/单位 | 精确语义与计算口径 | 备注 |
| :--- | :--- | :--- | :--- |
| `used_cpu_sys` / `used_cpu_user` | counter (s) | 进程内核态与用户态累计 CPU 秒数 | `/proc/self/stat` |
| `used_cpu_sys_children` / `user_children` | counter (s) | 子进程内核态与用户态累计 CPU 秒数 | `/proc/self/stat` |

---

## 8. `# Commandstats` (仅 `INFO all` / `INFO commandstats`)

仅输出 `calls > 0` 的命令, 格式: `cmdstat_<cmd>:calls=<N>,usec=<SUM>,usec_per_call=<AVG>,failed_calls=<F>`.
- `calls`: 累计调用次数; `usec`: 累计微秒耗时; `usec_per_call`: 平均微秒耗时; `failed_calls`: 失败调用次数.

---

## 9. `# Latencystats` (仅 `INFO all` / `INFO latencystats`)

仅输出 `calls > 0` 的命令, 格式: `latency_percentiles_usec_<cmd>:p50=...,p95=...,p99=...,p99.9=...,max=...`.
- **口径说明**: 基于进程启动以来累计 `AtomicHistogram` 估算的分位数 (单位 us). 若需观测最近 1 分钟滑动窗口尾延迟, 请使用 `/metrics` 中的 Histogram 桶配合 `histogram_quantile`.

---

## 10. `# Errorstats`

按 13 类 RESP 错误前缀 (`ERR`, `WRONGTYPE`, `CROSSSLOT`, `MOVED`, `ASK`, `TRYAGAIN`, `CLUSTERDOWN`, `NOSCRIPT`, `BUSYKEY`, `NOAUTH`, `READONLY`, `WRONGPASS`, `NOPROTO`) 输出 `count > 0` 的错误计数: `errorstat_<CODE>:count=<N>`.

---

## 11. `# Cluster`

| 字段名 | 类型/单位 | 精确语义与计算口径 | 备注 |
| :--- | :--- | :--- | :--- |
| `cluster_enabled` | int (`0/1`) | 是否启用集群模式 | 单机仅输出此项 |
| `cluster_node_id` | int | 当前节点 `NodeId` | 以下仅集群输出 |
| `route_version` | int | 当前路由表版本号 | 集群收敛标志 |
| `meta_raft_role` | enum | `Leader` / `Follower` / `Candidate` 等 | — |
| `raft_groups_total` / `leader_groups` / `follower_groups` | gauge | 当前节点承载的 MultiRaft DataGroup 总数及角色分布 | — |
| `raft_migration_active` / `raft_pending_membership_changes` | gauge | 是否存在活跃槽迁移及待处理成员变更数 | — |
| `raft_batcher_flushes` / `raft_batcher_entries` | counter | 跨组 `MultiRaftBatch` 累计发送帧数与批内消息总数 | — |

---

## 12. `# Keyspace`

| 字段名 | 类型/单位 | 精确语义与计算口径 | 备注 |
| :--- | :--- | :--- | :--- |
| `last_dbsize_scan_timestamp` | int (s) | 最近一次 `DBSIZE` 全库扫描时间戳 | 未扫描过为 `0` |
| `db0` | kv | `keys=<N>,expires=<E>,avg_ttl=<MS>` | 严格缓存最近一次 `DBSIZE` 扫描 |
| `sequence` | int | `AiDb` 最新已提交 `committed_seq` | 实时准确 |
| `used_db_size` | gauge (bytes) | 全库所有 CF 的 SST 文件总字节数 | 实时准确 |

---

## 13. `# AiDb`

```text
# AiDb
block_cache_usage_bytes:33933264
block_cache_hits:14274
block_cache_misses:9988
...
estimate_keys[subkey]:2200
num_files_at_level[subkey]:[0,4,0,0,0,0,0]
sst_bytes[subkey]:165107091
estimate_pending_compaction_bytes[subkey]:0
write_stall_memtable:count=0,avg_us=0,p99_us=0,max_us=0
db_op_put:count=2600,avg_us=38,p50_us=64,p99_us=256,max_us=1024
```

### 13.1 缓存与过滤器

| 字段名 | 类型/单位 | 精确语义与计算口径 | 备注 |
| :--- | :--- | :--- | :--- |
| `block_cache_usage_bytes` | gauge (bytes) | `BlockCache` 当前已占用内存字节数 | — |
| `block_cache_hits` | counter | `BlockCache` 累计命中总次数 | 恒等于 `high_pri_hits + data_hits` |
| `block_cache_misses` | counter | `BlockCache` 累计未命中总次数 | 恒等于 `high_pri_misses + data_misses` |
| `block_cache_high_pri_hits` | counter | `Index` / `Filter` 等高优先级块命中次数 | — |
| `block_cache_high_pri_misses` | counter | `Index` / `Filter` 等高优先级块未命中次数 | — |
| `block_cache_data_hits` | counter | `Data` 数据块命中次数 | — |
| `block_cache_data_misses` | counter | `Data` 数据块未命中次数 | — |
| `block_cache_evictions` | counter | `BlockCache` 累计淘汰条目次数 | — |
| `table_cache_hits` | counter | `TableCache` SST Reader 缓存命中次数 | — |
| `table_cache_misses` | counter | `TableCache` SST Reader 缓存未命中次数 | — |
| `table_cache_entries` | gauge | `TableCache` 当前缓存的 SST Reader 数量 | — |
| `hot_cache_bytes` | gauge (bytes) | 语义层热键缓存当前占用字节数 (`0` 表示禁用或空) | 纳入 `2C/2G` 内存账本 |
| `hot_cache_entries` | gauge | 语义层热键缓存当前条目数 | — |
| `hot_cache_hits` / `hot_cache_misses` | counter | 点查与批量点查的热键缓存命中与未命中次数 | — |
| `hot_cache_evictions` / `hot_cache_invalidations` | counter | 容量淘汰条目数与提交后失效移除条目数 | — |
| `hot_cache_skipped_large` / `hot_cache_skipped_epoch` / `hot_cache_skipped_admission` | counter | 超过条目阈值跳过次数/并发失效导致的回填拒绝次数与二次命中/频率准入拒绝次数 | — |
| `io_backend` / `io_effective_backend` | string | 配置的 I/O 后端 (`posix`/`direct`/`io_uring`) 与实际生效后端 (`posix`/`direct`/`io_uring`/`direct_sync`) | `io_uring` 不可用时降级 `direct_sync` |
| `io_queue_depth` | gauge | `io_uring` 队列深度配置 | — |
| `io_batch_read_calls` / `io_batch_read_requests` / `io_batch_read_max_spans` | counter / counter / gauge | 适配器批量读调用次数, 总请求跨度数与最大单批跨度数 | 仅非 `posix` 后端累计 |
| `io_direct_open_successes` / `io_direct_open_fallbacks` / `io_direct_read_fallbacks` | counter | `O_DIRECT` 打开成功数, 打开降级数, 读阶段降级数 | 用于诊断 overlayfs/不支持 Direct I/O 环境 |
| `io_uring_fallbacks` / `io_uring_batches` / `io_uring_requests` | counter | `io_uring` 初始化或执行降级次数, 批量提交批次数与请求跨度数 | 未启用或降级时为 0/累计降级 |
| `io_read_requested_bytes` / `io_read_aligned_bytes` / `io_read_amplification` | counter / counter / float | Direct I/O 请求字节数, 对齐读取字节数与放大比 (`aligned / requested`, 无请求为 `0.000`) | 用于评估 4 KiB 块跨扇区放大 |
| `bloom_useful` | counter | Bloom Filter 成功过滤掉不存在键的点查次数 | — |
| `bloom_false_positive` | counter | Bloom Filter 假阳性 (穿透到磁盘但实际不存在) 次数 | — |

### 13.2 MemTable 与后台任务

| 字段名 | 类型/单位 | 精确语义与计算口径 | 备注 |
| :--- | :--- | :--- | :--- |
| `write_buffer_manager_used_bytes` | gauge (bytes) | `WriteBufferManager` 统计的全局写缓冲内存占用 | — |
| `all_mem_tables` | gauge (bytes) | 所有 CF 的活跃 + 不可变 MemTable 内存总和 | 恒 `>= cur_mem_tables` |
| `cur_mem_tables` | gauge (bytes) | 所有 CF 的活跃 MemTable 内存总和 | — |
| `num_immutable_tables` | gauge | 等待 Flush 的不可变 MemTable 总个数 | — |
| `snapshots` | gauge | 当前活跃未释放的只读快照数量 | 持续非零需排查快照泄漏 |
| `num_running_flushes` | gauge | 当前正在后台运行的 Flush 任务并发数 | — |
| `num_running_compactions` | gauge | 当前正在后台运行的 Compaction 任务并发数 | — |
| `flush_count` | counter | 累计完成的 Flush 任务总次数 | — |
| `compaction_count` | counter | 累计完成的 Compaction 任务总次数 | — |
| `num_background_errors` | gauge (`0/1`) | 后台 Flush / Compaction 是否发生致命错误 | `0` 正常, `1` 异常 |

### 13.3 写放大, 压实与恢复

| 字段名 | 类型/单位 | 精确语义与计算口径 | 备注 |
| :--- | :--- | :--- | :--- |
| `logical_write_bytes` | counter (bytes) | 业务写入引擎的逻辑键值总字节数 | 计算写放大分母 |
| `wal_written_bytes` | counter (bytes) | WAL 顺序写入总字节数 | 开启 WAL 时 `>= logical_write_bytes` |
| `wal_bytes` | gauge (bytes) | 当前存活 WAL 文件总字节数 (含活跃与归档 WAL) | `use_wal = false` 时为 `0` |
| `wal_files` | gauge | 当前存活 WAL 文件个数 (含活跃与归档 WAL) | `use_wal = false` 时为 `0` |
| `flush_written_bytes` | counter (bytes) | MemTable Flush 写入 L0 SST 的总字节数 | — |
| `compaction_read_bytes` | counter (bytes) | Compaction 阶段从 SST 读取的总字节数 | — |
| `compaction_written_bytes` | counter (bytes) | Compaction 阶段写出新 SST 的总字节数 | — |
| `tombstone_compactions` | counter | 因删除墓碑比例触发的 Compaction 次数 | — |
| `periodic_compactions` | counter | 因周期性 TTL/过期策略触发的 Compaction 次数 | — |
| `trivial_moves` | counter | 零重写直接提升 SST 层级的 Trivial Move 次数 | — |
| `write_stall_delayed_bytes` | counter (bytes) | Write Stall 令牌桶限速期间延迟写入的字节数 | — |
| `write_stall_no_slowdown_rejects` | counter | 开启 `no_slowdown` 时因背压被直接拒绝的写入次数 | — |
| `recovery_wal_replay_duration_us` | gauge (us) | 实例启动时 WAL 回放恢复耗时 | 启动期一次性指标 |
| `recovery_wal_replayed_bytes` | gauge (bytes) | 实例启动时 WAL 回放的总字节数 | 启动期一次性指标 |
| `recovery_manifest_duration_us` | gauge (us) | 实例启动时 MANIFEST 加载耗时 | 启动期一次性指标 |

### 13.4 ColumnFamily 级明细 (`default`, `subkey`, `raft_meta`)

| 字段名 | 类型/单位 | 精确语义与计算口径 | 备注 |
| :--- | :--- | :--- | :--- |
| `estimate_keys[<cf>]` | gauge | 估算的存活键数 (Active + Imm MemTable + SST `entries - deletions`) | 瞬时估算值 |
| `num_files_at_level[<cf>]` | array | 各层级 (`L0`..`L6`) SST 文件数数组, 如 `[0,4,0,0,0,0,0]` | — |
| `sst_bytes[<cf>]` | gauge (bytes) | 该 CF 所有 SST 文件占用的总字节数 | — |
| `estimate_pending_compaction_bytes[<cf>]` | gauge (bytes) | 该 CF 估算的待压实字节数 | 持续增长说明压实跟不上写入 |

### 13.5 Write Stall 与底层 `DbOp` 耗时明细

- **Write Stall 明细** (格式 `count=<N>,avg_us=<AVG>,p99_us=<P99>,max_us=<MAX>`):
  - `write_stall_memtable`: MemTable 数量达到上限触发的写停顿
  - `write_stall_l0_files`: L0 SST 文件数达到上限触发的写停顿
  - `write_stall_pending_compaction_bytes`: 待压实字节达到上限触发的写停顿
  - `write_stall_write_buffer_manager`: 全局 `WriteBufferManager` 达到上限触发的写停顿
- **底层 `DbOp` 明细** (格式 `count=<N>,avg_us=<AVG>,p50_us=<P50>,p99_us=<P99>,max_us=<MAX>`):
  - `db_op_get`: 单键点查 (`DB::get`)
  - `db_op_multi_get`: 批量点查 (`DB::multi_get`)
  - `db_op_key_exists`: 键存在性探测 (`DB::key_exists`)
  - `db_op_put`: 单键写入 (`DB::put`)
  - `db_op_delete`: 单键删除 (`DB::delete`)
  - `db_op_delete_range`: 范围墓碑删除 (`DB::delete_range`)
  - `db_op_merge`: Merge 算子写入 (`DB::merge`)
  - `db_op_write_batch`: 原子写批 (`DB::write`)
  - `db_op_snapshot`: 创建只读快照 (`DB::snapshot`)
  - `db_op_iter`: 创建范围迭代器 (`DB::iter` / `DB::iter_cf`)

### 13.6 共识日志 (`NodeSharedWal`) 明细 (仅集群模式输出)

| 字段名 | 类型/单位 | 精确语义与计算口径 | 备注 |
| :--- | :--- | :--- | :--- |
| `raft_log_sst_bytes` | gauge (bytes) | 兼容保留字段 (顺序 WAL 模式下恒为 `0`) | — |
| `raft_log_mem_tables` | gauge (bytes) | 兼容保留字段 (顺序 WAL 模式下恒为 `0`) | — |
| `raft_log_num_files_at_level` | array | 兼容保留字段 (顺序 WAL 模式下为空/全零) | — |
| `raft_log_block_cache_usage` | gauge (bytes) | 兼容保留字段 (顺序 WAL 模式下恒为 `0`) | — |
| `raft_log_write_buffer_used_bytes` | gauge (bytes) | 兼容保留字段 (顺序 WAL 模式下恒为 `0`) | — |
| `raft_log_wal_written_bytes` | counter (bytes) | `NodeSharedWal` 累计写入字节数 | — |
| `raft_log_wal_bytes` | gauge (bytes) | `NodeSharedWal` 当前存活段总字节数 | — |
| `raft_log_wal_files` | gauge | `NodeSharedWal` 当前存活段文件个数 | — |
| `raft_log_write_stall_count` | counter | 兼容保留字段 (顺序 WAL 模式下恒为 `0`) | — |
| `raft_durable_flush_batches` / `raft_durable_flush_failures` | counter | 持久化应用屏障批量刷盘次数与失败次数 | 无 WAL 实验模式有效 |
| `raft_durable_pending_purges` / `raft_durable_applied_lag_max` | gauge | 屏障待回收日志组数与最大已应用未持久化位点差 | — |
| `raft_sync_log` / `raft_log_async_sync_interval_ms` | gauge | 当前 `raft_sync_log` 开关 (`0/1`) 与后台定时 `sync_wal` 毫秒间隔 | `0` 表示禁用定时刷盘 |
| `raft_log_meta_forced_syncs` / `raft_log_unsynced_append_batches` | counter | `META_GROUP_ID` 强制同步刷盘批次数与数据面非同步追加批次数 | `raft_sync_log=false` 时校验控制面隔离 |
| `raft_log_async_sync_count` / `raft_log_async_sync_failures` | counter | 后台定时与停机 `sync_wal` 成功次数与失败次数 | 失败增量 `> 0` 告警 |
