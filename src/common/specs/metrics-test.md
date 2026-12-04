# common: 实例级无锁原子指标 测试说明

本文件对应 [metrics.md](./metrics.md), 说明 `ServerMetrics` 实例隔离, 按命令与错误前缀无锁统计及 16 槽瞬时速率采样的白盒测试场景.

## 1. 测试代码位置与运行命令

- **代码位置**: `src/common/metrics.rs` 底部 `#[cfg(test)] mod tests`.
- **按需执行命令**:

```sh
cargo test --lib common::metrics
```

## 2. 测试场景清单

| 场景名称 | 测试输入与前置条件 | 预期结果 |
| :--- | :--- | :--- |
| `[W] 实例隔离, 错误分类与零下溢连接计数` | 创建两个独立 `ServerMetrics`, 在实例 A 上记录 `record_command`, `record_error_resp`, 网络收发字节, `keyspace_hits`/`misses`, 拒连与重复 `connection_closed()` | 实例 B 快照保持全零; 实例 A 精确分类 `WRONGTYPE`/`WRONGPASS`/`ERR`, 且 `active_connections` 在零值上不会下溢回卷 |
| `[W] 多线程并发命令直方图与瞬时速率采样` | 4 个线程并发对同一 `Arc<ServerMetrics>` 各记录 100 次 `record_command`, 并在 `sample_tick_at` 间推进 1000ms 与网络字节 | `total_commands`, `cmd_stats[id].calls` 与 `duration.count` 精确等于 400, 分位单调且 `instantaneous_ops_per_sec` 与 KBps 准确 |
