//! 节点级物理隔离 `RaftLogDB`, 单线程有序 `LogIoWorker` 与每组独立锁热尾缓存 (`GroupCache`).

use std::collections::BTreeMap;
use std::fmt::Debug;
use std::io;
use std::ops::{Bound, RangeBounds};
use std::path::Path;
use std::sync::Arc;

use aidb::{
    BlockCache, ColumnFamilyDescriptor, ColumnFamilyHandle, ColumnFamilyOptions, CompressionType,
    DB, DBSharedResources, DEFAULT_CF_NAME, DbOptions, FileSystem, ReadOptions, TableCache,
    WriteBufferManager,
};
use openraft::EntryPayload;
use openraft::entry::RaftEntry;
use openraft::storage::{IOFlushed, LogState, RaftLogReader, RaftLogStorage};
use parking_lot::RwLock;
use rustc_hash::FxHashMap;
use tokio::sync::oneshot;

use super::durable_barrier::DurableApplyBarrier;
use crate::cluster::types::{
    ClusterEntry, ClusterLogId, ClusterTypeConfig, ClusterVote, GroupId, META_GROUP_ID,
    RaftPayload, decode_bin, encode_bin,
};
use crate::common::{ClusterConfig, Result};

const TAG_VOTE: u8 = 0x01;
const TAG_PURGED: u8 = 0x02;
const TAG_COMMITTED: u8 = 0x03;
pub(super) const TAG_ENTRY: u8 = 0x10;

#[path = "raft_log_cache.rs"]
mod cache;
#[path = "raft_log_worker.rs"]
mod worker;

use cache::GroupCache;
use worker::{LogIoCmd, LogIoWorker};

type GroupCacheHandle = Arc<RwLock<GroupCache>>;
type CacheMap = Arc<RwLock<FxHashMap<GroupId, GroupCacheHandle>>>;

pub(super) fn encode_meta_key(group_id: GroupId, tag: u8) -> Vec<u8> {
    let mut k = Vec::with_capacity(9);
    k.extend_from_slice(&group_id.to_be_bytes());
    k.push(tag);
    k
}

pub(super) fn encode_entry_key(group_id: GroupId, index: u64) -> Vec<u8> {
    let mut k = Vec::with_capacity(17);
    k.extend_from_slice(&group_id.to_be_bytes());
    k.push(TAG_ENTRY);
    k.extend_from_slice(&index.to_be_bytes());
    k
}

pub(super) fn io_err(err: impl std::fmt::Display) -> io::Error {
    io::Error::other(err.to_string())
}

/// `RaftLogDB` 精简观测快照.
#[derive(Debug, Clone, Default)]
pub struct RaftLogMetrics {
    pub storage: aidb::StorageMetrics,
    pub block_cache_usage_bytes: usize,
    pub write_buffer_manager_used_bytes: usize,
    pub wal_written_bytes: u64,
    pub write_stall_count: u64,
    pub group_cache_entries: usize,
    pub group_cache_bytes: usize,
    pub barrier_flush_batches: u64,
    pub barrier_flush_failures: u64,
    pub barrier_pending_purges: usize,
    pub barrier_max_applied_durable_lag: u64,
}

/// 节点级物理隔离共识日志实例 (`RaftLogDB`), 独占写缓冲与块缓存, 可选共享 `TableCache`.
pub struct RaftLogDB {
    db: Arc<DB>,
    cf: ColumnFamilyHandle,
    block_cache: Arc<BlockCache>,
    wbm: Arc<WriteBufferManager>,
    caches: CacheMap,
    worker: LogIoWorker,
    barrier: Option<DurableApplyBarrier>,
}

impl RaftLogDB {
    #[cfg(test)]
    pub fn open(
        dir: impl AsRef<Path>,
        cfg: &ClusterConfig,
        shared_table_cache: Option<Arc<TableCache>>,
    ) -> Result<Self> {
        Self::open_with_barrier(dir, cfg, shared_table_cache, None)
    }

    #[cfg(test)]
    pub(crate) fn open_with_barrier(
        dir: impl AsRef<Path>,
        cfg: &ClusterConfig,
        shared_table_cache: Option<Arc<TableCache>>,
        barrier: Option<DurableApplyBarrier>,
    ) -> Result<Self> {
        Self::open_with_barrier_and_fs(dir, cfg, shared_table_cache, barrier, None)
    }

