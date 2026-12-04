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
- **显式缓存与统计注入**: `DataDB::open` 必须构造共享 `Statistics` 与 `BlockCache`, `TableCache`, `WriteBufferManager`, 并经 `DB::open_cf_with_resources` 同步注入 `BlockCache` 与 `DB`, 杜绝无块缓存退化或缓存统计缺失.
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
- **`DataDB` 核心方法**: `open`, `apply_batch(&self, batch: &StorageBatch, sync: bool)`, `snapshot(&self) -> DataSnapshot<'_>`, `flush_all(&self)`, `compact_all(&self)`, `export_slot_ranges_staged(...)`, `install_slot_range_from_ssts(...)`, `append_slot_range_deletes(...)`, `unload_slot_ranges_ssts(...)`, `scan_live_slot_keys(...)`, `block_cache_stats()`, `statistics_snapshot()`, `table_cache_stats()`.
