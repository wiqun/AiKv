# common: 错误, 配置与编译期开关 测试说明

本文件对应 [error-and-config.md](./error-and-config.md), 说明 `Error` RESP 映射, `AiKvConfig` 边界校验与编译期 `BITFIELD` 位序开关的白盒测试场景.

## 1. 测试代码位置与运行命令

- **代码位置**: `src/common/{error,config}.rs` 底部 `#[cfg(test)] mod tests`.
- **按需执行命令**:

```sh
cargo test --lib common::
cargo test --lib --all-features common::
```

## 2. 测试场景清单

| 场景名称 | 测试输入与前置条件 | 预期结果 |
| :--- | :--- | :--- |
| `[W] 错误类型 RESP 映射与换行清洗` | 构造全部 `Error` 变体以及含 `\r`/`\n` 的错误消息, 并通过 `?` 转换 `std::io::Error` 与 `aidb::Error` | `resp_code()`, `is_redirect()` 与 `to_resp_error()` 前缀精确对齐, 输出文本不含 `\r` 或 `\n` |
| `[W] 默认与测试预设配置合法性` | 分别调用 `AiKvConfig::default().validate()` 与 `AiKvConfig::for_testing().validate()` | 全部返回 `Ok(())` |
| `[W] `ServerConfig` 与 `StorageConfig` 非法边界拦截` | 依次设置空 `bind`, `max_clients == 0`, `storage_worker_threads == 0`, 非 2 的幂或 `< 64` 的 `key_lock_buckets`, 过小 `proto_max_bulk_len`, `block_cache_bytes < 1 MiB`, `table_cache_capacity < 16`, `meta_cf_write_buffer_bytes < 64 KiB`, `io_queue_depth == 0` 或 `> 4096`, `io_alignment_bytes` 非 0 且不是 `512..=65536` 的 2 的幂, `raft_wal_preallocate_bytes` 非 0 且不在 `1..=64 MiB`, 并校验 `IoBackend` 默认 `posix` | `validate()` 均返回 `Err(Error::Config(_))`; 合法 `direct`/`io_uring` 配置通过且默认 I/O 字段回填 `posix/32/0` |
| `[W] `ScriptConfig` 与 `ClusterConfig` 非法边界拦截` | 依次设置 `timeout_ms == 0`, `memory_limit_bytes < 1 MiB`, `cache_max_scripts == 0`, `node_id > 1023`, `data_group_count == 0` 或 `> 16384`, `replication_factor == 0`, `meta_voter_cap == 0`, `witness_replicas` 导致 `DataReplica < 2` 或 `RF < 3`, `raft_log_async_sync_interval_ms > 5_000`, `election_timeout_min_ms <= heartbeat_interval_ms`, `election_timeout_max_ms <= election_timeout_min_ms`, `raft_log_coalesce_ms > 100`, `raft_log_coalesce_us > 100_000`, 启用热缓存且 `hot_cache_max_entry_bytes < 64` 并校验 `effective_raft_log_coalesce()` 优先级 | 越界均返回 `Err(Error::Config(_))`; `hot_cache_bytes == 0` 时不校验条目阈值; `raft_log_coalesce_ms == 0` 与 `RF=3, witness_replicas=1` 返回 `Ok(())`, 微秒窗口非 `0` 时优先于毫秒 |
| `[W] `Zstd` 压缩与 `BITFIELD` 编译期特性门控` | 在校验 `CompressionType::Zstd` 的 `compression`/`bottommost_compression`, 默认配置与 `--all-features` 下检查 `BITFIELD_BIT_ORDER` / `is_bitfield_lsb_first()` | `bottommost_compression` 默认 `Lz4`; 启用 `zstd` feature 时 `Zstd` 放行, 未启用时被拒绝; `bitfield-lsb` 控制位序默认 `MsbFirst` / 启用后 `LsbFirst` |
| `[W] 部分字段反序列化与未知字段拒绝` | 分别传入仅含部分字段, 显式 `io_backend=io_uring` 和含未知字段的 JSON 载荷反序列化 `AiKvConfig` | 缺失字段自动回填默认值 (`table_cache_capacity == 1024`, `raft_sync_log == true`, `raft_log_async_sync_interval_ms == 0`, `witness_replicas == 0`, `consensus_threads == 0`, `io_backend == posix`), I/O 显式字段解析准确, 未知字段触发反序列化失败 |
