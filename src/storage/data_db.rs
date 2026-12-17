//! `DataDB` 三列族装配 (`MetaCF`, `SubkeyCF`, `RaftMetaCF`), 显式缓存注入与 `DataSnapshot`.

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::AtomicU64;

use aidb::{
    BlockCache, CacheStats, ColumnFamilyDescriptor, ColumnFamilyHandle, ColumnFamilyOptions, DB,
    DBIterator, DBSharedResources, DEFAULT_CF_ID, DEFAULT_CF_NAME, DbOptions,
    IngestExternalFileOptions, ReadOptions, SliceTransform, Snapshot, Statistics, StatsSnapshot,
    TableCache, WriteBatch, WriteBufferManager, WriteOptions,
};
use bytes::Bytes;

use crate::common::{Result, StorageConfig};
use crate::storage::batch::{CfKind, EncodedStorageOp, StorageBatch, StorageOp};
use crate::storage::filters::{MetaFilter, SubkeyFilter};
use crate::storage::view::{ScanVisitor, StoreView};

pub const SUBKEY_CF_NAME: &str = "subkey";
pub const RAFT_META_CF_NAME: &str = "raft_meta";

pub struct DataDB {
    db: DB,
    meta_cf: ColumnFamilyHandle,
    subkey_cf: ColumnFamilyHandle,
    raft_meta_cf: ColumnFamilyHandle,
    block_cache: Arc<BlockCache>,
    table_cache: Arc<TableCache>,
    write_buffer_manager: Arc<WriteBufferManager>,
    sync_wal_default: bool,
}

pub struct DataSnapshot<'a> {
    snap: Snapshot,
    db: &'a DataDB,
}

/// 持有 `Arc<DataDB>` 所有权的持久化快照视图, 可安全跨线程传递.
#[derive(Clone)]
pub struct OwnedDataSnapshot {
    snap: Snapshot,
    db: Arc<DataDB>,
}

impl DataDB {
    pub fn open(dir: impl AsRef<Path>, cfg: &StorageConfig) -> Result<Self> {
        Self::open_inner(dir, cfg, None)
    }

    pub fn open_with_clock(
        dir: impl AsRef<Path>,
        cfg: &StorageConfig,
        clock: Arc<AtomicU64>,
    ) -> Result<Self> {
        Self::open_inner(dir, cfg, Some(clock))
    }

    fn open_inner(
        dir: impl AsRef<Path>,
        cfg: &StorageConfig,
        clock: Option<Arc<AtomicU64>>,
    ) -> Result<Self> {
        let stats = Arc::new(Statistics::new());
        let block_cache =
            BlockCache::with_capacity(cfg.block_cache_bytes, Some(Arc::clone(&stats)));
        let table_cache = Arc::new(TableCache::new(cfg.table_cache_capacity));
        let wbm = Arc::new(WriteBufferManager::new(
            cfg.write_buffer_manager_bytes,
            true,
        ));
        let resources = DBSharedResources {
            block_cache: Some(Arc::clone(&block_cache)),
            table_cache: Some(Arc::clone(&table_cache)),
            write_buffer_manager: Some(Arc::clone(&wbm)),
        };
        let db_opts = DbOptions {
            max_open_files: cfg.table_cache_capacity,
            statistics: Some(stats),
            ..DbOptions::default()
        };
        let cfs = build_cf_descriptors(cfg, clock);
        let db = DB::open_cf_with_resources(dir, db_opts, cfs, resources)?;
        let meta_cf = db.default_cf_handle();
        let subkey_cf = require_cf(&db, SUBKEY_CF_NAME)?;
        let raft_meta_cf = require_cf(&db, RAFT_META_CF_NAME)?;
        Ok(Self {
            db,
            meta_cf,
            subkey_cf,
            raft_meta_cf,
            block_cache,
            table_cache,
            write_buffer_manager: wbm,
            sync_wal_default: cfg.sync_wal,
        })
    }

