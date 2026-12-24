---
status: Accepted
date: 2026-12-24
components: [storage, common]
related:
  - 0002-dual-db-and-three-cf-storage-layout
  - 0017-cluster-hotpath-buffered-rpc-and-group-coalescing
supersedes:
superseded_by:
reason:
---

# ADR-0023: DataDB 分层压缩与最底层 Zstd 评估

## 1. 问题与背景

`DataDB::build_cf_descriptors` 原先把 `L0/L1` 固定为 `None`, 把 `L2..L6` 全部写死为 `cfg.compression` (默认 `Lz4`), 未利用 `AiDb` 已有的 `compression_per_level` 与可选 `Zstd` 能力. LSM 动态层模式下数据会很快进入 `Lmax`, 底部层是磁盘占用与快照传输的主要来源; 因此评估 `L0-L1 None / L2..L(max-1) Lz4 / Lmax Zstd` 是否能以低写热路径成本换取磁盘节省.

约束: 默认 `CompressionType::Zstd` 需要构建启用 `zstd` feature; 不改变 `RaftMetaCF`/`RaftLogDB` 高频写路径; 冷读 P99 与小工作集不能明显回退; 未达到收益/回归门槛时默认保持 `Lz4`, 仅提供显式配置.

## 2. 最终决策

1. **配置与层策略**: `StorageConfig` 新增 `bottommost_compression`, 默认 `Lz4`; 校验 `compression` 与 `bottommost_compression` 的 `Zstd` feature 门控; `Cargo.toml` 默认 feature 启用 `zstd` 以便运维可显式配置 `Zstd` 而无需改动构建脚本.
2. **按实际层数生成压缩向量**: `build_cf_descriptors` 从 `ColumnFamilyOptions::default().max_levels` 生成 `per_level_compression`: `L0-L1 = None`, `L2..L(max-1) = cfg.compression`, `Lmax = cfg.bottommost_compression`; 仅作用于 `MetaCF`/`SubkeyCF`, `RaftMetaCF` 保持原 `compression` 配置.
3. **默认保持 Lz4, Zstd 作为显式 opt-in**: 116 实测底部压实输出从 LZ4 `8.35 MB` 降至 Zstd `5.80 MB` (`-30.5%`, 快照传输底部 SST 同量级节省), 写 stall 均为 0; 但冷 L6 读出现明显回退 (`GET P1 42.4k -> 28.1k`, P99 `1.43 -> 2.13ms`; `GET P16 383k -> 339k`, P99 `2.13 -> 4.93ms`), 因此不切换默认配置, 保留 `bottommost_compression = "zstd"` 供磁盘成本优先且可接受冷读代价的场景显式启用.

## 3. 否决的备选方案

- **备选方案 A: 直接默认 Lmax Zstd**:
  - **放弃原因**: 冷读 L6 解压延迟显著回退, 未通过 `小工作集与冷读吞吐/P99 无显著回退` 验收门槛; 默认应先安全再按场景 opt-in.
- **备选方案 B: L0/L1 也启用压缩**:
  - **放弃原因**: 热层写放大与读路径 CPU 增加, 与当前热写目标冲突; 保留 `None`.
- **备选方案 C: 对所有 CF 包括 `RaftMetaCF` 应用底部 Zstd / 仅对 RaftLogDB 关闭**:
  - **放弃原因**: RaftMetaCF/RaftLogDB 高频小写入与共识延迟敏感, 不引入额外压缩/解压成本.
- **备选方案 D: 仅在内部集群模板默认打开 Zstd**:
  - **放弃原因**: 当前 116 冷读 P99 回退明显, 未证明对生产读延迟安全; 先提供显式配置与测量依据.

## 4. 影响与妥协代价

- **正面收益**: 提供按层压缩能力与默认编译 Zstd 支持; 在可接受冷读代价的磁盘容量场景下, Lmax SST/快照体积可减少约 `30%` (底部压实输出), 需按工作集和 BlockCache 命中率选择.
- **妥协与限制**: 默认仍为 Lz4, 短期磁盘收益不自动兑现; 若未来业务磁盘成本优先, 可在 `StorageConfig` 显式设置 `bottommost_compression = "zstd"` 并复测冷读 P99; 启用 `zstd` 默认 feature 会增加少量构建/二进制体积, 但避免运行时缺 feature 的配置失败.
