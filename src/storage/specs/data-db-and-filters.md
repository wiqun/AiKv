# storage: DataDB 装配, 异步 GC 过滤器与槽快照规约

定义 `DataDB` 三列族生命周期, 显式缓存资源注入, `MetaFilter` / `SubkeyFilter` 压实过滤策略以及 `Slot` 区间外部 SST 导入导出契约. 对应测试见 [data-db-and-filters-test.md](./data-db-and-filters-test.md).

## 1. 核心流程与边界

```mermaid
flowchart LR
    Open["DataDB::open 显式注入 BlockCache/TableCache/WriteBufferManager"] --> CFs["MetaCF=default(0), SubkeyCF=subkey, RaftMetaCF=raft_meta"]
    CFs --> MetaF["MetaFilter: 过期即删, 损坏保守保留"]
    CFs --> SubF["SubkeyFilter: 跨CF查 MetaCF + 5分钟宽限期"]
    CFs --> Snap["DataSnapshot / export_slot_ranges_staged"]
    Snap -->|"MetaCF 范围删 -> SubkeyCF 导入 -> MetaCF 导入"| Install["install_slot_range_from_ssts"]
```

- **默认列族绑定 `MetaCF`**: `MetaCF` 固定使用 `aidb::DEFAULT_CF_NAME` (`cf_id = 0`), 确保 `SubkeyFilter` 启动即可确定 `MetaCF` 标识, 不依赖开库后动态回填.
- **显式缓存与统计注入**: `DataDB::open` 必须构造共享 `Statistics` 与 `BlockCache`, `TableCache`, `WriteBufferManager`, 并经 `DB::open_cf_with_resources` 同步注入 `BlockCache` 与 `DB`, 杜绝无块缓存退化或缓存统计缺失; `hot_cache_bytes > 0` 时同时装配有界语义热键缓存.
- **I/O 后端注入与降级**: `IoRuntime::build` 按 `StorageConfig::io_backend` 构造 `PosixFs`/`DirectIoFs`/`IoUringFs` 并通过 `DbOptions::fs` 注入 `DataDB`; `direct`/`io_uring` 仅对 `.sst` 只读句柄尝试 `O_DIRECT`, 打开或对齐读失败时逐文件切换缓冲读并累计回退计数, WAL/Manifest 与持久化同步语义始终透传 `PosixFs`; `IoRuntime` 暴露配置后端, 实际后端, 队列深度与 `IoStatsSnapshot`.
- **分层压缩策略**: `MetaCF`/`SubkeyCF` 使用 `compression_per_level` 按实际 `max_levels` 生成: `L0 = None`, `L1..L(max-1) = compression` (默认 `Lz4`), `Lmax = bottommost_compression` (默认 `Lz4`; 显式设为 `Zstd` 时需 `zstd` feature). `L1` 开启 `Lz4` 后 `bench-host` 实测业务数据盘由 `1,047.8 MiB` 降至 `375.4 MiB` (`-64.2%`, 较 Kvrocks `674.8 MiB` 低 `44.4%`); 单机 `RaftMetaCF` 不启用底部 Zstd.
- **本地 WAL 模式与持久化屏障配合**: `DataDB::open_with_wal_mode(dir, cfg, true)` 以 `DbOptions::use_wal = false` 打开集群状态机存储且所有写入设置 `disable_wal = true`; `wal_disabled()` 暴露当前模式; `flush_data_cfs()` 仅刷盘 `MetaCF`/`SubkeyCF`, `flush_raft_meta_cf()` 刷盘 `RaftMetaCF`, `flush_all_cfs()` 刷盘全部存活列族, 供上层 `DurableApplyBarrier` 先持久化业务数据再推进 `RaftMetaCF` 应用位点.
- **热键缓存失效与快照旁路**: `StoreView for DataDB` 的点查与批量点查在启用缓存时先查 `HotKeyCache` 并按代际保护回填; `apply_batch`/`apply_batch_owned`/`write_raw_batch_with_invalidation` 与外部 SST 导入在写入成功后对 `Put` 执行写穿 `UpdateIfPresent` (已缓存条目原地更新或超限淘汰), 对 `Delete` 精确失效, 对 `DeleteRange`/范围导入清空受影响列族; `DataSnapshot`/`OwnedDataSnapshot` 显式转发 `multi_get_pinned` 并保持同一快照序列视图, 与扫描路径一同绕过热缓存.
- **安全安装不丢过滤器**: `install_slot_range_from_ssts` 全程在在线 `DataDB` 内执行, 先按 `[slot, slot+1)` 在 `MetaCF` 写入范围删除, 再按「先 `SubkeyCF` 后 `MetaCF`」导入外部 SST, 绝不关闭目录或丢弃 `CompactionFilter`.

## 2. 过滤器与 `DataDB` 接口

```rust
pub struct MetaFilter { /* 可注入时钟 */ }
pub struct SubkeyFilter { /* meta_cf_id = 0 + 可注入时钟 + 宽限期 */ }
pub struct DataDB { /* 封装 aidb::DB, 三 CF 句柄, BlockCache 与 TableCache */ }
pub struct DataSnapshot<'a> { /* 封装 aidb::Snapshot 与 CF 句柄, 实现 StoreView */ }
pub struct StagedSlotRangeFiles {
    pub slot_start: u16,
    pub slot_end: u16,
    pub meta_file: Option<(String, u32)>,
    pub subkey_file: Option<(String, u32)>,
}
```

- **`MetaFilter`**: 解析 `9 B` `MetaHeader`; 若 `expire_ms > 0 && now_ms >= expire_ms` 返回 `FilterDecision::Remove`, 其余 (含损坏头) 保守返回 `FilterDecision::Keep`.
- **`SubkeyFilter`**: 解析 `Subkey` 后经 `CompactionPointReader::get_cf(meta_cf_id, meta_key)` 点查 `MetaCF` (复用单线程局部父键缓存):
  - 跨 CF 查询失败或父键字节损坏 -> 保守 `Keep`;
  - 父键缺失, 非集合/分块类型或 `version` 不匹配 -> 立即 `Remove`;
  - 父键 `expire_ms > 0 && now_ms >= expire_ms + grace_ms` (`grace_ms = 300_000`) -> `Remove`, 宽限期内 `Keep` 以防并发 `EXPIRE` 续期竞态.
- **`DataDB` 核心方法**: `open`, `open_with_wal_mode`, `wal_disabled`, `apply_batch(&self, batch: &StorageBatch, sync: bool)`, `apply_batch_owned`, `write_raw_batch`, `write_raw_batch_with_invalidation`, `snapshot(&self) -> DataSnapshot<'_>`, `flush_all`, `flush_all_cfs`, `flush_data_cfs`, `flush_raft_meta_cf`, `compact_all`, `ingest_external_sst`, `delete_files_in_range`, `export_slot_ranges_staged(...)`, `install_slot_range_from_ssts(...)`, `append_slot_range_deletes(...)`, `unload_slot_ranges_ssts(...)`, `scan_live_slot_keys(...)`, `block_cache_stats()`, `hot_cache_stats()`, `io_runtime()`, `file_system()`, `statistics_snapshot()`, `table_cache_stats()`.
