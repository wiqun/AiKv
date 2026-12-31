# AiKv 部署配置指南

本指南给出 2C/2G 容器规格下的推荐线程与脚本校验配置及 `bench-host` 实测依据. 配置字段完整边界与默认值见 [error-and-config.md](./src/common/specs/error-and-config.md), 架构约束见 [AGENTS.md](./AGENTS.md).

## 1. 2C 单机配置

推荐显式配置:

```toml
[server]
bind = "0.0.0.0:6379"
worker_threads = 2
storage_worker_threads = 2
script_worker_threads = 4

[storage]
data_dir = "/data/db"
sync_wal = false

[script]
key_validation = "warn"
```

- **`worker_threads` 推荐显式设为 `2`**; 默认 `0` 在单机模式下按 `available_parallelism().clamp(2, 8)` 自动解析 (`2C -> 2`), 集群模式按 `(cpus / 2).clamp(1, 8)` 解析 (`2C -> 1`); 不要写死为 `1`.
  - `bench-host` 2C 单机 `128` 连接同槽写型 `Lua` 实测: `worker_threads = 1 -> 2` 后, `82% GET + 18% EVALSHA` 混合场景 `48.3k -> 88.1k ops/s` (`+82%`, P50 `2.08 -> 1.15 ms`); 100% `EVALSHA` 场景 `28.9k -> 49.9k ops/s` (`+73%`).
  - 单机写型 `Lua` 在 `key_validation != reject` 时使用 `SlotLock::write` 覆盖同槽派生键; 同槽并发请求由 `StandaloneScriptCoalescer` 按槽队列串行合批并单次 `apply_batch_owned` 提交, 保持锁语义不变. `bench-host` 2C 单机同 `{}` 槽 `128` 连接 `EVALSHA INCR` 实测 `5.3k-5.9k -> 50k-64k ops/s` (`9x-11x`), P50 `22.7 ms -> 1.7-2.1 ms`.
- `script_worker_threads` 默认 `4`; 轻脚本吞吐较高时可按实际 Lua CPU 占用增减, 进程内每个脚本线程独占一个 `LuaSandbox`.
- 读多或混合工作集可按 [hot-cache.md](./src/storage/specs/hot-cache.md) 显式开启 `hot_cache_bytes = 67108864` 与 `hot_cache_max_entry_bytes = 4096`; 纯写场景保持 `0`.
- 单机 `storage.sync_wal` 默认 `false` (异步 WAL, 进程崩溃可能丢失页缓存窗口); 强持久化业务显式设为 `true`.

## 2. 集群配置

每节点 2C/2G, `16` 个 `DataGroup`, `RF = 3` 的推荐配置:

```toml
[server]
bind = "0.0.0.0:6379"
worker_threads = 1
storage_worker_threads = 2
script_worker_threads = 4

[script]
key_validation = "warn"

[cluster]
enabled = true
data_group_count = 16
replication_factor = 3
raft_sync_log = true
disable_data_wal = false
```

- **集群 2C 节点推荐 `worker_threads = 1`** (默认 `0` 时集群规则 `(cpus / 2).clamp(1, 8)` 在 2C 节点同样解析为 `1`), 将 CPU 留给单线程 `ReadyDriver` 与 Raft 工作线程. 2C 节点同时运行 `worker_threads = 2` 会与共识驱动争抢 CPU, 实测下降:
  - `bench-host` 6 节点 `6x2C/2G` 混合矩阵 (`82% GET + 18% EVALSHA`, `128` 连接, P=1): 旧版 `20261224-1` `w1s1 = 90.8k`, `w2s4 = 87.4k`; 修复后推荐 `w1s1 = 124.5k`, `w1s4 = 117.0k`, `w2s1 = 96.2k`, `w2s4 = 106.4k`, `w2s4 allow = 115.9k` (`errors = 0`).
  - 最终版本多 `{}`/多 `DataGroup` 纯写型 `Lua` (`128` 连接, 100% `EVALSHA INCR`): `w1s4 = 64.3k`, `w1s1 = 62.5k`, `w2s1 = 58.4k`, `w2s4 = 55.9k`.
  - 结论: `worker_threads = 2` + `script_worker_threads = 4` 可运行且无协议错误, 但在 2C 集群不是最优; 若必须使用 `worker_threads = 2`, 应成对配置 `script_worker_threads = 4` 以承接脚本并发. 常规 2C 集群采用 `worker_threads = 1` + `script_worker_threads = 4`.
