# 性能基准测试

本目录存放面向通用协议 (`generic`, `[PG]`) 与业务负载 (`business`, `[PB]`) 的 `AiKv` 性能基准套件 (第 3 级). 过程报告存放于 gitignored 的 `issues/reports/<Env>-<MMDD>-<NN>.md`, 须在**独占低噪环境**按需触发.

## 1. 前置环境检查与口径披露

- **二进制检查**: 确认已以 `--release` 构建 `aikv`; 通用基准优先调用系统 `redis-benchmark`, 未安装时自动回退多线程 Python 客户端并在报告中标注.
- **落盘口径披露**: 单机基准默认 `storage.sync_wal = false`; 集群基准 `RaftLogDB` 默认强刷 `fdatasync`, 报告正文统一披露此差异.

## 2. 执行命令

```sh
uv run --project .agents/tests python .agents/tests/benchmark/run.py --profile quick --mode both
uv run --project .agents/tests python .agents/tests/benchmark/run.py --profile dev --mode both --report issues/reports/dev.md
uv run --project .agents/tests python .agents/tests/benchmark/render_charts.py issues/reports/dev.md
```

## 3. 压测场景清单 (`[PG]` + `[PB]`)

| 场景名称 | 被测功能 | 对应应用场景 | 负载模型与 `BenchProfile` | 核心观测指标 |
| :--- | :--- | :--- | :--- | :--- |
| `[PG]` 单机与集群吞吐基准 | `SET`, `GET`, `HSET` (`P=1` / `P=16`) | 基础键值读写与流水线吞吐对比 | `c=16/50`, `n=4K~100K` | QPS, P50/P99 延迟, 集群/单机比值 |
| `[PB]` 业务脚本与局部读写基准 | `EVALSHA`, `ZADD`, `16 KiB` `GETRANGE` | 多 Key Lua 脚本, 有序集合与大值局部读取 | `8/16` 线程并发预热后采样 | QPS, P99 延迟, 集群/单机比值 |
