# server: `INFO` 分段输出白盒测试

本测试契约验证 [info-sections.md](./info-sections.md) 中 `INFO` 13 分段格式, `default` vs `all` 分级, 大小写不敏感分段过滤与集群 MultiRaft / `RaftLogDB` 指标.

## 运行命令

```sh
cargo test --lib server::
```

## 场景清单

| 场景名称 | 测试输入与前置条件 | 预期结果 |
| :--- | :--- | :--- |
| `[W] `INFO` 默认 11 段, `INFO all` 13 段与分段过滤` | 单机执行 `SET`/`SAVE`/`GET`/`DBSIZE` 与一次 `WRONGTYPE` 错误后分别请求 `INFO`, `INFO all`, `INFO aidb`, `INFO COMMANDSTATS errorstats`, `INFO storage`, `INFO unknown_section` | `INFO` 输出 11 个核心分段且以 `\r\n\r\n` 分隔, 含 `# AiDb` 与 `errorstat_WRONGTYPE`, 不含 `# Commandstats`/`# Latencystats`; `INFO all` 含 `cmdstat_*` 与 `latency_percentiles_usec_*`; `INFO storage` 与未知分段返回空串 |
| `[W] 集群 `INFO server cluster aidb` MultiRaft 与 `RaftLogDB` 观测` | 启动 3 节点集群并完成写入后向 Leader 发送 `INFO server cluster aidb` | 输出 `redis_mode:cluster`, `cluster_enabled:1`, `meta_raft_role`, `raft_groups_total`, `raft_leader_groups` 以及 `# AiDb` 尾部 7 项 `raft_log_*` 指标 |