- **`ReadyDriver` 9.9-10.9 核消耗归因**:
  - `bench-host` 6 节点 `16` 组 `RF=3` 满载时节点总 CPU 约 `10.3-10.9` 核 (占 `12` 核总量): `ReadyDriver` 约 `4.3-5.0` 核, Raft 工作线程约 `2.2-2.5` 核, 连接/路由/合批 Worker 约 `2.1-2.4` 核, Lua 工作线程约 `0.4-0.9` 核, 其余为持久化屏障与后台线程.
  - `perf` 采样显示优化前 `ReadyDriver::run` 约 `35%` 周期消耗在 `drain_or_wait` 的 `500us` 纯自旋 (低延迟与低 CPU 的权衡). 最终版本保留 `500us` 自旋窗口并每 `4096` 次 `spin_loop` 主动 `yield`, 多 `{}` `Lua` 吞吐由 `50.2k -> 61.0k-62.0k ops/s` (`+22%`), P50 `2.08 -> 1.75 ms`, P99 `7.4 -> 5.0 ms`, `c=1` 延迟无回退 (`860 -> 881 ops/s`, P99 `1.88 -> 1.62 ms`).
- **Lua `key_validation` 运维策略**:
  - 查看 `INFO` 中 `script_key_warnings`; `warn` 模式每次未声明 key 访问都累计指标, 并自最终版本起按 `1000ms` 窗口聚合限流日志 (首次立即输出, 后续窗口最多一条并携带 `suppressed_warnings`), 不再在高压下写爆容器日志.
  - `bench-host` `82% GET + 18%` 未声明 key `EVALSHA` 混合压测 (`2s` 窗口): 限流前 `87.0k ops/s`, 窗口日志增长 `12.2 MiB`; 限流后 `101.9k ops/s` (`+17.1%`), 日志增长 `0.2 MiB`, `errors = 0`. 旧版观测到的约 `14%` 集群混合回退可由此日志洪泛解释.
  - `allow` 只用于临时定位或对照测量, 不得作为长期生产默认; 推荐流程是保持 `warn` -> 审计并让脚本通过 `KEYS[]` 完整声明访问键 -> 确认 `script_key_warnings == 0` -> 将配置切到 `reject` 并在发布窗口验证. `reject` 对未声明 key 置位 sticky fatal 并回滚当前脚本保存点, 不具备静默放行能力.
  - 当前仓库默认仍为 `warn` 灰度 (`T21` 记录 5 个业务剧本存在动态派生键); 未完成脚本改造前不要直接切 `reject`, 也不要通过 `allow` 关闭观测.
- `raft_sync_log=true` 与 `disable_data_wal=false` 是二进制安全默认; 内部已通过故障矩阵的模板可按 [ADR-0019](./.agents/adr/0019-cluster-wal-free-apply-with-flush-barrier.md) 与 [ADR-0026](./.agents/adr/0026-memory-quorum-multiraft-fast-log-and-witness.md) 显式开启 `disable_data_wal = true` / `raft_sync_log = false` (后者需跨故障域与独立供电部署), 不应在未经故障验证的通用部署中照搬.

## 3. 实测口径与复现说明

- 主机: `bench-host` (Xeon E5-2673 v4 @ 2.3GHz, `24` 逻辑核, `ext4`), 每个服务容器绑定 `2C` (`--cpuset-cpus` 两核), `2 GiB` 内存上限; 压测进程绑定 `12-23` 核.
- 6 节点集群采用固定 `16` 个 `DataGroup`, `replication_factor = 3`, `disable_data_wal = true`, `raft_sync_log = false`, `raft_log_async_sync_interval_ms = 50`, `block_cache_bytes = 384 MiB`, `compression = "lz4"`, `hot_cache_bytes = 0`; 所有压测 `errors = 0`, 未开启慢日志干扰.
- 单机与集群场景均使用 `128` 客户端连接, `8` 压测 worker, `P = 1`; 每轮先预热 `1.5-2s`, 再测量 `4s` (日志洪泛对照测量 `2s`), 数值为同配置重复测量区间.
- 写入语义说明: 单机默认 `sync_wal = false`; 集群默认 `raft_sync_log = true` 为 `RPO = 0` 强一致; 上述 `sync=false` 集群配置仅作为同等异步刷盘窗口的吞吐对照, 生产部署应结合业务 RPO 选择.
- 相关决策与持续任务记录见 [ADR-0025](./.agents/adr/0025-lua-cluster-key-contract-and-script-coalescing.md), [ADR-0027](./.agents/adr/0027-ready-loop-multiraft-and-shared-wal.md) 与 [TODO.md](./TODO.md).