    pub(crate) fn open_with_barrier_and_fs(
        dir: impl AsRef<Path>,
        cfg: &ClusterConfig,
        shared_table_cache: Option<Arc<TableCache>>,
        barrier: Option<DurableApplyBarrier>,
        fs: Option<Arc<dyn FileSystem>>,
    ) -> Result<Self> {
        let block_cache = BlockCache::with_capacity(cfg.raft_block_cache_bytes, None);
        let wbm = Arc::new(WriteBufferManager::new(cfg.raft_write_buffer_bytes, true));
        let resources = DBSharedResources {
            block_cache: Some(Arc::clone(&block_cache)),
            table_cache: shared_table_cache,
            write_buffer_manager: Some(Arc::clone(&wbm)),
        };
        let cf_opts = ColumnFamilyOptions {
            write_buffer_size: cfg.raft_write_buffer_bytes,
            // Raft 日志是顺序追加且短生命周期的数据, Bloom 主要服务点查, 这里无收益.
            // 保留快速 Lz4: 116 实测关闭压缩会使 RaftLog SST 字节膨胀 3.8x-6.2x 且无稳定吞吐收益.
            compression: CompressionType::Lz4,
            bloom_false_positive_rate: 0.0,
            ..ColumnFamilyOptions::default()
        };
        let default_opts = DbOptions::default();
        let preallocate = cfg.raft_wal_preallocate_bytes;
        let max_wal_size = if preallocate > 0 {
            preallocate
        } else {
            default_opts.max_wal_size
        };
        let db_opts = DbOptions {
            fs,
            wal_preallocate_size: preallocate,
            max_wal_size,
            ..default_opts
        };
        let db = Arc::new(DB::open_cf_with_resources(
            dir,
            db_opts,
            vec![ColumnFamilyDescriptor::new(DEFAULT_CF_NAME, cf_opts)],
            resources,
        )?);
        let cf = db.default_cf_handle();
        let caches: CacheMap = Arc::new(RwLock::new(FxHashMap::default()));
        let coalesce = cfg.effective_raft_log_coalesce();
        let worker = LogIoWorker::start(
            Arc::clone(&db),
            cf.clone(),
            Arc::clone(&caches),
            coalesce,
            cfg.raft_sync_log,
        )?;
        Ok(Self {
            db,
            cf,
            block_cache,
            wbm,
            caches,
            worker,
            barrier,
        })
    }

    pub fn metrics_snapshot(&self) -> RaftLogMetrics {
        let st = self.db.statistics().snapshot();
        let write_stall_count: u64 = st.write_stall_counts.iter().sum();
        let caches = self.caches.read();
        let group_cache_entries = caches.values().map(|c| c.read().len()).sum();
        let group_cache_bytes = caches.values().map(|c| c.read().bytes()).sum();
        let barrier = self
            .barrier
            .as_ref()
            .map_or_else(super::durable_barrier::BarrierStats::default, |b| b.stats());
        RaftLogMetrics {
            storage: self.db.storage_metrics(),
            block_cache_usage_bytes: self.block_cache.usage_bytes(),
            write_buffer_manager_used_bytes: self.wbm.memory_usage(),
            wal_written_bytes: st.wal_written_bytes,
            write_stall_count,
            group_cache_entries,
            group_cache_bytes,
            barrier_flush_batches: barrier.flush_batches,
            barrier_flush_failures: barrier.flush_failures,
            barrier_pending_purges: barrier.pending_purges,
            barrier_max_applied_durable_lag: barrier.max_applied_durable_lag,
        }
    }

    fn cache_for(&self, group_id: GroupId) -> GroupCacheHandle {
        if let Some(c) = self.caches.read().get(&group_id) {
            return Arc::clone(c);
        }
        let mut guard = self.caches.write();
        Arc::clone(
            guard
                .entry(group_id)
                .or_insert_with(|| Arc::new(RwLock::new(GroupCache::default()))),
        )
    }

