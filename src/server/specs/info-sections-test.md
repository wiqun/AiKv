# server: `INFO` 分段输出与真值测试

本测试契约验证 [info-sections.md](./info-sections.md) 中 `INFO` 13 分段格式, `default` vs `all` 分级, 大小写不敏感分段过滤, 数值增量准确性, 物理守恒定律以及集群 MultiRaft / `NodeSharedWal` 指标.

## 运行命令

```sh
cargo test --lib server::
uv run --project .agents/tests pytest .agents/tests/functional/test_core_observability.py -v
```

## 场景清单

| 场景名称 | 测试输入与前置条件 | 预期结果 |
| :--- | :--- | :--- |
| `[W] INFO 默认 11 段, all 13 段与分段过滤` | 单机执行 `SET`/`SAVE`/`GET`/`DBSIZE` 与一次 `WRONGTYPE` 错误后分别请求 `INFO`, `INFO all`, `INFO aidb`, `INFO COMMANDSTATS errorstats`, `INFO storage`, `INFO unknown_section` | `INFO` 输出 11 个核心分段且以 `\r\n\r\n` 分隔, 含 `# AiDb` 与 `errorstat_WRONGTYPE`, 不含 `# Commandstats`/`# Latencystats`; `INFO all` 含 `cmdstat_*` 与 `latency_percentiles_usec_*`; `INFO storage` 与未知分段返回空串 |
| `[W] 集群 INFO server cluster aidb MultiRaft 与 NodeSharedWal 观测` | 启动 3 节点集群并完成写入后向 Leader 发送 `INFO server cluster aidb` | 输出 `redis_mode:cluster`, `cluster_enabled:1`, `meta_raft_role`, `raft_groups_total`, `raft_leader_groups` 以及 `# AiDb` 尾部 `raft_log_*` 指标 |
| `[W] 小阈值触发存储与 INFO <-> /metrics 精确对账` | 设置 `64 KiB` WriteBuffer 与 `1 MiB` BlockCache 执行 60 次 `4 KiB` `SET`, `SAVE`, 2 轮 `GET`, 空键点查与 `EVALSHA` | 真实触发 Flush/SST 落盘/BlockCache/TableCache/Bloom, 验证 `used_memory_cgroup` 与 `aikv_cgroup_memory_bytes`, 热键缓存字段随缓存配置输出且与 `/metrics` 一致, 精确增量与守恒定律成立; `io_backend`/`io_effective_backend`/`io_queue_depth` 与 I/O 计数器输出且与 `/metrics` 对账 |
| `[B] 黑盒 INFO 增量与 AiDb 物理守恒验收` | 连接真实运行实例执行唯一前缀读写, `EVALSHA` 与错包操作 | `total_commands_processed`, `keyspace_*`, `eval_cache_*`, `total_error_replies` 准确递增, 满足 `block_cache_hits == high_pri + data` 等守恒关系 |
