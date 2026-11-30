//! 节点级物理隔离 `RaftLogDB` 与专用异步攒批刷盘线程 (`LogSyncWriter`).

use std::collections::VecDeque;
use std::fmt::Debug;
use std::io;
use std::ops::{Bound, RangeBounds};
use std::path::Path;
use std::sync::Arc;
use std::thread::{self, JoinHandle};

use aidb::{
    BlockCache, ColumnFamilyDescriptor, ColumnFamilyHandle, ColumnFamilyOptions, DB,
    DBSharedResources, DEFAULT_CF_NAME, DbOptions, ReadOptions, TableCache, WriteBatch,
    WriteBufferManager, WriteOptions,
};
use openraft::entry::RaftEntry;
use openraft::storage::{IOFlushed, LogState, RaftLogReader, RaftLogStorage};
use parking_lot::{Condvar, Mutex};

use crate::cluster::types::{
    ClusterEntry, ClusterLogId, ClusterTypeConfig, ClusterVote, GroupId, decode_bin, encode_bin,
};
use crate::common::{ClusterConfig, Result};

const TAG_VOTE: u8 = 0x01;
const TAG_PURGED: u8 = 0x02;
const TAG_COMMITTED: u8 = 0x03;
const TAG_ENTRY: u8 = 0x10;

struct SyncQueue {
    pending: VecDeque<IOFlushed<ClusterTypeConfig>>,
    closed: bool,
}

struct LogSyncWriter {
    queue: Arc<(Mutex<SyncQueue>, Condvar)>,
    handle: Option<JoinHandle<()>>,
}

impl LogSyncWriter {
    fn start(db: Arc<DB>) -> Result<Self> {
        let queue = Arc::new((
            Mutex::new(SyncQueue {
                pending: VecDeque::new(),
                closed: false,
            }),
            Condvar::new(),
        ));
        let q = Arc::clone(&queue);
        let handle = thread::Builder::new()
            .name("aikv-raft-log".into())
            .spawn(move || sync_writer_loop(db, q))
            .map_err(|e| crate::common::Error::Io(io::Error::other(e)))?;
        Ok(Self {
            queue,
            handle: Some(handle),
        })
    }

    fn enqueue(&self, cb: IOFlushed<ClusterTypeConfig>) {
        let (lock, cvar) = &*self.queue;
        let mut guard = lock.lock();
        guard.pending.push_back(cb);
        cvar.notify_one();
    }
}