    pub fn group_log_store(self: &Arc<Self>, group_id: GroupId) -> GroupLogStore {
        GroupLogStore {
            group_id,
            cache: self.cache_for(group_id),
            db: Arc::clone(self),
            barrier: self.barrier.clone(),
        }
    }

    pub fn flush(&self) -> Result<()> {
        self.db.flush_cf(&self.cf)?;
        Ok(())
    }

    pub(crate) async fn purge_group_all(&self, group_id: GroupId) -> Result<()> {
        if let Some(barrier) = self.barrier.clone()
            && barrier.is_enabled()
        {
            tokio::task::spawn_blocking(move || barrier.flush_group_latest(group_id))
                .await
                .map_err(|e| crate::common::Error::Cluster(e.to_string()))?
                .map_err(|e| crate::common::Error::Cluster(e.to_string()))?;
        }
        let (done, rx) = oneshot::channel();
        self.worker
            .send(LogIoCmd::PurgeGroupAll { group_id, done })
            .await
            .map_err(|e| crate::common::Error::Cluster(e.to_string()))?;
        rx.await
            .map_err(|_| crate::common::Error::Cluster("log io worker dropped".into()))?
            .map_err(|e| crate::common::Error::Cluster(e.to_string()))
    }

    async fn execute_physical_purge(
        &self,
        group_id: GroupId,
        cache: GroupCacheHandle,
        log_id: ClusterLogId,
    ) -> io::Result<()> {
        let meta_key = encode_meta_key(group_id, TAG_PURGED);
        let meta_val = encode_bin(&log_id).map_err(io_err)?;
        let (done, rx) = oneshot::channel();
        self.worker
            .send(LogIoCmd::Purge {
                group_id,
                cache,
                upto_idx: log_id.index(),
                meta_key,
                meta_val,
                done,
            })
            .await
            .map_err(|_| io::Error::other("log io worker stopped"))?;
        rx.await
            .map_err(|_| io::Error::other("log io worker dropped"))?
    }
}

/// 单个共识组在共享 `RaftLogDB` 上的命名空间化日志读写句柄, 持有组独立热尾缓存锁.
#[derive(Clone)]
pub struct GroupLogStore {
    group_id: GroupId,
    cache: GroupCacheHandle,
    db: Arc<RaftLogDB>,
    barrier: Option<DurableApplyBarrier>,
}

impl GroupLogStore {
    fn read_meta<T: serde::de::DeserializeOwned>(&self, tag: u8) -> io::Result<Option<T>> {
        let raw = self
            .db
            .db
            .get_cf(
                &ReadOptions::default(),
                &self.db.cf,
                &encode_meta_key(self.group_id, tag),
            )
            .map_err(io_err)?;
        match raw {
            Some(bytes) => decode_bin(&bytes).map(Some).map_err(io_err),
            None => Ok(None),
        }
    }

    fn last_entry_log_id(&self) -> io::Result<Option<ClusterLogId>> {
        {
            let c = self.cache.read();
            if let Some((_, entry)) = c.entries.last_key_value() {
                return Ok(Some(entry.log_id()));
            }
        }
        let start = encode_entry_key(self.group_id, 0);
        let end = encode_entry_key(self.group_id, u64::MAX);
        let mut iter = self
            .db
            .db
            .iter_cf(&self.db.cf, ReadOptions::default())
            .map_err(io_err)?;
        iter.seek(&end);
        if !iter.valid() {
            iter.seek_to_last();
        } else if iter.key() > end.as_slice() {
            iter.prev();
        }
        if iter.valid() && iter.key() >= start.as_slice() && iter.key() <= end.as_slice() {
            let entry: ClusterEntry = decode_bin(iter.value()).map_err(io_err)?;
            return Ok(Some(entry.log_id()));
        }
        iter.status().map_err(io_err)?;
        Ok(None)
    }