    pub(crate) fn cf_handle(&self, cf: CfKind) -> &ColumnFamilyHandle {
        match cf {
            CfKind::Meta => &self.meta_cf,
            CfKind::Subkey => &self.subkey_cf,
            CfKind::RaftMeta => &self.raft_meta_cf,
        }
    }

    pub(crate) fn raw_db(&self) -> &DB {
        &self.db
    }

    pub fn apply_batch(&self, batch: &StorageBatch, sync: bool) -> Result<()> {
        if batch.is_empty() {
            return Ok(());
        }
        let mut wb = WriteBatch::with_capacity(batch.len());
        for op in batch.ops() {
            match op {
                StorageOp::Put { cf, key, value } => wb.put_cf(self.cf_handle(*cf), key, value),
                StorageOp::Delete { cf, key } => wb.delete_cf(self.cf_handle(*cf), key),
                StorageOp::DeleteRange { cf, start, end } => {
                    wb.delete_range_cf(self.cf_handle(*cf), start, end);
                }
            }
        }
        let wo = WriteOptions {
            sync: sync || self.sync_wal_default,
            disable_wal: false,
            no_slowdown: false,
        };
        self.db.write(&wo, wb)?;
        Ok(())
    }

    pub fn new_write_batch(&self, capacity: usize) -> WriteBatch {
        WriteBatch::with_capacity(capacity)
    }

    pub fn push_encoded_op(&self, wb: &mut WriteBatch, op: EncodedStorageOp) {
        match op {
            EncodedStorageOp::Put { cf, key, value } => {
                wb.put_cf_bytes(self.cf_handle(cf), key, value);
            }
            EncodedStorageOp::Delete { cf, key } => {
                wb.delete_cf_bytes(self.cf_handle(cf), key);
            }
            EncodedStorageOp::DeleteRange { cf, start, end } => {
                wb.delete_range_cf_bytes(self.cf_handle(cf), start, end);
            }
        }
    }

    pub fn push_storage_op(&self, wb: &mut WriteBatch, op: StorageOp) {
        match op {
            StorageOp::Put { cf, key, value } => {
                wb.put_cf_bytes(self.cf_handle(cf), Bytes::from(key), Bytes::from(value));
            }
            StorageOp::Delete { cf, key } => {
                wb.delete_cf_bytes(self.cf_handle(cf), Bytes::from(key));
            }
            StorageOp::DeleteRange { cf, start, end } => {
                wb.delete_range_cf_bytes(self.cf_handle(cf), Bytes::from(start), Bytes::from(end));
            }
        }
    }

    pub fn write_raw_batch(&self, wb: WriteBatch, sync: bool) -> Result<()> {
        if wb.is_empty() {
            return Ok(());
        }
        let wo = WriteOptions {
            sync: sync || self.sync_wal_default,
            disable_wal: false,
            no_slowdown: false,
        };
        self.db.write(&wo, wb)?;
        Ok(())
    }

    /// 零拷贝消费 `StorageBatch` 并写入 `AiDb`, 避免 `Vec<u8> -> Bytes` 二次拷贝.
    pub fn apply_batch_owned(&self, batch: StorageBatch, sync: bool) -> Result<()> {
        if batch.is_empty() {
            return Ok(());
        }
        let mut wb = WriteBatch::with_capacity(batch.len());
        for op in batch.into_ops() {
            self.push_storage_op(&mut wb, op);
        }
        self.write_raw_batch(wb, sync)
    }

