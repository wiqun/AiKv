---
status: Accepted
date: 2026-12-07
components: [common, server]
related: [0011]
supersedes:
superseded_by:
reason:
---

# ADR-0012: 轻量只读 HTTP `/metrics` 与慢日志结构化 JSON 观测 Seam

## 1. 问题与背景

[ADR-0011](./0011-info-observability-alignment.md) 已将 `ServerMetrics` 与 `AiDb` 存储指标暴露至 RESP `INFO` 13 分段, 但持续化时序监控与面板排障仍存在以下缺口:
- `INFO` 为纯文本快照, 按命令延迟 (`Commandstats`/`Latencystats`) 与 `# AiDb` 多维指标 (`cf`, `level`, `kind`, `op`) 需要外置解析脚本轮询转换, 维护脆弱;
- `SLOWLOG GET` 依赖定时轮询, 高并发写入下容易漏采或重复, 无法直接对接日志流检索;
- 宿主机级 OTel Collector Agent 需要标准的 Prometheus Pull 端点与 Docker 服务发现接口, 以支持同机单实例与多节点集群的零配置接入.

## 2. 最终决策

1. **可选只读 HTTP `/metrics` + `/healthz` 端点**: 在 `ServerConfig` 新增 `metrics_bind: Option<String>` (CLI 对应 `--metrics-bind <ADDR>`, 默认 `None` 关闭), 仅引入纯 Safe Rust 极薄 HTTP 响应层 `server/metrics_http.rs`, 直接读取 `ServerMetrics::snapshot()` 与 `DataDB::{statistics_snapshot, storage_metrics}` 渲染 Prometheus/OpenMetrics 文本 (`aikv_*` 与 `aidb_*`), **零新增外部 crate 与重型遥测 SDK**.
2. **Pull 模式反压隔离**: `/metrics` 仅在收到抓包请求时按需格式化只读快照, 对命令热路径零阻塞, 且监控端异常或不可达时对 `AiKv` 进程零反压影响.
3. **慢日志结构化 JSON 输出**: 在 `SlowLog::maybe_record` 命中阈值写入环形队列时, 同步向 `stderr` 输出一行固定字段的结构化 JSON (`event: "aikv_slowlog"`), 供容器日志采集器 (`filelog`) 无遗漏地推入日志系统.

## 3. 否决的备选方案

- **备选方案 A: 维护外置 `INFO` + `SLOWLOG` 轮询 Exporter**:
  - **放弃原因**: 需额外维护独立部署容器与脆弱的文本解析规则, 且 `SLOWLOG GET` 轮询在高频慢查询场景下存在丢漏与重复问题.
- **备选方案 B: 在内核热路径集成 OpenTelemetry Push SDK**:
  - **放弃原因**: 引入大量重型异步/gRPC 依赖, 且主动 Push 模式在监控中心抖动时会消耗额外内存与重试线程, 存在反噬尾延迟的风险.

## 4. 影响与妥协代价

- **获得收益**: 与 OTel Collector `prometheus` (`docker_sd`) + `filelog` 无缝对接; 同机单实例, 双实例及 3/6 节点集群可自动发现与摘除, 零修改热路径锁行为.
- **妥协与限制**: 启用 `--metrics-bind` 时会额外占用一个管理 TCP 端口; `/metrics` 保持无状态只读, 不承担动态配置修改职责.
