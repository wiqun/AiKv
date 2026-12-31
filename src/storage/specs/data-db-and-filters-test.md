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
| `[W] 无本地 WAL 模式跳过本地 WAL 并依赖显式刷盘` | 以 `open_with_wal_mode(..., true)` 打开 `DataDB`, 写入三列族批次后仅执行 `flush_data_cfs` 并重开, 再单独执行 `flush_raft_meta_cf` 并重开 | 写入不产生本地 WAL 字节与 WAL 文件; `flush_data_cfs` 后业务列族重开可见而 `RaftMetaCF` 未刷盘数据不可见; 追加并刷盘 `RaftMetaCF` 后标记可见 |
| `[W] 热键缓存读穿透与提交失效` | 启用热缓存后经 `apply_batch`, `apply_batch_owned`, `raw batch`, `DeleteRange` 变更键值, 并结合 `multi_get_pinned`, 快照读与大值写入 | 命中与未命中统计准确, 更新后绝不返回旧值, 范围删除清空列族条目, 快照保持历史版本, 大值跳过缓存且原始批写保守清空缓存 |
| `[W] 快照 `multi_get_pinned` 转发与历史隔离` | 写入两个键后持有 `DataSnapshot` 与 `OwnedDataSnapshot`, 更新活库两键再分别执行 `multi_get_pinned` | 两个快照均返回旧值且顺序/缺失项精确, 活库 `multi_get_pinned` 返回新值 |
| `[W] Direct I/O 与 io_uring 后端 SST 多键读` | 分别以 `io_backend=direct` 与 `io_backend=io_uring`, `io_queue_depth=8` 打开 `DataDB`, 写入 128 个 `SubkeyCF` 记录并刷盘重开后执行 `multi_get_pinned` | 返回键值完全一致; 适配器统计到 SST 仅打开一次, 批量读调用与请求数递增; `io_uring` 可用时 batch/request 计数递增, 不可用时 `io_uring_fallbacks` 递增且 degraded 有效后端为 `direct_sync` |
| `[W] I/O 后端装配与默认 Posix` | 分别以默认配置, `direct`, `io_uring` 调用 `IoRuntime::build` | 默认 `posix` 后端有效名 `posix` 且统计为零; `direct`/`io_uring` 配置后端名与队列深度正确, `io_uring` 不可用时有效后端降级为 `direct_sync` |
| `[W] DataDB 分层压缩策略` | 构造 `StorageConfig` (`compression=Lz4`, `bottommost_compression=Zstd`) 调用 `build_cf_descriptors` | `MetaCF`/`SubkeyCF` 的 `compression_per_level` 为 `L0-L1 None`, 中间层 `Lz4`, `Lmax Zstd`; `RaftMetaCF` 不使用分层覆盖 |