    pub fn snapshot(&self) -> DataSnapshot<'_> {
        DataSnapshot {
            snap: self.db.snapshot(),
            db: self,
        }
    }

    /// 创建持有 `Arc<DataDB>` 所有权的一致性快照视图, 用于脚本线程池等跨线程读取.
    pub fn owned_snapshot(self: &Arc<Self>) -> OwnedDataSnapshot {
        OwnedDataSnapshot {
            snap: self.db.snapshot(),
            db: Arc::clone(self),
        }
    }

    pub fn flush_all(&self) -> Result<()> {
        self.db.flush_cf(&self.meta_cf)?;
        self.db.flush_cf(&self.subkey_cf)?;
        self.db.flush_cf(&self.raft_meta_cf)?;
        Ok(())
    }

    pub fn compact_all(&self) -> Result<()> {
        self.db.compact_range_cf(&self.meta_cf, None, None)?;
        self.db.compact_range_cf(&self.subkey_cf, None, None)?;
        self.db.compact_range_cf(&self.raft_meta_cf, None, None)?;
        Ok(())
    }

    pub fn ingest_external_sst(&self, cf: CfKind, path: &Path) -> Result<()> {
        self.db.ingest_external_file(
            self.cf_handle(cf),
            &[path.to_path_buf()],
            IngestExternalFileOptions::default(),
        )?;
        Ok(())
    }

    pub fn delete_files_in_range(
        &self,
        cf: CfKind,
        begin_key: &[u8],
        end_key: &[u8],
    ) -> Result<usize> {
        Ok(self
            .db
            .delete_files_in_range_cf(self.cf_handle(cf), begin_key, end_key)?)
    }

    pub fn block_cache_stats(&self) -> CacheStats {
        self.block_cache.stats()
    }

    pub fn statistics_snapshot(&self) -> StatsSnapshot {
        self.db.statistics().snapshot()
    }

    pub fn table_cache_stats(&self) -> CacheStats {
        self.table_cache.stats()
    }

    pub fn table_cache(&self) -> &Arc<TableCache> {
        &self.table_cache
    }

    pub fn block_cache_usage_bytes(&self) -> usize {
        self.block_cache.usage_bytes()
    }

    pub fn write_buffer_manager_used_bytes(&self) -> usize {
        self.write_buffer_manager.memory_usage()
    }

    pub fn table_cache_entries(&self) -> usize {
        self.table_cache.len()
    }

    pub fn storage_metrics(&self) -> aidb::StorageMetrics {
        self.db.storage_metrics()
    }

    pub fn estimate_meta_keys(&self) -> u64 {
        self.db
            .storage_metrics()
            .column_families
            .into_iter()
            .find(|cf| cf.name == "default")
            .map_or(0, |cf| cf.estimate_num_keys)
    }
}

fn require_cf(db: &DB, name: &str) -> Result<ColumnFamilyHandle> {
    db.cf_handle(name).ok_or_else(|| {
        crate::common::Error::Storage(aidb::Error::InvalidState(format!(
            "missing column family {name}"
        )))
    })
}

