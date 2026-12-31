# storage: 同步读写视图, 事务覆盖层与稀疏脏段缓存 测试说明

本文件对应 [view-overlay-and-segments.md](./view-overlay-and-segments.md), 说明 `StorageBatch` 编解码, `TxOverlay` 正反向归并扫描与回滚, 以及 `SegmentCache` 稀疏分块读写的白盒测试场景.

## 1. 测试代码位置与运行命令

- **代码位置**: `src/storage/{batch,view,segment_cache}.rs` 底部 `#[cfg(test)] mod tests`.
- **按需执行命令**:

```sh
cargo test --lib storage::batch
cargo test --lib storage::view
cargo test --lib storage::segment_cache
```

## 2. 测试场景清单

| 场景名称 | 测试输入与前置条件 | 预期结果 |
| :--- | :--- | :--- |
| `[W] `StorageBatch` 混合操作二进制编解码往返` | 构造含跨 `CfKind` `Put`, `Delete`, `DeleteRange` 的批量执行 `encode` -> `decode`, 并注入截断与非法标签 | 合法批量完整往返还原, 损坏或截断载荷返回 `Err(Error::Codec(_))` |
| `[W] `TxOverlay` 读穿, 覆盖, 抑制与正反向归并扫描` | 在内存 `StoreView` 上交替执行 `put`/`delete`, 执行正反向 `scan_range`/`scan_range_uncached` 与提前终止 `visitor`, 并测试丢弃 `TxOverlay`, 保存点提交/回滚 | 读与扫描精确反映覆盖与删除语义, `into_batch()` 合并同键最后一次写入, 丢弃/回滚不留任何副作用并保留已提交条目 |
| `[W] `TxOverlay` 直写索引覆盖层读己写/扫描归并与截断回滚` | 通过 `new_direct_indexed` 写入覆盖与删除并读取批内新值, 执行正反向 `scan_range`, 追加两条操作后 `truncate_to` 回滚到此前操作数; 直接 `Direct` 模式截断校验 `approx_write_bytes` | 批内读取与正反向扫描结果精确匹配, 删除抑制基底旧值, 截断后操作数/索引/估算字节恢复且 `into_batch()` 仅含保留操作 |
| `[W] `TxOverlay::new_direct_tracked` 只读统计` | 在开启 `ServerMetrics` 下经直写跟踪覆盖层读写命中/缺失/过期/错型 MetaCF 键 | keyspace hits/misses 与 `ReadLookupView` 原口径一致, 过期与无效 MetaHeader 计为 miss 且不写覆盖层 |
| `[W] `SegmentCache` 稀疏空洞读取, 局部修改与全零块清理` | 在 `1.5 MiB` 偏移写入 `12 B` 数据, 跨分块 `read_range`/`write_range`, 并将脏块全部归零后 `flush_into` | 未写入空洞零写盘返回全 `0`, 局部写仅产生受影响 `4 KiB` 脏块 `Put`, 全零脏块刷回产出 `Delete` |
