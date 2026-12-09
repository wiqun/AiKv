---
status: Accepted
date: 2026-12-04
components: [common, engine, storage, cluster, server]
related: [0001, 0004, 0007]
supersedes:
superseded_by:
reason:
---

# ADR-0011: `INFO` 观测体系对齐 Redis/Kvrocks 与 `# AiDb` 专属分段边界

## 1. 问题与背景

此前 `AiKv` 的 `INFO` 仅输出 8 个简化分段, 存在以下结构性偏差:
- 缺少 `Persistence`, `Replication`, `CPU`, `Commandstats`, `Latencystats`, `Errorstats` 等 Redis `8.12.0` / Kvrocks `2.17.0` 标准分段, `total_connections_received` 错放于 `# Clients`;
- 命令耗时停留在 6 类粗粒度 `# Latency`, 缺乏按命令粒度的计数, 失败率与分位延迟, 也无网络吞吐与 `keyspace_hits`/`keyspace_misses`;
- 原 `# Storage` 仅暴露 `Statistics` 计数器与总缓存用量, 无法观测 `AiDb` 各 `ColumnFamily` 层级文件分布, 活跃/冻结 `MemTable` 与 `RaftLogDB` 状态.

## 2. 最终决策

1. **12 标准分段 + `# AiDb` 专属分段**: 对齐 Redis `8.12.0` 与 Kvrocks `2.17.0` 建立 `Server`, `Clients`, `Memory`, `Persistence`, `Stats`, `Replication`, `CPU`, `Commandstats`, `Latencystats`, `Errorstats`, `Cluster`, `Keyspace` 12 个标准分段, 并将底层存储指标统一收敛至 `# AiDb` (对标 Kvrocks `# RocksDB`), 不另设 `# AiKv` 杂项分段; `AiKv` 特有字段按语义归入 `# Server`, `# Stats` 与 `# Cluster`.
2. **`default` 与 `all` 分级输出**: `INFO` (无参) 与 `INFO default` 输出 11 个核心分段 (保留 `# AiDb` 默认可见, 省略随命令数膨胀的 `Commandstats` 与 `Latencystats`), `INFO all` / `INFO everything` 输出全量 13 分段, 分段间统一以 `\r\n\r\n` 空行分隔.
3. **领域口径诚实原则**:
   - `# Replication` 输出 `role:master` 与 `connected_slaves:0` 保障生态探针兼容, MultiRaft 组角色与迁槽摘要置于 `# Cluster`, 集群 `RaftLogDB` 7 项精简指标置于 `# AiDb`;
   - `# Keyspace` 的 `db0` 严格缓存 `DBSIZE` 精确扫描结果 (`keys`, `expires`, `avg_ttl`), 不与 `# AiDb` 的 `estimate_keys[cf]` 混用;
   - 在 `#![forbid(unsafe_code)]` 且零新增外部 crate 约束下, `# Memory` 基于 `/proc/self/status` (`VmRSS`), `/proc/meminfo` (`MemTotal`) 与 `ScriptRuntime` 内存上报对齐 Kvrocks `2.17.0` 口径, 不伪造 `used_memory` 与碎片率.
4. **上游 `AiDb` 只读观测契约**: 在 `AiDb` 新增单一只读 `DB::storage_metrics() -> StorageMetrics` 与 `Statistics::{flush_count, compaction_count}`, 支撑 `# AiDb` 与 `# Keyspace`.

## 3. 否决的备选方案

- **备选方案 A: 另设 `# AiKv` 分段存放所有非标准字段**:
  - **放弃原因**: `redis_version`, `eval_cache_*`, `redirect_*`, MultiRaft 摘要在语义上分别隶属于 `Server`, `Stats`, `Cluster`, 另建 `# AiKv` 易沦为杂项抽屉且破坏生态监控工具按标准分段抓取.
- **备选方案 B: 引入 `tikv-jemalloc-ctl` 采集 `allocator_allocated`**:
  - **放弃原因**: 离线/受限构建环境无法拉取新增 crate, 而仓内强制 `#![forbid(unsafe_code)]` 禁止直接 FFI 调用 `mallctl`, 采用纯 Safe Rust `/proc` 口径更稳健且与 Kvrocks `2.17.0` 一致.

## 4. 影响与妥协代价

- **获得收益**: `INFO` 输出结构, 字段语义与生态工具 (`redis-cli`, `lab` 基准报告) 完全对齐; 无锁静态命令槽 (`COMMAND_COUNT = 146`) 与 16 槽滑动窗口实现热路径零锁观测.
- **妥协与限制**: 移除旧 `# Storage` 与 `# Latency` 分段 (无旧别名兼容); 未在 `# Memory` 暴露细粒度 jemalloc arena 碎片率, 且未通过 `unsafe` 调用 `statvfs` 输出宿主机磁盘总容量.