fn build_cf_descriptors(
    cfg: &StorageConfig,
    clock: Option<Arc<AtomicU64>>,
) -> Vec<ColumnFamilyDescriptor> {
    let meta_filter = match &clock {
        Some(c) => Arc::new(MetaFilter::with_clock(Arc::clone(c))),
        None => Arc::new(MetaFilter::new()),
    };
    let subkey_filter = Arc::new(SubkeyFilter::new(
        DEFAULT_CF_ID,
        cfg.tombstone_grace_secs.saturating_mul(1000),
        clock,
    ));
    let per_level_compression = vec![
        aidb::CompressionType::None,
        aidb::CompressionType::None,
        cfg.compression,
        cfg.compression,
        cfg.compression,
        cfg.compression,
        cfg.compression,
    ];
    let mut meta_opts = ColumnFamilyOptions {
        write_buffer_size: cfg.meta_cf_write_buffer_bytes,
        max_write_buffer_number: 6,
        level0_slowdown_writes_trigger: 20,
        level0_stop_writes_trigger: 36,
        compression: cfg.compression,
        compression_per_level: per_level_compression.clone(),
        periodic_compaction_secs: cfg.periodic_compaction_secs,
        ..ColumnFamilyOptions::default()
    };
    meta_opts.compaction_filter = Some(meta_filter);

    let mut sub_opts = ColumnFamilyOptions {
        write_buffer_size: cfg.subkey_cf_write_buffer_bytes,
        max_write_buffer_number: 6,
        block_size: 4 * 1024,
        level0_slowdown_writes_trigger: 20,
        level0_stop_writes_trigger: 36,
        compression: cfg.compression,
        compression_per_level: per_level_compression,
        periodic_compaction_secs: cfg.periodic_compaction_secs,
        ..ColumnFamilyOptions::default()
    };
    sub_opts.compaction_filter = Some(subkey_filter);
    sub_opts.prefix_extractor = Some(Arc::new(SubkeyPrefixExtractor));

    let raft_opts = ColumnFamilyOptions {
        write_buffer_size: (cfg.meta_cf_write_buffer_bytes / 2).clamp(256 * 1024, 16 * 1024 * 1024),
        compression: cfg.compression,
        ..ColumnFamilyOptions::default()
    };
    vec![
        ColumnFamilyDescriptor::new(DEFAULT_CF_NAME, meta_opts),
        ColumnFamilyDescriptor::new(SUBKEY_CF_NAME, sub_opts),
        ColumnFamilyDescriptor::new(RAFT_META_CF_NAME, raft_opts),
    ]
}

fn build_read_opts(start: &[u8], end: Option<&[u8]>, fill_cache: bool) -> ReadOptions {
    ReadOptions {
        fill_cache,
        verify_checksums: true,
        iterate_lower_bound: Some(Bytes::copy_from_slice(start)),
        iterate_upper_bound: end.map(Bytes::copy_from_slice),
    }
}

fn drive_db_iterator(
    mut iter: DBIterator,
    start: &[u8],
    end: Option<&[u8]>,
    reverse: bool,
    visitor: ScanVisitor<'_>,
) -> Result<()> {
    if reverse {
        iter.seek_to_last();
    } else {
        iter.seek(start);
    }
    while iter.valid() {
        let k = iter.key();
        if !reverse && end.is_some_and(|e| k >= e) {
            break;
        }
        if reverse && k < start {
            break;
        }
        if !visitor(k, iter.value())? {
            break;
        }
        if reverse {
            iter.prev();
        } else {
            iter.next();
        }
    }
    iter.status()?;
    Ok(())
}

/// `SubkeyCF` 前缀提取器: 提取 `[slot: 2B][key_len: 4B][user_key][version: 8B][tag: 1B]` 作为前缀.
struct SubkeyPrefixExtractor;

impl SliceTransform for SubkeyPrefixExtractor {
    fn name(&self) -> &str {
        "aikv.SubkeyPrefixExtractor"
    }

    fn transform<'a>(&self, key: &'a [u8]) -> &'a [u8] {
        if key.len() < 15 {
            return key;
        }
        let key_len = u32::from_be_bytes([key[2], key[3], key[4], key[5]]) as usize;
        let prefix_len = 15usize.saturating_add(key_len);
        if key.len() >= prefix_len {
            &key[..prefix_len]
        } else {
            key
        }
    }

    fn in_domain(&self, key: &[u8]) -> bool {
        if key.len() < 15 {
            return false;
        }
        let key_len = u32::from_be_bytes([key[2], key[3], key[4], key[5]]) as usize;
        key.len() >= 15usize.saturating_add(key_len)
    }
}

impl StoreView for DataDB {
    fn get_pinned(&self, cf: CfKind, key: &[u8]) -> Result<Option<Bytes>> {
        let slice = self
            .db
            .get_pinned_cf(&ReadOptions::default(), self.cf_handle(cf), key)?;
        Ok(slice.map(|s| s.into_bytes()))
    }

