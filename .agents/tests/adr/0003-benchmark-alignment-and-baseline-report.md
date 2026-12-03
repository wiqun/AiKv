---
status: Superseded
date: 2026-12-01
components: [blackbox]
related: [0002-unified-target-seam-and-observable-resilience]
supersedes:
superseded_by: 0009-retire-local-benchmark-for-lab-campaign
reason:
---

# ADR-0003: 性能基准预热采样, 双驱动分工与五节 BASELINE 报告规范

## 1. 问题与背景

在服务端性能验收与重构对比阶段, 若性能基准缺乏正式采样前的稳态预热, 丢弃外部驱动的 `P99` 尾延迟列, 缺少 `1.5 MiB` 稀疏 `ChunkedString` 与 `ZADD`/`ZREM` 尾延迟等关键业务场景, 且输出格式脱离 `doc-as-code` 五节 `BASELINE.md` 模板与多图 SVG 对比, 便无法客观判定重构后是否消除了尾延迟毛刺与集群吞吐衰减.

## 2. 最终决策

1. **维持纯 Python (`uv`) 套件与双驱动分工**:
   - `[PG]` 通用高吞吐场景 (`SET`, `GET`, `HSET`, `ZADD`, `P=1` 与 `P=16`) 优先调用 `redis-benchmark`, 正式计时前先执行 1 轮丢弃结果的预热轮, 并解析完整 `--csv` 输出的 `QPS`, `P50` 与 `P99` 延迟;
   - `[PB]` 业务专项场景 (`EVALSHA` 多 Key 状态机, `ZADD`/`ZREM` 尾延迟, `1.5 MiB` `ChunkedString` 局部读写, `JSON.UPDATE`/`ATOM.EXEC`) 由 Python 多线程采样器驱动, 每线程先完成预热次数再采集 `QPS`, `P50`, `P99`, `P999`, 受管模式下同时采样 `/proc/<pid>/status` 峰值 `RSS`.
2. **统一 `TargetAdapter` 对照与五节 `BASELINE.md` 输出**:
   - 支持无外部基线时以 `standalone` 为基线对照 `cluster`, 或通过 `--baseline HOST:PORT` 对照外部实例 (外部基线不支持 `JSON.*`/`ATOM.EXEC` 时显式跳过不中断全套);
   - 报告严格按 `doc-as-code` 五节 `BASELINE.md` 模板输出, 第 4 节强制披露单机 `storage.sync_wal = false` 与集群 `RaftLogDB fdatasync` 的落盘语义差异; `render_charts.py` 同步生成通用倍率, 业务倍率与核心 `P99` 三张 SVG 矢量图.

## 3. 否决的备选方案

- **备选方案 A: 将 `benchmark/` 重写为独立 Rust 二进制**:
  - **放弃原因**: 会在 `.agents/tests/` 内引入 Python 与 Rust 两套并行工具链, 而当前 `[PG]` 已由 C 实现的 `redis-benchmark` 承接高并发压测, `[PB]` 焦点在服务端尾延迟与分块 I/O, Python 采样器已可满足需求且更易维护.
- **备选方案 B: 全部场景仅使用 Python 客户端跑分**:
  - **放弃原因**: 单进程 Python 客户端在高并发流水线 (`P=16`) 下容易受 GIL 限制, 无法打满服务端常规吞吐上限.

## 4. 影响与妥协代价

- **获得收益**: 基准报告与 `doc-as-code` 模板完全对齐, 补齐了 `ROADMAP.md` 关注的大值局部读写与尾延迟毛刺观测面, 且支持灵活横向对照.
- **妥协与限制**: `P999` 尾延迟仅在 `[PB]` Python 采样器中输出 (`redis-benchmark --csv` 原生最高提供 `P99` 与 `Max`); 横向对照原生 Redis/Valkey 时文档事务专项会标记跳过.
