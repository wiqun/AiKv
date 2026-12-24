# common: 实例级无锁原子指标规约

定义 `AiKv` 进程内可多实例隔离的无锁原子监控指标 `ServerMetrics` 与只读快照 `MetricsSnapshot`, 复用 `aidb::common::AtomicHistogram` 记录微秒级延迟分布. 对应测试见 [metrics-test.md](./metrics-test.md).

## 1. 核心流程与边界

```mermaid
flowchart LR
    Worker["连接 / 工作线程"] -->|"按 CommandMeta.id 原子自增 / 直方图"| Metrics["ServerMetrics 实例"]
    Sampler["200ms 采样器"] -->|"sample_tick()"| Metrics
    Metrics -->|"snapshot() 无锁采集"| Snap["MetricsSnapshot"]
    Snap --> Info["INFO / 运维观测消费"]
```

- **实例级隔离**: `ServerMetrics` 严禁依赖进程级全局可变静态变量; 不同测试或服务实例各自持有独立 `Arc<ServerMetrics>`, 互不干扰.
- **零外部遥测 SDK 与零堆锁**: 全热路径仅执行定长静态槽 (`COMMAND_COUNT = 146` 与 13 槽 `ErrorStatKind`) 原子计数与直方图记录, 16 槽滑动窗口仅由 200ms 采样器刷新, 不引入 OTel 或 Prometheus 重型依赖.

## 2. 接口定义与指标分组

```rust
pub enum ErrorStatKind {
    Err, WrongType, CrossSlot, Moved, Ask, TryAgain, ClusterDown,
    NoScript, BusyKey, NoAuth, ReadOnly, WrongPass, NoProto,
}

pub struct CommandStatSnapshot {
    pub calls: u64,
    pub failed_calls: u64,
    pub duration: HistogramSnapshot,
}

pub struct MetricsSnapshot {
    pub active_connections: u64,
    pub total_connections: u64,
    pub rejected_connections: u64,
    pub total_commands: u64,
    pub total_errors: u64,
    pub net_input_bytes: u64,
    pub net_output_bytes: u64,
    pub keyspace_hits: u64,
    pub keyspace_misses: u64,
    pub cross_slot_rejects: u64,
    pub redirect_moved: u64,
    pub redirect_ask: u64,
    pub eval_cache_hits: u64,
    pub eval_cache_misses: u64,
    pub script_key_warnings: u64,
    pub script_key_rejects: u64,
    pub pubsub_published: u64,
    pub instantaneous_ops_per_sec: u64,
    pub instantaneous_input_kbps: f64,
    pub instantaneous_output_kbps: f64,
    pub cmd_stats: Vec<CommandStatSnapshot>,
    pub error_counts: [u64; 13],
}
```

- **操作方法**:
  - `ServerMetrics::new() -> Self`: 构造全零初始化指标实例 (堆上分配 `Box<[PaddedCmdStat; COMMAND_COUNT]>`);
  - `connection_opened(&self)` / `connection_closed(&self)` / `record_rejected_connection(&self)`;
  - `record_command(&self, cmd_id: u16, duration_us: u64, failed: bool)`: 递增 `total_commands` 与 `cmd_stats[cmd_id]`;
  - `record_error_kind(&self, kind: ErrorStatKind)` / `record_error_resp(&self, msg: &str)`;
  - `record_net_input_bytes(&self, bytes: u64)` / `record_net_output_bytes(&self, bytes: u64)`;
  - `record_keyspace_hit(&self)` / `record_keyspace_miss(&self)`;
  - `record_script_key_warning(&self)` / `record_script_key_reject(&self)` 记录 Lua 未声明 key 灰度观测与严格拒绝次数;
  - `sample_tick(&self)` / `sample_tick_at(&self, now_ms: u64)` 与 `snapshot(&self) -> MetricsSnapshot`.