    fn multi_get_pinned(&self, cf: CfKind, keys: &[&[u8]]) -> Result<Vec<Option<Bytes>>> {
        let slices =
            self.db
                .multi_get_pinned_cf(&ReadOptions::default(), self.cf_handle(cf), keys)?;
        Ok(slices
            .into_iter()
            .map(|opt| opt.map(|s| s.into_bytes()))
            .collect())
    }

    fn scan_range(
        &self,
        cf: CfKind,
        start: &[u8],
        end: Option<&[u8]>,
        reverse: bool,
        visitor: ScanVisitor<'_>,
    ) -> Result<()> {
        let ro = build_read_opts(start, end, true);
        let iter = self.db.iter_cf(self.cf_handle(cf), ro)?;
        drive_db_iterator(iter, start, end, reverse, visitor)
    }

    fn scan_range_uncached(
        &self,
        cf: CfKind,
        start: &[u8],
        end: Option<&[u8]>,
        reverse: bool,
        visitor: ScanVisitor<'_>,
    ) -> Result<()> {
        let ro = build_read_opts(start, end, false);
        let iter = self.db.iter_cf(self.cf_handle(cf), ro)?;
        drive_db_iterator(iter, start, end, reverse, visitor)
    }
}

fn snapshot_get_pinned(
    db: &DataDB,
    snap: &Snapshot,
    cf: CfKind,
    key: &[u8],
) -> Result<Option<Bytes>> {
    let slice = snap.get_pinned_cf(db.cf_handle(cf), &ReadOptions::default(), key)?;
    Ok(slice.map(|s| s.into_bytes()))
}

#[allow(clippy::too_many_arguments)]
fn snapshot_scan_range(
    db: &DataDB,
    snap: &Snapshot,
    cf: CfKind,
    start: &[u8],
    end: Option<&[u8]>,
    reverse: bool,
    fill_cache: bool,
    visitor: ScanVisitor<'_>,
) -> Result<()> {
    let ro = build_read_opts(start, end, fill_cache);
    let iter = snap.iter_cf(db.cf_handle(cf), ro)?;
    drive_db_iterator(iter, start, end, reverse, visitor)
}

impl StoreView for DataSnapshot<'_> {
    fn get_pinned(&self, cf: CfKind, key: &[u8]) -> Result<Option<Bytes>> {
        snapshot_get_pinned(self.db, &self.snap, cf, key)
    }

    fn scan_range(
        &self,
        cf: CfKind,
        start: &[u8],
        end: Option<&[u8]>,
        reverse: bool,
        visitor: ScanVisitor<'_>,
    ) -> Result<()> {
        snapshot_scan_range(self.db, &self.snap, cf, start, end, reverse, true, visitor)
    }

    fn scan_range_uncached(
        &self,
        cf: CfKind,
        start: &[u8],
        end: Option<&[u8]>,
        reverse: bool,
        visitor: ScanVisitor<'_>,
    ) -> Result<()> {
        snapshot_scan_range(self.db, &self.snap, cf, start, end, reverse, false, visitor)
    }
}

impl StoreView for OwnedDataSnapshot {
    fn get_pinned(&self, cf: CfKind, key: &[u8]) -> Result<Option<Bytes>> {
        snapshot_get_pinned(&self.db, &self.snap, cf, key)
    }

    fn scan_range(
        &self,
        cf: CfKind,
        start: &[u8],
        end: Option<&[u8]>,
        reverse: bool,
        visitor: ScanVisitor<'_>,
    ) -> Result<()> {
        snapshot_scan_range(&self.db, &self.snap, cf, start, end, reverse, true, visitor)
    }

    fn scan_range_uncached(
        &self,
        cf: CfKind,
        start: &[u8],
        end: Option<&[u8]>,
        reverse: bool,
        visitor: ScanVisitor<'_>,
    ) -> Result<()> {
        snapshot_scan_range(
            &self.db, &self.snap, cf, start, end, reverse, false, visitor,
        )
    }
}

#[cfg(test)]
#[path = "data_db_tests.rs"]
mod tests;
