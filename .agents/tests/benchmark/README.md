# 性能基准测试

本目录提供零部署/SSH 耦合的纯协议自研 Python 多进程非阻塞性能测试套件 (`Preflight -> Seed -> Warmup -> Measure -> Report -> Cleanup`), 支持单机, `Cluster` 自动路由, 横向对比外部 `Kvrocks`/`Redis` 实例, 以及联动 Grafana 面板与 HTTP `/metrics`.

- **报告约定**: 每次运行输出至本地 `.gitignore` 忽略目录 `.agents/tests/benchmark/reports/<timestamp>-<label>.md` 与 `reports/raw/<timestamp>-<label>.json`, 支持 `compare` 任意多份 JSON 横向对比.

## 1. 六阶段可插拔与监控联动

1. **Preflight**: `PING`, 自动探测 `CLUSTER SLOTS` 与 `JSON.*`/`ATOM.EXEC` 能力 (不支持的扩展场景自动记 `SKIP` 而不中断全套); 集群模式下按全部独立槽段轮询交错构造覆盖全部 `DataGroup` 的 `(endpoint, tag)` 配对路由表.
2. **Seed (可选)**: 按场景向去重节点预加载 Lua 脚本并向全部分片标签灌入底库 (`--skip-seed` 可复用已有数据).
3. **Warmup (可选)**: 支持 `fixed` 固定时长与 `steady` 滑动窗口收敛检测 (`QPS` 极差 `<= 5%`).
4. **Measure**: 多进程 + `selectors` 非阻塞 raw RESP2 发压, 内置发压端 CPU `>= 80%` 饱和预警; 饱和阶段的 QPS 仅反映压测端上限, 容量对比需扩大发压进程可用 CPU 核数并单独标注新口径.
5. **Report**: 采集起止 `/metrics` 差值 (含写放大, `WAL`/Flush/Compaction 字节, 进程 RSS 与 cgroup 内存, `BlockCache`/热键缓存命中率与读 `P50/P99/P99.9`; 无 `/metrics` 时回退 `INFO`) 并生成带精确 `from`/`to` 时间窗的 Grafana 面板直达链接.
6. **Cleanup (可配)**: 默认 `--cleanup prefix` 安全按前缀 `SCAN` + `DEL` 清理 (也支持 `flush` 与 `none`).

## 2. 执行命令

```sh
# 1. 列出场景与运行冒烟/通用/业务压测
uv run --project .agents/tests python .agents/tests/benchmark/cli.py list --profile generic
uv run --project .agents/tests python .agents/tests/benchmark/cli.py run --host 127.0.0.1 --port 6379 --profile smoke --label dev
uv run --project .agents/tests python .agents/tests/benchmark/cli.py run --host 127.0.0.1 --port 6379 --metrics-url http://127.0.0.1:9190/metrics --grafana-url http://127.0.0.1:3000 --profile generic --label aikv

# 2. 横向对比多份 JSON 报告
uv run --project .agents/tests/benchmark/cli.py compare .agents/tests/benchmark/reports/raw/<ts1>-aikv.json .agents/tests/benchmark/reports/raw/<ts2>-kvrocks.json
```

## 3. 场景清单 (`generic` + `business`)

| 场景名称 | 对应命令 / 负载模型 | 适用范围 |
| :--- | :--- | :--- |
| `[PG] SET/GET/HSET/HGET/ZADD/ZRANGEBYSCORE/DEL` | 通用基础命令与 `P=16` 流水线, 80/20 与 50/50 混合读写 | 全引擎通用 |
| `[PB] EVALSHA 轻/重 Lua` | 计数器脚本与 `cjson`+`ZADD` 复合状态机脚本 | 全引擎通用 |
| `[PB] HMGET x10 / HGETALL / HDEL / ZREM` | 大集合多字段读取与破坏性删除 | 全引擎通用 |
| `[PB] 1.5MiB GETRANGE/SETRANGE / SETBIT` | 大 Value 稀疏局部偏移读写与 4K 位图置位 | 全引擎通用 |
| `[PB] JSON.SET / JSON.GET 投影 / ATOM.EXEC` | 文档路径读写与同槽多文档原子批 (`Unsupported` 自动跳过) | `AiKv` 扩展 |
