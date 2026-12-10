---
status: Superseded
date: 2026-12-03
components: [blackbox]
related: []
supersedes:
superseded_by: 0016-aikv-python-benchmark-and-protocol-seam
reason:
---

# ADR-0009: 停用本仓性能脚本, 吞吐只认 lab CampaignSpec

## 1. 问题与背景

`.agents/tests/benchmark/` 与 `lab` 的 `CampaignSpec` 各写一份吞吐数字. 前者并发是 `16` 或 `50`, 报告落在本地忽略目录, 不能和 `Kvrocks` 的冻结基线对照. `.agents/tests/adr/0003` 仍把这套脚本定为性能验收入口.

## 2. 最终决策

1. 删除 `benchmark/` 下的 Python 跑分器. 目录只保留停用说明.
2. 吞吐只认 `lab` 的 `CampaignSpec`. 单机新方案是 `v3`, 在 `v2` 的阶段上增加一条权重为 `0` 的 `ATOM.EXEC`.
3. `functional/` 与 `resilience/` 继续留在本仓.

## 3. 否决的备选方案

- **备选方案 A: 两套性能脚本并行**:
  - **放弃原因**: 同一命令会得到两套不可比的 QPS, 报告无法进入 `lab/reports`.

## 4. 影响与妥协代价

- **获得收益**: 性能数字只有一个入口.
- **妥协与限制**: `.agents/tests/adr/0003` 里关于本仓性能脚本的决定以本文为准. 集群跑分不在这次范围内.