    fn read_range_from_disk_and_cache(
        &self,
        start_idx: u64,
        end_idx: u64,
    ) -> io::Result<Vec<ClusterEntry>> {
        let start_key = encode_entry_key(self.group_id, start_idx);
        let end_key = encode_entry_key(self.group_id, end_idx);
        let mut iter = self
            .db
            .db
            .iter_cf(&self.db.cf, ReadOptions::default())
            .map_err(io_err)?;
        iter.seek(&start_key);
        let mut merged = BTreeMap::new();
        while iter.valid() && iter.key() <= end_key.as_slice() {
            let entry: ClusterEntry = decode_bin(iter.value()).map_err(io_err)?;
            merged.insert(entry.index(), entry);
            iter.next();
        }
        iter.status().map_err(io_err)?;
        {
            let c = self.cache.read();
            for (&idx, entry) in c.entries.range(start_idx..=end_idx) {
                merged.insert(idx, entry.clone());
            }
        }
        Ok(merged.into_values().collect())
    }
}

impl RaftLogReader<ClusterTypeConfig> for GroupLogStore {
    async fn try_get_log_entries<RB: RangeBounds<u64> + Clone + Debug>(
        &mut self,
        range: RB,
    ) -> std::result::Result<Vec<<ClusterTypeConfig as openraft::RaftTypeConfig>::Entry>, io::Error>
    {
        let start_idx = match range.start_bound() {
            Bound::Included(&s) => s,
            Bound::Excluded(&s) => s.saturating_add(1),
            Bound::Unbounded => 0,
        };
        let (end_idx, bounded) = match range.end_bound() {
            Bound::Included(&e) => (e, true),
            Bound::Excluded(&e) if e > 0 => (e - 1, true),
            Bound::Excluded(_) => return Ok(Vec::new()),
            Bound::Unbounded => (u64::MAX, false),
        };
        if start_idx > end_idx {
            return Ok(Vec::new());
        }
        if bounded && let Some(hit) = self.cache.read().try_get_range(start_idx, end_idx) {
            return Ok(hit);
        }
        let this = self.clone();
        tokio::task::spawn_blocking(move || this.read_range_from_disk_and_cache(start_idx, end_idx))
            .await
            .map_err(io_err)?
    }

    async fn read_vote(&mut self) -> std::result::Result<Option<ClusterVote>, io::Error> {
        let this = self.clone();
        tokio::task::spawn_blocking(move || this.read_meta(TAG_VOTE))
            .await
            .map_err(io_err)?
    }
}

impl RaftLogStorage<ClusterTypeConfig> for GroupLogStore {
    type LogReader = Self;

    async fn get_log_state(
        &mut self,
    ) -> std::result::Result<LogState<ClusterTypeConfig>, io::Error> {
        let this = self.clone();
        tokio::task::spawn_blocking(move || {
            let last_purged_log_id: Option<ClusterLogId> = this.read_meta(TAG_PURGED)?;
            let last_log_id = match this.last_entry_log_id()? {
                Some(id) => Some(id),
                None => last_purged_log_id,
            };
            Ok(LogState {
                last_purged_log_id,
                last_log_id,
            })
        })
        .await
        .map_err(io_err)?
    }

    async fn get_log_reader(&mut self) -> Self::LogReader {
        self.clone()
    }

    async fn save_vote(&mut self, vote: &ClusterVote) -> std::result::Result<(), io::Error> {
        let key = encode_meta_key(self.group_id, TAG_VOTE);
        let val = encode_bin(vote).map_err(io_err)?;
        let (tx, rx) = oneshot::channel();
        self.db
            .worker
            .send(LogIoCmd::SaveVote { key, val, done: tx })
            .await?;
        rx.await.map_err(io_err)?
    }

    async fn save_committed(
        &mut self,
        committed: Option<ClusterLogId>,
    ) -> std::result::Result<(), io::Error> {
        let key = encode_meta_key(self.group_id, TAG_COMMITTED);
        let val = postcard::to_extend(&committed, Vec::with_capacity(32))
            .map_err(|e| io_err(format!("postcard encode error: {e}")))?;
        self.db.worker.save_committed(self.group_id, key, val);
        Ok(())
    }

    async fn read_committed(&mut self) -> std::result::Result<Option<ClusterLogId>, io::Error> {
        let this = self.clone();
        tokio::task::spawn_blocking(move || {
            match this.read_meta::<Option<ClusterLogId>>(TAG_COMMITTED)? {
                Some(v) => Ok(v),
                None => Ok(None),
            }
        })
        .await
        .map_err(io_err)?
    }

