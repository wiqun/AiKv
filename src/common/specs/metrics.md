# common: 实例级无锁原子指标规约

定义 `AiKv` 进程内可多实例隔离的无锁原子监控指标 `ServerMetrics` 与只读快照 `MetricsSnapshot`, 复用 `aidb::common::AtomicHistogram` 记录微秒级延迟分布. 对应测试见 [metrics-test.md](./metrics-test.md).

## 1. 核心流程与边界

```mermaid
flowchart LR
    Worker["连接 / 工作线程"] -->|"Relaxed 原子自增 / 直方图记录"| Metrics["ServerMetrics 实例"]
    Metrics -->|"snapshot() 无锁采集"| Snap["MetricsSnapshot"]
    Snap --> Info["INFO / 运维观测消费"]
```

- **实例级隔离**: `ServerMetrics` 严禁依赖进程级全局可变静态变量; 不同测试或服务实例各自持有独立 `Arc<ServerMetrics>`, 互不干扰.
- **零外部遥测 SDK**: 全热路径仅执行原子计数与直方图记录, 不引入 OTel 或 Prometheus 重型依赖.

## 2. 接口定义与指标分组

```rust
#[repr(usize)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MetricOp {
    Read = 0,
    Write = 1,
    Script = 2,
    AtomExec = 3,
    PubSub = 4,
    ClusterAdmin = 5,
}

pub struct ServerMetrics { /* 无锁原子字段 */ }

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MetricsSnapshot {
    pub active_connections: u64,
    pub total_connections: u64,
    pub total_commands: u64,
    pub total_errors: u64,
    pub cross_slot_rejects: u64,
    pub redirect_moved: u64,
    pub redirect_ask: u64,
    pub eval_cache_hits: u64,
    pub eval_cache_misses: u64,
    pub pubsub_published: u64,
    pub op_counts: [u64; 6],
    pub op_durations: [HistogramSnapshot; 6],
}
```

- **操作方法**:
  - `ServerMetrics::new() -> Self`: 构造全零初始化指标实例;
  - `connection_opened(&self)` / `connection_closed(&self)`: 维护活跃连接数与累计连接数 (`connection_closed` 采用 CAS 饱和减 1, 确保活跃连接数不会因重复关闭下溢回卷);
  - `record_op(&self, op: MetricOp, duration_us: u64)`: 递增 `total_commands` 与对应 `op_counts[op]`, 并向 `op_durations[op]` 记录微秒耗时;
  - `record_error(&self)`, `record_cross_slot_reject(&self)`, `record_redirect_moved(&self)`, `record_redirect_ask(&self)`, `record_eval_cache_hit(&self)`, `record_eval_cache_miss(&self)`, `record_pubsub_published(&self)`;
  - `snapshot(&self) -> MetricsSnapshot`: 采集当前原子快照与各操作延迟直方图快照.
