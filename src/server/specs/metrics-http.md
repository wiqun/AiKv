# server: HTTP `/metrics` 与慢日志 JSON 观测规约

> 定义 `AiKv` 进程内只读 HTTP `/metrics` (Prometheus/OpenMetrics 文本格式), `/healthz` 健康检查端点与 `SlowLog` 结构化 JSON 输出契约, 对应测试见 [metrics-http-test.md](./metrics-http-test.md).

```mermaid
flowchart LR
    HTTP["GET /metrics 或 /healthz"] --> Handler["metrics_http 轻量异步响应层"]
    Handler -->|"GET /healthz"| OK["200 OK ok"]
    Handler -->|"GET /metrics"| Snap["无锁读取 ServerMetrics + DataDB + /proc"]
    Snap --> Render["渲染 aikv_* 与 aidb_* Prometheus 文本"]
    Slow["SlowLog::maybe_record"] -->|"命中阈值"| Stderr["stderr 输出 aikv_slowlog JSON 行"]
```

---

## 1. 端点与配置边界

- **启用方式**: 通过 `server.metrics_bind` 或 CLI `--metrics-bind <ADDR>` 启用 (默认 `None` 关闭).
- **路由行为**:
  - `GET /metrics`: 返回 `200 OK`, `Content-Type: text/plain; version=0.0.4; charset=utf-8`.
  - `GET /healthz`: 返回 `200 OK`, 响应体 `ok\n`.
  - 其他路径或方法: 返回 `404 Not Found`.
- **反压隔离**: 仅在收到抓包请求时按需格式化只读快照, 不引入外部遥测 SDK, 对命令热路径零阻塞.

---

## 2. Histogram 桶边界与查询口径

`aikv_cmd_duration_us`, `aidb_db_op_duration_us`, `aidb_write_stall_duration_us` 均基于 `aidb::common::statistics::HISTOGRAM_BOUNDS_US` 导出标准 Prometheus `histogram` (`*_bucket`, `*_sum`, `*_count`):
- 15 个指数上界 (单位 us): `1`, `4`, `16`, `64`, `256`, `1000`, `4000`, `16000`, `64000`, `250000`, `1000000`, `4000000`, `16000000`, `64000000`, `256000000`, 外加 `+Inf`.
- 命令侧仅导出 `calls > 0` 的 `cmd`, 控制时间线基数.
- 推荐 1 分钟滑动窗口 P99 查询: `histogram_quantile(0.99, sum by (container_name, cmd, le) (rate(aikv_cmd_duration_us_bucket[1m])))`.

---

## 3. 全量指标参考字典

### 3.1 服务, 连接, 流量与命令 (`aikv_*`)

