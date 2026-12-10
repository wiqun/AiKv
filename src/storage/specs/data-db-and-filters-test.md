# storage: DataDB 装配, 异步 GC 过滤器与槽快照 测试说明

本文件对应 [data-db-and-filters.md](./data-db-and-filters.md), 说明 `MetaFilter` / `SubkeyFilter` 过滤策略, `DataDB` 多列族原子提交与崩溃重开, 以及 `Slot` 区间 SST 导出与安全安装的白盒测试场景.

## 1. 测试代码位置与运行命令

- **代码位置**: `src/storage/{filters,data_db,slot_snapshot}.rs` 底部 `#[cfg(test)] mod tests`.
- **按需执行命令**:

```sh
cargo test --lib storage::filters
cargo test --lib storage::data_db
cargo test --lib storage::slot_snapshot
```

## 2. 测试场景清单

| 场景名称 | 测试输入与前置条件 | 预期结果 |
| :--- | :--- | :--- |
| `[W] `MetaFilter` 过期丢弃与损坏保守保留` | 构造永不过期, 未过期, 已过期与截断损坏字节分别调用 `MetaFilter` | 仅已过期记录返回 `Remove`, 其余与损坏记录一律返回 `Keep` |
| `[W] `SubkeyFilter` 跨 CF 判定, 宽限期与父键缓存` | 挂载模拟 `CompactionPointReader`, 构造孤儿, 重建新版本, 覆盖为内联值, 宽限期内/外过期与查询报错场景, 并连续过滤 10 条同键子键 | 孤儿/旧版本/超宽限期返回 `Remove`, 宽限期内与查询报错返回 `Keep`, 10 条同键子键仅触发 1 次跨 CF 点查 |
| `[W] `DataDB` 三 CF 原子批写, 重开持久化与压实 GC` | 写入 `MetaCF`/`SubkeyCF`/`RaftMetaCF`, 验证 `DataSnapshot` 隔离与关闭重开保留; 写入过期及重建孤儿后推进注入时钟执行 `compact_all()` | 跨 CF 写入原子可见且 `BlockCache` 产生命中; 压实后活键保留, 过期元键与三类孤儿 `Subkey` 物理清除 |
| `[W] `DataDB` 共享 `Statistics` 与 `TableCache` 统计` | 写入数据刷盘后对同一键连续点查两次并读取引擎统计与表缓存快照 | `logical_write_bytes`, `wal_written_bytes`, `flush_written_bytes`, `BlockCache` 数据块统计与 `TableCache` 命中/未命中均大于 0 |
| `[W] `Slot` 区间 SST 导出与在线安全替换` | 源 `DataDB` 写入两槽数据后导出 `slot A` SST; 目标 `DataDB` 预置 `slot A` 旧数据与 `slot B` 独立数据并执行 `install_slot_range_from_ssts` | 目标 `slot A` 完整替换为源端新数据 (含集合子键), `slot B` 无损, 且过滤器持续有效 |
| `[W] `scan_range_uncached` 与 `slot_snapshot` 零缓存填充` | 冷 SST 刷盘预热后分别对 `DataDB`, `DataSnapshot`, `OwnedDataSnapshot`, `TxOverlay`, `scan_live_slot_keys` 与 `export_slot_ranges_staged` 执行非缓存扫描, 并以 `scan_range` 作正对照 | 非缓存路径 `BlockCache` 插入增量为 `0` 且覆盖层结果完整; 正对照 `scan_range` 正常填充 `BlockCache` |
