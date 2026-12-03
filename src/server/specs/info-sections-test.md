# server: `INFO` 分段输出白盒测试

本测试契约验证 [info-sections.md](./info-sections.md) 中 `INFO` 全部分段格式, 指标字段与大小写不敏感分段过滤行为.

## 运行命令

```sh
cargo test --lib server::
```

## 场景清单

| 场景名称 | 测试输入与前置条件 | 预期结果 |
| :--- | :--- | :--- |
| `[W] `INFO` 默认全段输出与核心字段格式` | 启动单机服务执行 `INFO` 与 `INFO all` / `INFO default` | 输出 `# Server`/`# Clients`/`# Memory`/`# Stats`/`# Latency`/`# Storage`/`# Cluster`/`# Keyspace` 全部分段及规范字段 |
| `[W] `INFO` 按段过滤与未知分段忽略` | 依次执行 `INFO storage`, `INFO LATENCY stats`, `INFO unknown_sec` | 仅返回请求的目标分段 (大小写不敏感), 未知分段名返回空串 |
| `[W] `INFO Storage` 缓存与内存账本真实观测` | 写入数据并执行 `SAVE` 与多次 `GET` 后读取 `INFO storage` | `block_cache_usage_bytes`, `write_buffer_manager_used_bytes`, `table_cache_entries` 等字段反映真实非零计数 |
