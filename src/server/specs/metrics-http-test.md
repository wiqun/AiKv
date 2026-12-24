# server: HTTP `/metrics` 与慢日志观测测试

本测试契约验证 [metrics-http.md](./metrics-http.md) 中 `/healthz` 与 `/metrics` 端点, Histogram 桶单调性与 `+Inf == _count` 守恒, 小阈值存储触发, `INFO` <-> `/metrics` 跨端口对账以及 `SlowLog` 结构化 JSON `instance` 字段.

## 运行命令

```sh
cargo test --lib metrics_http
cargo test --lib slowlog
BLACKBOX_HOST=127.0.0.1 BLACKBOX_PORT=6379 BLACKBOX_METRICS_PORT=9190 uv run --project .agents/tests pytest .agents/tests/functional/test_core_observability.py -v
```

## 场景清单

| 场景名称 | 测试输入与前置条件 | 预期结果 |
| :--- | :--- | :--- |
| `[W] /healthz, /metrics 基础端点与 404 路由` | 启动带 `--metrics-bind` 的实例执行一次 `SET`, 请求 `/healthz`, `/metrics`, `/nope` | `/healthz` 返回 `200 ok`, `/nope` 返回 `404`, `/metrics` 输出完整 Histogram 桶, `_sum`, `_count`, CPU, cgroup 内存, 热键缓存, I/O 适配器与 `AiDb` 指标 |
| `[W] 小阈值触发存储与 INFO <-> /metrics 精确对账` | 设置 `64 KiB` WriteBuffer 与 `1 MiB` BlockCache 执行 60 次 `4 KiB` `SET`, `SAVE`, 2 轮 `GET`, 空键点查与 `EVALSHA` | 验证 `eval_cache`, `keyspace`, `error_replies`, Flush, BlockCache, TableCache, Bloom 与 Histogram 桶单调性及 `INFO` 1:1 对账 |
| `[W] SlowLog 结构化 JSON 含 instance 归属` | 构造 `SlowLog::with_instance` 并记录超阈值命令 | JSON 行包含 `event="aikv_slowlog"` 与预期 `instance` 字段, RESP 6 元组格式不受影响 |
| `[W] SlowLog 异步输出突发不阻塞工作线程` | 设置阈值为 `0` 并连续突发记录 `2048` 条慢日志后立即析构 | 环形队列长度准确截断在容量上限, 超限异步输出按计数丢弃且后台线程优雅退出 |
| `[B] 黑盒 /metrics Histogram 与跨端口对账验收` | 配置 `BLACKBOX_METRICS_PORT` 后向目标实例写入与执行 `EVALSHA` | `/healthz` 返回 `200 ok`, 计数器增量准确, 16 个 Histogram 桶单调且 `+Inf == _count`, 与 `INFO all` 共有指标一致 |