| 指标名 | TYPE | 标签 | 单位/语义 | 对应 `INFO` 字段 |
| :--- | :--- | :--- | :--- | :--- |
| `aikv_uptime_seconds` | gauge | — | 秒, 进程运行时长 | `uptime_in_seconds` |
| `aikv_cluster_enabled` | gauge | — | `0/1`, 是否启用集群 | `cluster_enabled` |
| `aikv_process_cpu_seconds_total` | counter | `mode="sys\|user"` | 秒, 进程 CPU 累计耗时 | `used_cpu_{sys,user}` |
| `aikv_connected_clients` | gauge | — | 当前活跃客户端连接数 | `connected_clients` |
| `aikv_connections_received_total` | counter | — | 累计接收连接数 | `total_connections_received` |
| `aikv_connections_rejected_total` | counter | — | 累计拒绝连接数 | `rejected_connections` |
| `aikv_memory_rss_bytes` | gauge | — | bytes, 进程 RSS | `used_memory_rss` |
| `aikv_cgroup_memory_bytes` | gauge | — | bytes, 当前 cgroup 内存用量 | `used_memory_cgroup` |
| `aikv_memory_lua_bytes` | gauge | — | bytes, Lua VM 内存 | `used_memory_lua` |
| `aikv_cached_scripts` | gauge | — | 当前缓存 Lua 脚本数 | `number_of_cached_scripts` |
| `aikv_commands_processed_total` | counter | — | 累计执行命令总数 | `total_commands_processed` |
| `aikv_instantaneous_ops_per_sec` | gauge | — | ops/s, 200ms 窗口 OPS | `instantaneous_ops_per_sec` |
| `aikv_net_input_bytes_total` | counter | — | bytes, RESP 读入总字节 | `total_net_input_bytes` |
| `aikv_net_output_bytes_total` | counter | — | bytes, RESP 写出总字节 | `total_net_output_bytes` |
| `aikv_keyspace_hits_total` / `misses_total` | counter | — | 点查命中与未命中次数 | `keyspace_{hits,misses}` |
| `aikv_eval_cache_hits_total` / `misses_total` | counter | — | `EVALSHA` 命中与 `NOSCRIPT` 次数 | `eval_cache_{hits,misses}` |
| `aikv_script_key_warnings_total` / `rejects_total` | counter | — | Lua 未声明 key 灰度告警与严格拒绝次数 | `script_key_{warnings,rejects}` |
| `aikv_redirect_total` | counter | `type="moved\|ask"` | 集群重定向次数 | `redirect_{moved,ask}` |
| `aikv_cross_slot_rejects_total` | counter | — | 跨槽拒绝次数 | `cross_slot_rejects` |
| `aikv_slowlog_entries` | gauge | — | SlowLog 环形缓冲当前条数 | — |
| `aikv_jemalloc_{allocated,active,resident,mapped,retained,metadata}_bytes` | gauge | — | jemalloc 分配/活跃/常驻/映射/保留/元数据字节数 | — |
| `aikv_cmd_calls_total` / `failed_calls_total` | counter | `cmd` | 按命令调用与失败次数 | `cmdstat_<cmd>` |
| `aikv_cmd_duration_us` | histogram | `cmd` | us, 按命令耗时分布 | — |
| `aikv_error_replies_total` | counter | `kind` | 按 13 类 RESP 错误前缀计数 | `errorstat_<CODE>` |

### 3.2 `AiDb` 存储引擎 (`aidb_*`)

| 指标名 | TYPE | 标签 | 单位/语义 |
| :--- | :--- | :--- | :--- |
| `aidb_logical_write_bytes_total` | counter | — | bytes, 逻辑写入字节 |
| `aidb_wal_written_bytes_total` | counter | — | bytes, WAL 写入字节 |
| `aidb_wal_bytes` | gauge | — | bytes, 当前存活 WAL 总字节数 |
| `aidb_wal_files` | gauge | — | 当前存活 WAL 文件个数 |
| `aidb_flush_written_bytes_total` | counter | — | bytes, Flush 落盘字节 |
| `aidb_compaction_{written,read}_bytes_total` | counter | — | bytes, Compaction 读写字节 |
| `aidb_block_cache_usage_bytes` | gauge | — | bytes, BlockCache 当前占用 |
| `aidb_block_cache_{hits,misses,evictions}_total` | counter | — | BlockCache 总命中, 未命中与淘汰 |
| `aidb_block_cache_{high_pri,data}_{hits,misses}_total` | counter | — | Index/Filter (`high_pri`) 与 Data 块命中统计 |
| `aidb_table_cache_{hits,misses}_total` | counter | — | TableCache 命中与未命中 |
| `aidb_table_cache_entries` | gauge | — | TableCache 当前缓存 SST Reader 数 |
| `aidb_bloom_{useful,false_positive}_total` | counter | — | Bloom Filter 有效过滤与假阳性次数 |
| `aidb_write_buffer_manager_used_bytes` | gauge | — | bytes, WriteBufferManager 已用字节 |
| `aidb_memtable_bytes` | gauge | `kind="all\|active"` | bytes, 全部/活跃 MemTable 字节 |
| `aidb_immutable_memtables` | gauge | — | 等待 Flush 的 Immutable MemTable 个数 |
| `aidb_running_{flushes,compactions}` | gauge | — | 当前并发运行中的 Flush/Compaction 任务数 |
| `aidb_{flushes,compactions}_total` | counter | — | 累计完成的 Flush/Compaction 次数 |
| `aidb_{tombstone_compactions,periodic_compactions,trivial_moves}_total` | counter | — | 墓碑压实, 周期压实与零拷贝升级次数 |
| `aidb_background_errors` / `aidb_snapshots` | gauge | — | 后台致命错误 (`0/1`) 与活跃 Snapshot 数 |
| `aidb_write_stall_count_total` / `duration_us` | counter / histogram | `kind` | 4 类写停顿次数与耗时分布 |
| `aidb_write_stall_delayed_bytes_total` / `no_slowdown_rejects_total` | counter | — | 令牌桶限速写入字节与 `no_slowdown` 拒绝次数 |
| `aidb_db_op_count_total` / `duration_us` | counter / histogram | `op` | 10 类底层 `DbOp` 次数与耗时分布 |
| `aidb_cf_{sst_bytes,pending_compaction_bytes,estimate_keys}` | gauge | `cf` | 按 CF 统计的 SST 体积, 待压实字节与估算键数 |
| `aidb_cf_level_files` | gauge | `cf`, `level` | 按 CF 与层级 (`L0`..`L6`) 统计的 SST 文件数 |

