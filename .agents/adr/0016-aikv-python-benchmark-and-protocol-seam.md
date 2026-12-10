---
status: Accepted
date: 2026-12-10
components: [blackbox]
related: [0014-unified-target-seam-and-observable-resilience]
supersedes: 0009-retire-local-benchmark-for-lab-campaign
superseded_by:
reason:
---

# ADR-0016: 纯协议自研 Python 六阶段黑盒性能测试与监控联动

## 1. 问题与背景

此前性能基准依赖独立 `lab` 仓库, 把 Docker 容器启停, 宿主机清盘, SSH 采样与压测执行耦合在一起, 而 `aikv/.agents/tests/benchmark/` 处于停用状态; 同时 `ops-tools` 已经承接了部署模板与 OpenObserve/Grafana 观测栈. 另一方面, 原 `.agents/tests/adr/` 与 `.agents/tests/GLOSSARY.md` 与仓根文档体系形成双轨嵌套.

## 2. 最终决策

1. **回归主仓纯协议黑盒性能测试**:
   - 删除 `.agents/tests/adr/` 与 `.agents/tests/GLOSSARY.md`, 历史决策与术语统一收口仓根 `.agents/adr/` 与 `GLOSSARY.md`;
   - 在 `.agents/tests/benchmark/` 实现纯协议驱动的六阶段可插拔性能测试套件 (`Preflight -> Seed -> Warmup -> Measure -> Report -> Cleanup`), 彻底移除 SSH 与容器部署运维耦合 (部署统一由 `ops-tools/databases/` 负责).
2. **自研多进程非阻塞 Python 发压器与 Seam**:
   - 抽象 `LoadDriver` 接口接缝, 首期提供 `PythonAsyncDriver`: 使用 `multiprocessing` 绕开 GIL, 每进程基于 `selectors` 非阻塞复用 raw RESP2 Socket, 自动支持单机与 Cluster (`CLUSTER SLOTS`) 多主并发路由;
   - 内置发压端 CPU 采样, 超过 `80%` 自动标记饱和预警防止误判服务端瓶颈.
3. **监控联动与本地报告对比**:
   - 支持可选抓取 HTTP `/metrics` 差值 (不支持时自动降级 `INFO`) 与拼装带精确 `from`/`to` 毫秒时间窗的 Grafana 面板直达链接;
   - 实测报告输出至 `.gitignore` 忽略目录 `.agents/tests/benchmark/reports/<timestamp>-<label>.md` 与 `reports/raw/<timestamp>-<label>.json`, 支持 `compare` 任意多份 JSON 横向对比.

## 3. 否决的备选方案

- **备选方案 A: 继续在 `lab` 中混装部署与压测**:
  - **放弃原因**: 与 `ops-tools` 部署职责重复, 且换环境调试成本高.
- **备选方案 B: 直接使用 `redis-py` 多线程写发压器**:
  - **放弃原因**: Python GIL 与对象封装开销会把发压端吞吐锁死, 无法压出 `AiKv` 真实服务端能力.

## 4. 影响与妥协代价

- **获得收益**: 零外部二进制与零部署耦合, 本地/集群/对比引擎 (`Kvrocks`) 开箱即测, 且与监控面板形成精确时间窗闭环.
- **妥协与限制**: 极限 `P=16` 多节点场景下若 Python 发压端触发 `> 80%` CPU 饱和预警, 需通过 `LoadDriver` Seam 扩展外部原生发压器.
