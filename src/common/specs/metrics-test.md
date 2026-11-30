# common: 实例级无锁原子指标 测试说明

本文件对应 [metrics.md](./metrics.md), 说明 `ServerMetrics` 实例隔离, 饱和连接计数与多线程并发原子记录的白盒测试场景.

## 1. 测试代码位置与运行命令

- **代码位置**: `src/common/metrics.rs` 底部 `#[cfg(test)] mod tests`.
- **按需执行命令**:

```sh
cargo test --lib common::metrics
```

## 2. 测试场景清单

| 场景名称 | 测试输入与前置条件 | 预期结果 |
| :--- | :--- | :--- |
| `[W] 实例隔离与零下溢连接计数` | 创建两个独立 `ServerMetrics`, 在实例 A 上记录命令, 错误, 跨槽, 重定向, 缓存命中与重复 `connection_closed()` | 实例 B 快照保持全零; 实例 A `active_connections` 在零值上调用 `connection_closed()` 不会下溢回卷 |
| `[W] 多线程并发操作与延迟直方图汇总` | 4 个线程并发对同一 `Arc<ServerMetrics>` 各记录 100 次 `MetricOp` 与不同微秒延迟并采集 `snapshot()` | `total_commands`, `op_counts` 与直方图 `count` 精确等于线程总数与单线程次数乘积, `percentile` 单调合理 |