### 3.4 语义层热键缓存 (`aikv_hot_cache_*`)

| 指标名 | TYPE | 标签 | 单位/语义 |
| :--- | :--- | :--- | :--- |
| `aikv_hot_cache_bytes` | gauge | — | bytes, 热键缓存当前占用字节数 |
| `aikv_hot_cache_entries` | gauge | — | 当前缓存条目数 |
| `aikv_hot_cache_hits_total` / `misses_total` | counter | — | 点查与批量点查命中与未命中次数 |
| `aikv_hot_cache_insertions_total` | counter | — | 回填插入次数 |
| `aikv_hot_cache_evictions_total` | counter | — | 容量淘汰条目数 |
| `aikv_hot_cache_invalidations_total` | counter | — | 提交后失效移除条目数 |
| `aikv_hot_cache_skipped_large_total` / `skipped_epoch_total` / `skipped_admission_total` | counter | — | 超过条目阈值跳过次数/并发失效回填拒绝次数与二次命中/频率准入拒绝次数 |

### 3.5 I/O 适配器 (`aikv_io_*`)

| 指标名 | TYPE | 标签 | 单位/语义 |
| :--- | :--- | :--- | :--- |
| `aikv_io_batch_read_calls_total` / `requests_total` | counter | — | 适配器批量读调用次数与请求跨度数 |
| `aikv_io_batch_read_max_spans` | gauge | — | 单次批量读最大跨度数 |
| `aikv_io_direct_open_successes_total` / `open_fallbacks_total` / `read_fallbacks_total` | counter | — | `O_DIRECT` 打开成功, 打开降级与读降级次数 |
| `aikv_io_uring_fallbacks_total` / `batches_total` / `requests_total` | counter | — | `io_uring` 降级次数, 提交批次数与请求跨度数 |
| `aikv_io_read_requested_bytes_total` / `aligned_bytes_total` | counter | — | Direct I/O 请求字节与对齐读取字节 |
| `aikv_io_read_amplification_ratio` | gauge | — | 对齐读放大比 (`aligned / requested`, 无请求为 0) |
| `aikv_io_queue_depth` | gauge | — | `io_uring` 队列深度配置 |
| `aikv_io_backend` | gauge | `backend`, `effective` | 当前配置与生效 I/O 后端 (值为 1) |

### 3.3 集群与共识日志 (`NodeSharedWal`, 仅集群模式输出)