impl Drop for LogSyncWriter {
    fn drop(&mut self) {
        let (lock, cvar) = &*self.queue;
        {
            let mut guard = lock.lock();
            guard.closed = true;
            cvar.notify_all();
        }
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn sync_writer_loop(db: Arc<DB>, queue: Arc<(Mutex<SyncQueue>, Condvar)>) {
    let (lock, cvar) = &*queue;
    loop {
        let batch: Vec<IOFlushed<ClusterTypeConfig>> = {
            let mut guard = lock.lock();
            while guard.pending.is_empty() && !guard.closed {
                cvar.wait(&mut guard);
            }
            if guard.closed && guard.pending.is_empty() {
                return;
            }
            guard.pending.drain(..).collect()
        };
        let sync_res = db
            .sync_wal()
            .map_err(|e| io::Error::other(format!("raft wal sync failed: {e}")));
        for cb in batch {
            let res = match &sync_res {
                Ok(()) => Ok(()),
                Err(err) => Err(io::Error::new(err.kind(), err.to_string())),
            };
            cb.io_completed(res);
        }
    }
}

/// 节点级物理隔离共识日志实例 (`RaftLogDB`), 独占写缓冲与块缓存, 可选共享 `TableCache`.
pub struct RaftLogDB {
    db: Arc<DB>,
    cf: ColumnFamilyHandle,
    sync_writer: LogSyncWriter,
}

impl RaftLogDB {
    pub fn open(
        dir: impl AsRef<Path>,
        cfg: &ClusterConfig,
        shared_table_cache: Option<Arc<TableCache>>,
    ) -> Result<Self> {
        let block_cache = BlockCache::with_capacity(cfg.raft_block_cache_bytes, None);
        let wbm = Arc::new(WriteBufferManager::new(cfg.raft_write_buffer_bytes, true));
        let resources = DBSharedResources {
            block_cache: Some(block_cache),
            table_cache: shared_table_cache,
            write_buffer_manager: Some(wbm),
        };
        let cf_opts = ColumnFamilyOptions {
            write_buffer_size: cfg.raft_write_buffer_bytes,
            ..ColumnFamilyOptions::default()
        };
        let db = Arc::new(DB::open_cf_with_resources(
            dir,
            DbOptions::default(),
            vec![ColumnFamilyDescriptor::new(DEFAULT_CF_NAME, cf_opts)],
            resources,
        )?);
        let cf = db.default_cf_handle();
        let sync_writer = LogSyncWriter::start(Arc::clone(&db))?;
        Ok(Self {
            db,
            cf,
            sync_writer,
        })
    }

    pub fn group_log_store(self: &Arc<Self>, group_id: GroupId) -> GroupLogStore {
        GroupLogStore {
            group_id,
            db: Arc::clone(self),
        }
    }

    pub fn flush(&self) -> Result<()> {
        self.db.flush_cf(&self.cf)?;
        Ok(())
    }
}

/// 单个共识组在共享 `RaftLogDB` 上的命名空间化日志读写句柄.
#[derive(Clone)]
pub struct GroupLogStore {
    group_id: GroupId,
    db: Arc<RaftLogDB>,
}

impl GroupLogStore {
    fn meta_key(&self, tag: u8) -> Vec<u8> {
        let mut k = Vec::with_capacity(9);
        k.extend_from_slice(&self.group_id.to_be_bytes());
        k.push(tag);
        k
    }

    fn entry_key(&self, index: u64) -> Vec<u8> {
        let mut k = Vec::with_capacity(17);
        k.extend_from_slice(&self.group_id.to_be_bytes());
        k.push(TAG_ENTRY);
        k.extend_from_slice(&index.to_be_bytes());
        k
    }

    fn read_meta<T: serde::de::DeserializeOwned>(&self, tag: u8) -> io::Result<Option<T>> {
        let raw = self
            .db
            .db
            .get_cf(&ReadOptions::default(), &self.db.cf, &self.meta_key(tag))
            .map_err(io_err)?;
        match raw {
            Some(bytes) => decode_bin(&bytes).map(Some).map_err(io_err),
            None => Ok(None),
        }
    }

    fn write_meta<T: serde::Serialize>(&self, tag: u8, val: &T, sync: bool) -> io::Result<()> {
        let bytes = encode_bin(val).map_err(io_err)?;
        let mut wb = WriteBatch::with_capacity(1);
        wb.put_cf(&self.db.cf, &self.meta_key(tag), &bytes);
        let wo = WriteOptions {
            sync,
            disable_wal: false,
            no_slowdown: false,
        };
        self.db.db.write(&wo, wb).map_err(io_err)
    }

    fn last_entry_log_id(&self) -> io::Result<Option<ClusterLogId>> {
        let start = self.entry_key(0);
        let end = self.entry_key(u64::MAX);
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
        let end_key = match range.end_bound() {
            Bound::Included(&e) => self.entry_key(e),
            Bound::Excluded(&e) if e > 0 => self.entry_key(e - 1),
            Bound::Excluded(_) => return Ok(Vec::new()),
            Bound::Unbounded => self.entry_key(u64::MAX),
        };
        let start_key = self.entry_key(start_idx);
        if start_key > end_key {
            return Ok(Vec::new());
        }

        let db = Arc::clone(&self.db);
        tokio::task::spawn_blocking(move || {
            let mut iter = db
                .db
                .iter_cf(&db.cf, ReadOptions::default())
                .map_err(io_err)?;
            iter.seek(&start_key);
            let mut out = Vec::new();
            while iter.valid() && iter.key() <= end_key.as_slice() {
                out.push(decode_bin(iter.value()).map_err(io_err)?);
                iter.next();
            }
            iter.status().map_err(io_err)?;
            Ok(out)
        })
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
        let this = self.clone();
        let v = *vote;
        tokio::task::spawn_blocking(move || this.write_meta(TAG_VOTE, &v, true))
            .await
            .map_err(io_err)?
    }

    async fn save_committed(
        &mut self,
        committed: Option<ClusterLogId>,
    ) -> std::result::Result<(), io::Error> {
        let this = self.clone();
        tokio::task::spawn_blocking(move || this.write_meta(TAG_COMMITTED, &committed, false))
            .await
            .map_err(io_err)?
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
        let items: Vec<_> = entries.into_iter().collect();
        let this = self.clone();
        tokio::task::spawn_blocking(move || {
            let mut wb = WriteBatch::with_capacity(items.len());
            for entry in items {
                let key = this.entry_key(entry.index());
                let val = encode_bin(&entry).map_err(io_err)?;
                wb.put_cf(&this.db.cf, &key, &val);
            }
            let wo = WriteOptions {
                sync: false,
                disable_wal: false,
                no_slowdown: false,
            };
            this.db.db.write(&wo, wb).map_err(io_err)?;
            this.db.sync_writer.enqueue(callback);
            Ok(())
        })
        .await
        .map_err(io_err)?
    }

    async fn truncate_after(
        &mut self,
        last_log_id: Option<ClusterLogId>,
    ) -> std::result::Result<(), io::Error> {
        let start_idx = last_log_id.map_or(0, |id| id.index() + 1);
        let this = self.clone();
        tokio::task::spawn_blocking(move || {
            let start_key = this.entry_key(start_idx);
            let end_key = this.entry_key(u64::MAX);
            let mut iter = this
                .db
                .db
                .iter_cf(&this.db.cf, ReadOptions::default())
                .map_err(io_err)?;
            iter.seek(&start_key);
            let mut keys = Vec::new();
            while iter.valid() && iter.key() <= end_key.as_slice() {
                keys.push(iter.key().to_vec());
                iter.next();
            }
            iter.status().map_err(io_err)?;
            if keys.is_empty() {
                return Ok(());
            }
            let mut wb = WriteBatch::with_capacity(keys.len());
            // 逆序删除尾部防空洞
            for k in keys.iter().rev() {
                wb.delete_cf(&this.db.cf, k);
            }
            let wo = WriteOptions {
                sync: true,
                disable_wal: false,
                no_slowdown: false,
            };
            this.db.db.write(&wo, wb).map_err(io_err)
        })
        .await
        .map_err(io_err)?
    }

    async fn purge(&mut self, log_id: ClusterLogId) -> std::result::Result<(), io::Error> {
        let this = self.clone();
        tokio::task::spawn_blocking(move || {
            this.write_meta(TAG_PURGED, &log_id, true)?;
            let start_key = this.entry_key(0);
            let end_key = this.entry_key(log_id.index());
            let mut iter = this
                .db
                .db
                .iter_cf(&this.db.cf, ReadOptions::default())
                .map_err(io_err)?;
            iter.seek(&start_key);
            let mut wb = WriteBatch::new();
            while iter.valid() && iter.key() <= end_key.as_slice() {
                wb.delete_cf(&this.db.cf, iter.key());
                iter.next();
            }
            iter.status().map_err(io_err)?;
            if !wb.is_empty() {
                let wo = WriteOptions {
                    sync: true,
                    disable_wal: false,
                    no_slowdown: false,
                };
                this.db.db.write(&wo, wb).map_err(io_err)?;
            }
            Ok(())
        })
        .await
        .map_err(io_err)?
    }
}

fn io_err(err: impl std::fmt::Display) -> io::Error {
    io::Error::other(err.to_string())
}

#[cfg(test)]
mod tests {
    use openraft::vote::RaftLeaderId;
    use tempfile::tempdir;

    use super::*;
    use crate::cluster::types::ClusterLeaderId;
    use crate::common::AiKvConfig;

    #[tokio::test]
    async fn clu_log_01_batch_sync_truncate_purge_and_reopen() {
        let dir = tempdir().expect("tmp");
        let cfg = AiKvConfig::for_testing().cluster;
        let log_db = Arc::new(RaftLogDB::open(dir.path(), &cfg, None).expect("open"));
        let mut g1 = log_db.group_log_store(1);

        let vote = ClusterVote::new(1, 1);
        g1.save_vote(&vote).await.expect("vote");
        assert_eq!(g1.read_vote().await.expect("read vote"), Some(vote));

        let mut wb = WriteBatch::new();
        for i in 1..=5 {
            let entry = ClusterEntry::new_blank(ClusterLogId::new(ClusterLeaderId::new(1, 1), i));
            let val = encode_bin(&entry).expect("enc");
            wb.put_cf(&log_db.cf, &g1.entry_key(i), &val);
        }
        log_db
            .db
            .write(&WriteOptions::default(), wb)
            .expect("write");
        log_db.db.sync_wal().expect("sync_wal");

        g1.truncate_after(Some(ClusterLogId::new(ClusterLeaderId::new(1, 1), 3)))
            .await
            .expect("truncate");
        g1.purge(ClusterLogId::new(ClusterLeaderId::new(1, 1), 1))
            .await
            .expect("purge");

        let state = g1.get_log_state().await.expect("state");
        assert_eq!(state.last_purged_log_id.expect("purged").index(), 1);
        assert_eq!(state.last_log_id.expect("last").index(), 3);
        let got = g1.try_get_log_entries(2..=3).await.expect("range");
        assert_eq!(got.len(), 2);

        drop(g1);
        drop(log_db);
        let reopened = Arc::new(RaftLogDB::open(dir.path(), &cfg, None).expect("reopen"));
        let mut g1_b = reopened.group_log_store(1);
        assert_eq!(g1_b.read_vote().await.expect("vote2"), Some(vote));
        assert_eq!(
            g1_b.get_log_state()
                .await
                .expect("state2")
                .last_log_id
                .expect("last2")
                .index(),
            3
        );
    }
}