    async fn append<I>(
        &mut self,
        entries: I,
        callback: IOFlushed<ClusterTypeConfig>,
    ) -> std::result::Result<(), io::Error>
    where
        I: IntoIterator<Item = <ClusterTypeConfig as openraft::RaftTypeConfig>::Entry>
            + openraft::OptionalSend,
        I::IntoIter: openraft::OptionalSend,
    {
        let items: Vec<ClusterEntry> = entries.into_iter().collect();
        let mut kvs = Vec::with_capacity(items.len());
        for entry in &items {
            let key = encode_entry_key(self.group_id, entry.index());
            let payload_len = match &entry.payload {
                EntryPayload::Normal(RaftPayload::DataBatch(raw)) => raw.len(),
                _ => 64,
            };
            let val =
                postcard::to_extend(entry, Vec::with_capacity(payload_len.saturating_add(64)))
                    .map_err(|e| io_err(format!("postcard encode error: {e}")))?;
            kvs.push((key, val));
        }
        let max_index = items.last().map(RaftEntry::index);
        if !items.is_empty() {
            self.cache.write().insert_batch(&items);
        }
        self.db
            .worker
            .send(LogIoCmd::Append {
                cache: Arc::clone(&self.cache),
                kvs,
                max_index,
                callback,
            })
            .await?;
        Ok(())
    }

    async fn truncate_after(
        &mut self,
        last_log_id: Option<ClusterLogId>,
    ) -> std::result::Result<(), io::Error> {
        let start_idx = last_log_id.map_or(0, |id| id.index() + 1);
        let (tx, rx) = oneshot::channel();
        self.db
            .worker
            .send(LogIoCmd::TruncateAfter {
                group_id: self.group_id,
                cache: Arc::clone(&self.cache),
                start_idx,
                done: tx,
            })
            .await?;
        rx.await.map_err(io_err)?
    }

    async fn purge(&mut self, log_id: ClusterLogId) -> std::result::Result<(), io::Error> {
        if let Some(barrier) = self.barrier.clone()
            && barrier.is_enabled()
        {
            let (tx, rx) = tokio::sync::oneshot::channel();
            let enqueued = if self.group_id == META_GROUP_ID {
                barrier.enqueue_meta_purge(tx)
            } else {
                barrier.enqueue_group_purge(self.group_id, log_id.index(), tx)
            };
            if enqueued {
                if let Ok(handle) = tokio::runtime::Handle::try_current() {
                    let db = Arc::clone(&self.db);
                    let group_id = self.group_id;
                    let cache = Arc::clone(&self.cache);
                    handle.spawn(async move {
                        match rx.await {
                            Ok(Ok(())) => {
                                if let Err(err) =
                                    db.execute_physical_purge(group_id, cache, log_id).await
                                {
                                    tracing::error!(
                                        error = %err,
                                        group_id,
                                        "deferred raft log purge failed; logs retained"
                                    );
                                }
                            }
                            Ok(Err(err)) => {
                                tracing::error!(
                                    error = %err,
                                    group_id,
                                    "durable barrier flush failed; raft logs retained"
                                );
                            }
                            Err(_) => {
                                tracing::error!(
                                    group_id,
                                    "durable barrier closed; raft logs retained"
                                );
                            }
                        }
                    });
                    return Ok(());
                }
                // 非常规无运行时上下文: 保持语义等待持久化后立即回收.
                rx.await.map_err(io_err)?.map_err(io_err)?;
                let group_id = self.group_id;
                let cache = Arc::clone(&self.cache);
                return self
                    .db
                    .execute_physical_purge(group_id, cache, log_id)
                    .await;
            }
            // 协调线程不可用时的保守回退: 同步完成持久化后再回收日志.
            let group_id = self.group_id;
            let upto_index = log_id.index();
            tokio::task::spawn_blocking(move || {
                if group_id == META_GROUP_ID {
                    barrier.flush_meta()
                } else {
                    barrier.flush_group_until(group_id, upto_index)
                }
            })
            .await
            .map_err(io_err)?
            .map_err(io_err)?;
        }
        let group_id = self.group_id;
        let cache = Arc::clone(&self.cache);
        self.db
            .execute_physical_purge(group_id, cache, log_id)
            .await
    }
}

#[cfg(test)]
#[path = "raft_log_db_tests.rs"]
mod tests;