| 指标名 | TYPE | 标签 | 语义 |
| :--- | :--- | :--- | :--- |
| `aikv_cluster_route_version` | gauge | — | 集群路由版本号 |
| `aikv_cluster_meta_raft_is_leader` | gauge | — | `MetaRaft` 是否为 Leader (`0/1`) |
| `aikv_cluster_groups` | gauge | `role="total\|leader\|follower\|witness"` | MultiRaft Group 总数与角色分布 (含 `Log-Only Witness` 承载组数) |
| `aikv_cluster_migration_active` | gauge | — | 是否存在活跃槽迁移 (`0/1`) |
| `aikv_cluster_pending_membership_changes` | gauge | — | 待处理成员变更数 |
| `aikv_cluster_write_queue_{depth,bytes,in_flight}` | gauge | — | 集群写合批队列深度/排队字节/执行中 lane 数 |
| `aikv_cluster_batcher_{flushes,entries}_total` | counter | — | 跨组 `MultiRaftBatch` 发送帧数与批内消息数 |
| `aidb_raft_log_{sst_bytes,memtable_bytes,block_cache_usage_bytes,write_buffer_used_bytes}` | gauge | — | 兼容保留字段 (顺序 WAL 模式下恒为 `0`) |
| `aidb_raft_log_{wal_written_bytes_total,write_stall_count_total}` | counter | — | `NodeSharedWal` 累计写入字节与兼容保留写停顿计数 |
| `aidb_raft_log_{wal_bytes,wal_files}` | gauge | — | `NodeSharedWal` 当前存活段字节数与文件个数 |
| `aikv_raft_log_group_cache_{entries,bytes}` | gauge | — | 共识组内存热尾条目数与估算字节数 |
| `aidb_raft_durable_flush_batches_total` / `aidb_raft_durable_flush_failures_total` | counter | — | 持久化屏障批量刷盘次数与失败次数 (`disable_data_wal=true`); `flush_failures` 增量 `> 0` 立即告警 |
| `aidb_raft_durable_pending_purges` / `aidb_raft_durable_applied_lag_max` | gauge | — | 待回收日志组数与最大已应用未持久化位点差; `pending_purges` 持续 `> 0` 超过 `30s` 或超过 `data_group_count` 告警, `applied_lag_max` 持续超过 `snapshot_logs_threshold + 64 + 128` 或长期不下降告警 |
| `aikv_raft_sync_log` / `aikv_raft_log_async_sync_interval_ms` | gauge | — | 当前 `raft_sync_log` 开关 (`0/1`) 与后台定时 `sync_wal` 毫秒间隔 |
| `aikv_raft_log_meta_forced_syncs_total` / `aikv_raft_log_unsynced_append_batches_total` | counter | — | `META_GROUP_ID` 强制同步刷盘批次数与数据面非同步追加批次数 |
| `aikv_raft_log_async_sync_total` / `aikv_raft_log_async_sync_failures_total` | counter | — | 后台定时与停机 `sync_wal` 成功次数与失败次数 |

---

## 4. `SlowLog` 与限速错误日志 JSON 契约

- **慢日志 (`aikv_slowlog`)**: `SlowLog::maybe_record` 命中阈值时将 JSON 文本投递至有界后台 `stderr` 异步输出通道 (`1024` 条缓冲, 满时计数丢弃而不阻塞工作线程), 输出单行 JSON:
  - 固定字段: `event` (`"aikv_slowlog"`), `instance`, `id`, `timestamp`, `duration_us`, `cmd`, `argc`, `argv`, `client_addr`, `client_name`.
  - `instance` 优先级: 环境变量 `AIKV_INSTANCE` (非空) -> 集群模式 `node-<node_id>-<bind>` -> 单机 `<bind>`.
- **限速采样错误日志 (`aikv_error`)**: `SlowLog::maybe_log_error` 在无锁秒级配额 (`<= 20` 条/秒) 内经同异步通道向 `stderr` 输出单行 JSON, 防止错包风暴反噬延迟:
  - 固定字段: `event` (`"aikv_error"`), `instance`, `timestamp`, `kind`, `cmd`, `error` (截断至 256 字节), `client_addr`.
