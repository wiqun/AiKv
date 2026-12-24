---
status: Accepted
date: 2026-12-24
components: [cluster, storage]
related:
  - 0022-raft-log-wal-prezero-preallocation
supersedes:
superseded_by:
reason:
---

# ADR-0024: RaftLogDB 关闭 Bloom Filter 并保留 Lz4 压缩

## 1. 问题与背景

`RaftLogDB` 原先使用 `ColumnFamilyOptions::default()`, 使 Raft 日志 SST 同时启用 `Lz4` 压缩与 1% Bloom Filter. Raft 日志是顺序追加且短生命周期的数据, 热尾由 `GroupCache` 覆盖, 点查很少, 因此评估是否同时关闭压缩与 Bloom Filter.

## 2. 最终决策

1. **关闭 Bloom Filter**: `RaftLogDB` 默认列族显式设置 `bloom_false_positive_rate = 0.0`, 避免每次刷盘都构建无收益的 Filter 块.
2. **保留快速 Lz4 压缩**: 显式设置 `compression = CompressionType::Lz4`, 不关闭压缩; 旧 Lz4/Bloom SST 仍按块 Trailer 与属性兼容读取, WAL 强刷, 预零预分配与持久化屏障语义不变.

## 3. 否决的备选方案

- **备选方案 A: 同时设置 `compression = None` 与 Bloom 关闭**:
  - **否决原因**: 116 六节点 RF3 实测中, 关闭压缩使 RaftLog SST 总字节从 `22.5-24.0 MB` 增至 `143.2-146.1 MB` (`4 MiB` 写缓冲) / 从 `28.2-28.4 MB` 增至 `106.7-106.8 MB` (`32 MiB` 默认写缓冲), 放大约 `3.8x-6.2x`; 默认配置下 P1 吞吐约 `34.2k -> 33.0k` 且集群 CPU 约 `73.4s -> 75.7s`, `4 MiB` 配置下 P16 吞吐约 `132.5-144.7k -> 122.5k`, 没有稳定收益且增加磁盘写放大; 因此拒绝关闭 Lz4.
- **备选方案 B: 保持 Bloom 与 Lz4 均不变**:
  - **否决原因**: RaftLogDB 读路径以范围迭代为主, Bloom Filter 构建 CPU/内存为纯额外开销; 只关闭 Bloom 无磁盘放大代价且压测无吞吐回退.

## 4. 影响与妥协代价

- **正面收益**: 去掉 RaftLogDB 每 SST 的 Bloom Filter 构建与常驻内存, 降低刷盘路径开销; 保留 Lz4 后磁盘占用与原有版本同量级, 避免未压缩日志 SST 带来的写放大.
- **妥协与限制**: 点到 RaftLog 元数据的少数冷查询不再享受 Bloom 过滤, 但元数据键数量极少且主要读路径为范围迭代; 若未来日志点查比例显著上升, 再基于指标评估重新启用 Bloom.
