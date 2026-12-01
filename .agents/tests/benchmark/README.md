# 性能基准测试

本目录存放面向通用协议 (`generic`, `[PG]`) 与业务负载 (`business`, `[PB]`) 的 `AiKv` 性能基准套件 (第 3 级). 过程报告存放于 gitignored 的 `issues/reports/<Env>-<MMDD>-<NN>.md`, 须在**独占低噪环境**按需触发.

- **报告与基线约定**: 过程调优报告不入库; 里程碑基线按 `doc-as-code` 五节 `BASELINE.md` 模板沉淀于同级 `BASELINE.md` (或 `BASELINE-<Env>.md`, 每环境仅留最新 1 份且仅经明确确认手动更新).

## 1. 前置环境检查与口径披露

- **二进制检查**: 确认已以 `--release` 构建 `aikv`; `[PG]` 通用基准优先调用系统 `redis-benchmark` (执行前先跑丢弃结果的预热轮, 并解析完整 `--csv` `QPS` / `P50` / `P99`), `[PB]` 业务基准由 Python 预热分位采样器驱动 (采集 `QPS` / `P50` / `P99` / `P999` 与峰值 `RSS`).
- **落盘口径披露**: 单机基准默认 `storage.sync_wal = false`; 集群基准 `RaftLogDB` 默认强刷 `fdatasync`, 报告第 4 节统一披露此差异.

## 2. 执行命令

```sh
uv run --project .agents/tests python .agents/tests/benchmark/run.py --profile quick --mode both --report issues/reports/quick.md --render-charts
uv run --project .agents/tests python .agents/tests/benchmark/run.py --profile dev --mode both --report issues/reports/dev.md --render-charts
uv run --project .agents/tests python .agents/tests/benchmark/run.py --profile dev --mode cluster --baseline 127.0.0.1:6379 --baseline-label redis --report issues/reports/vs-redis.md --render-charts
uv run --project .agents/tests python .agents/tests/benchmark/render_charts.py issues/reports/dev.md
```

## 3. 压测场景与基线对比表 (`[PG]` + `[PB]`)

| 场景名称 | 被测功能 | 对应应用场景 | 负载模型与预热 (`BenchProfile`) | 核心观测指标 | 历史基准线 |
| :--- | :--- | :--- | :--- | :--- | :--- |
| `[PG] SET/GET/HSET/ZADD (P=1)` | 基础单命令读写与集合写入 | 常规无流水线在线请求 | 预热后 `c=16/50`, `n=4K~50K` (`P=1`) | QPS, P50/P99 延迟, 峰值 `RSS`, 集群/单机比值 | `待建线` |
| `[PG] SET/GET/HSET/ZADD (P=16)` | 流水线批量解析与并发提交 | 批量流水线吞吐上限 | 预热后 `c=16/50`, `n=12K~100K` (`P=16`) | QPS, P50/P99 延迟, 峰值 `RSS`, 集群/单机比值 | `待建线` |
| `[PB] 多 Key Lua 状态机 (EVALSHA)` | 线程独占 `LuaSandbox` 与同槽写锁 | 生产多键原子状态机 | `8/16` 线程预热后采样 `80~400` 次 | QPS, P50/P99/P999 延迟, 峰值 `RSS` | `待建线` |
| `[PB] ZADD / ZREM 混合尾延迟` | 有序集合动态增删与淘汰 | 排行榜与延迟队列高频写删 | `8/16` 线程预热后交替 `ZADD`/`ZREM` | QPS, P50/P99/P999 延迟, 峰值 `RSS` | `待建线` |
| `[PB] 1.5 MiB ChunkedString 局部读写` | 稀疏 `4 KiB` 分块局部 `GETRANGE`/`SETRANGE` | 兆字节级位图与状态表局部更新 | 预灌 `1.5 MiB` 稀疏键并预热后局部读写 | QPS, P50/P99/P999 延迟, 峰值 `RSS` | `待建线` |
| `[PB] JSON.UPDATE / ATOM.EXEC 文档事务` | 文档就地变更与零拷贝原子批 | 文档型状态事务更新 | `8/16` 线程同槽双文档事务预热采样 | QPS, P50/P99/P999 延迟, 峰值 `RSS` | `待建线` |
