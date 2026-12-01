//! 节点级物理隔离 `RaftLogDB`, 单线程有序 `LogIoWorker` 与每组内存热尾缓存 (`GroupCache`).

use std::collections::{BTreeMap, VecDeque};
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
use parking_lot::{Condvar, Mutex, RwLock};
use rustc_hash::FxHashMap;
use tokio::sync::oneshot;

use crate::cluster::types::{
    ClusterEntry, ClusterLogId, ClusterTypeConfig, ClusterVote, GroupId, decode_bin, encode_bin,
};
use crate::common::{ClusterConfig, Result};

const TAG_VOTE: u8 = 0x01;
const TAG_PURGED: u8 = 0x02;
const TAG_COMMITTED: u8 = 0x03;
const TAG_ENTRY: u8 = 0x10;
const HOT_CACHE_CAP: usize = 256;
const MAX_COALESCE_CMDS: usize = 256;

#[derive(Default)]
struct GroupCache {
    entries: BTreeMap<u64, ClusterEntry>,
    persisted_upto: u64,
    contiguous_from: Option<u64>,
}

impl GroupCache {
    fn insert_batch(&mut self, items: &[ClusterEntry]) {
        let Some(first) = items.first() else {
            return;
        };
        let first_idx = first.index();
        let prev_last = self.entries.last_key_value().map(|(&k, _)| k);
        if let Some(prev) = prev_last
            && first_idx > prev.saturating_add(1)
        {
            self.entries.clear();
            self.contiguous_from = Some(first_idx);
        } else {
            let _ = self.entries.split_off(&first_idx);
            if self.contiguous_from.is_none() {
                self.contiguous_from = Some(first_idx);
            }
        }
        for entry in items {
            self.entries.insert(entry.index(), entry.clone());
        }
    }

    fn on_persisted(&mut self, max_idx: u64) {
        self.persisted_upto = self.persisted_upto.max(max_idx);
        self.evict_old();
    }

    fn evict_old(&mut self) {
        while self.entries.len() > HOT_CACHE_CAP {
            let Some(&first_k) = self.entries.keys().next() else {
                break;
            };
            if first_k > self.persisted_upto {
                break;
            }
            self.entries.remove(&first_k);
        }
        self.contiguous_from = self.entries.keys().next().copied();
    }

    fn on_truncate_after(&mut self, start_idx: u64) {
        let _ = self.entries.split_off(&start_idx);
        if self.persisted_upto >= start_idx {
            self.persisted_upto = start_idx.saturating_sub(1);
        }
        self.contiguous_from = self.entries.keys().next().copied();
    }

    fn on_purge(&mut self, upto_idx: u64) {
        let kept = self.entries.split_off(&(upto_idx.saturating_add(1)));
        self.entries = kept;
        self.persisted_upto = self.persisted_upto.max(upto_idx);
        self.contiguous_from = self.entries.keys().next().copied();
    }

    fn try_get_range(&self, start_idx: u64, end_idx: u64) -> Option<Vec<ClusterEntry>> {
        if start_idx > end_idx {
            return Some(Vec::new());
        }
        let c_from = self.contiguous_from?;
        if c_from > start_idx
            || !self.entries.contains_key(&start_idx)
            || !self.entries.contains_key(&end_idx)
        {
            return None;
        }
        let expected = usize::try_from(end_idx - start_idx + 1).ok()?;
        let out: Vec<ClusterEntry> = self
            .entries
            .range(start_idx..=end_idx)
            .map(|(_, e)| e.clone())
            .collect();
        if out.len() == expected {
            Some(out)
        } else {
            None
        }
    }
}

type CacheMap = Arc<RwLock<FxHashMap<GroupId, GroupCache>>>;

enum LogIoCmd {
    Append {
        group_id: GroupId,
        kvs: Vec<(Vec<u8>, Vec<u8>)>,
        max_index: Option<u64>,
        callback: IOFlushed<ClusterTypeConfig>,
    },
    SaveCommitted {
        group_id: GroupId,
        key: Vec<u8>,
        val: Vec<u8>,
    },
    SaveVote {
        key: Vec<u8>,
        val: Vec<u8>,
        done: oneshot::Sender<io::Result<()>>,
    },
    TruncateAfter {
        group_id: GroupId,
        start_idx: u64,
        done: oneshot::Sender<io::Result<()>>,
    },
    Purge {
        group_id: GroupId,
        upto_idx: u64,
        meta_key: Vec<u8>,
        meta_val: Vec<u8>,
        done: oneshot::Sender<io::Result<()>>,
    },
}

impl LogIoCmd {
    fn is_barrier(&self) -> bool {
        matches!(
            self,
            Self::SaveVote { .. } | Self::TruncateAfter { .. } | Self::Purge { .. }
        )
    }
}

struct IoQueueState {
    pending: VecDeque<LogIoCmd>,
    closed: bool,
}

struct LogIoWorker {
    queue: Arc<(Mutex<IoQueueState>, Condvar)>,
    handle: Option<JoinHandle<()>>,
}

impl LogIoWorker {
    fn start(db: Arc<DB>, cf: ColumnFamilyHandle, caches: CacheMap) -> Result<Self> {
        let queue = Arc::new((
            Mutex::new(IoQueueState {
                pending: VecDeque::new(),
                closed: false,
            }),
            Condvar::new(),
        ));
        let q = Arc::clone(&queue);
        let handle = thread::Builder::new()
            .name("aikv-raft-log".into())
            .spawn(move || io_worker_loop(db, cf, caches, q))
            .map_err(|e| crate::common::Error::Io(io::Error::other(e)))?;
        Ok(Self {
            queue,
            handle: Some(handle),
        })
    }

    fn enqueue(&self, cmd: LogIoCmd) {
        let (lock, cvar) = &*self.queue;
        let mut guard = lock.lock();
        guard.pending.push_back(cmd);
        cvar.notify_one();
    }
}

impl Drop for LogIoWorker {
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

fn io_worker_loop(
    db: Arc<DB>,
    cf: ColumnFamilyHandle,
    caches: CacheMap,
    queue: Arc<(Mutex<IoQueueState>, Condvar)>,
) {
    let (lock, cvar) = &*queue;
    loop {
        let batch = pop_next_batch(lock, cvar);
        let Some(cmds) = batch else {
            return;
        };
        if cmds.len() == 1 && cmds[0].is_barrier() {
            if let Some(cmd) = cmds.into_iter().next() {
                exec_barrier(&db, &cf, &caches, cmd);
            }
            continue;
        }
        exec_coalesced_writes(&db, &cf, &caches, cmds);
    }
}

fn pop_next_batch(lock: &Mutex<IoQueueState>, cvar: &Condvar) -> Option<Vec<LogIoCmd>> {
    let mut guard = lock.lock();
    while guard.pending.is_empty() && !guard.closed {
        cvar.wait(&mut guard);
    }
    if guard.pending.is_empty() && guard.closed {
        return None;
    }
    let first = guard.pending.pop_front()?;
    if first.is_barrier() {
        return Some(vec![first]);
    }
    let mut out = Vec::with_capacity(16);
    out.push(first);
    while out.len() < MAX_COALESCE_CMDS {
        let Some(front) = guard.pending.front() else {
            break;
        };
        if front.is_barrier() {
            break;
        }
        if let Some(next) = guard.pending.pop_front() {
            out.push(next);
        }
    }
    Some(out)
}

fn exec_barrier(db: &DB, cf: &ColumnFamilyHandle, caches: &CacheMap, cmd: LogIoCmd) {
    match cmd {
        LogIoCmd::SaveVote { key, val, done } => {
            let mut wb = WriteBatch::with_capacity(1);
            wb.put_cf(cf, &key, &val);
            let _ = done.send(write_batch(db, wb, true));
        }
        LogIoCmd::TruncateAfter {
            group_id,
            start_idx,
            done,
        } => {
            let res = run_truncate_after(db, cf, caches, group_id, start_idx);
            let _ = done.send(res);
        }
        LogIoCmd::Purge {
            group_id,
            upto_idx,
            meta_key,
            meta_val,
            done,
        } => {
            let res = run_purge(db, cf, caches, group_id, upto_idx, &meta_key, &meta_val);
            let _ = done.send(res);
        }
        LogIoCmd::Append { .. } | LogIoCmd::SaveCommitted { .. } => {}
    }
}

fn exec_coalesced_writes(db: &DB, cf: &ColumnFamilyHandle, caches: &CacheMap, cmds: Vec<LogIoCmd>) {
    let mut wb = WriteBatch::new();
    let mut callbacks = Vec::new();
    let mut persisted_max: FxHashMap<GroupId, u64> = FxHashMap::default();
    let mut latest_committed: FxHashMap<GroupId, (Vec<u8>, Vec<u8>)> = FxHashMap::default();
    let mut has_append = false;

    for cmd in cmds {
        match cmd {
            LogIoCmd::Append {
                group_id,
                kvs,
                max_index,
                callback,
            } => {
                has_append = true;
                for (k, v) in kvs {
                    wb.put_cf(cf, &k, &v);
                }
                if let Some(idx) = max_index {
                    persisted_max
                        .entry(group_id)
                        .and_modify(|m| *m = (*m).max(idx))
                        .or_insert(idx);
                }
                callbacks.push(callback);
            }
            LogIoCmd::SaveCommitted { group_id, key, val } => {
                latest_committed.insert(group_id, (key, val));
            }
            LogIoCmd::SaveVote { .. } | LogIoCmd::TruncateAfter { .. } | LogIoCmd::Purge { .. } => {
            }
        }
    }
    for (_, (k, v)) in latest_committed {
        wb.put_cf(cf, &k, &v);
    }

    let write_res = if wb.is_empty() {
        Ok(())
    } else {
        write_batch(db, wb, has_append)
    };
    finish_coalesced_writes(caches, persisted_max, callbacks, write_res);
}

fn finish_coalesced_writes(
    caches: &CacheMap,
    persisted_max: FxHashMap<GroupId, u64>,
    callbacks: Vec<IOFlushed<ClusterTypeConfig>>,
    write_res: io::Result<()>,
) {
    if write_res.is_ok() && !persisted_max.is_empty() {
        let mut guard = caches.write();
        for (gid, max_idx) in persisted_max {
            if let Some(c) = guard.get_mut(&gid) {
                c.on_persisted(max_idx);
            }
        }
    }
    for cb in callbacks {
        let res = match &write_res {
            Ok(()) => Ok(()),
            Err(err) => Err(io::Error::new(err.kind(), err.to_string())),
        };
        cb.io_completed(res);
    }
}

fn run_truncate_after(
    db: &DB,
    cf: &ColumnFamilyHandle,
    caches: &CacheMap,
    group_id: GroupId,
    start_idx: u64,
) -> io::Result<()> {
    let start_key = encode_entry_key(group_id, start_idx);
    let end_key = encode_entry_key(group_id, u64::MAX);
    let keys = collect_keys_in_range(db, cf, &start_key, &end_key)?;
    if !keys.is_empty() {
        let mut wb = WriteBatch::with_capacity(keys.len());
        // 逆序删除尾部防空洞
        for k in keys.iter().rev() {
            wb.delete_cf(cf, k);
        }
        write_batch(db, wb, true)?;
    }
    if let Some(c) = caches.write().get_mut(&group_id) {
        c.on_truncate_after(start_idx);
    }
    Ok(())
}

fn run_purge(
    db: &DB,
    cf: &ColumnFamilyHandle,
    caches: &CacheMap,
    group_id: GroupId,
    upto_idx: u64,
    meta_key: &[u8],
    meta_val: &[u8],
) -> io::Result<()> {
    let start_key = encode_entry_key(group_id, 0);
    let end_key = encode_entry_key(group_id, upto_idx);
    let keys = collect_keys_in_range(db, cf, &start_key, &end_key)?;
    let mut wb = WriteBatch::with_capacity(keys.len() + 1);
    wb.put_cf(cf, meta_key, meta_val);
    for k in keys {
        wb.delete_cf(cf, &k);
    }
    write_batch(db, wb, true)?;
    if let Some(c) = caches.write().get_mut(&group_id) {
        c.on_purge(upto_idx);
    }
    Ok(())
}

fn collect_keys_in_range(
    db: &DB,
    cf: &ColumnFamilyHandle,
    start_key: &[u8],
    end_key: &[u8],
) -> io::Result<Vec<Vec<u8>>> {
    let mut iter = db.iter_cf(cf, ReadOptions::default()).map_err(io_err)?;
    iter.seek(start_key);
    let mut keys = Vec::new();
    while iter.valid() && iter.key() <= end_key {
        keys.push(iter.key().to_vec());
        iter.next();
    }
    iter.status().map_err(io_err)?;
    Ok(keys)
}

fn write_batch(db: &DB, wb: WriteBatch, sync: bool) -> io::Result<()> {
    let wo = WriteOptions {
        sync,
        disable_wal: false,
        no_slowdown: false,
    };
    db.write(&wo, wb).map_err(io_err)
}

fn encode_meta_key(group_id: GroupId, tag: u8) -> Vec<u8> {
    let mut k = Vec::with_capacity(9);
    k.extend_from_slice(&group_id.to_be_bytes());
    k.push(tag);
    k
}

fn encode_entry_key(group_id: GroupId, index: u64) -> Vec<u8> {
    let mut k = Vec::with_capacity(17);
    k.extend_from_slice(&group_id.to_be_bytes());
    k.push(TAG_ENTRY);
    k.extend_from_slice(&index.to_be_bytes());
    k
}

/// 节点级物理隔离共识日志实例 (`RaftLogDB`), 独占写缓冲与块缓存, 可选共享 `TableCache`.
pub struct RaftLogDB {
    db: Arc<DB>,
    cf: ColumnFamilyHandle,
    caches: CacheMap,
    worker: LogIoWorker,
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
        let caches: CacheMap = Arc::new(RwLock::new(FxHashMap::default()));
        let worker = LogIoWorker::start(Arc::clone(&db), cf.clone(), Arc::clone(&caches))?;
        Ok(Self {
            db,
            cf,
            caches,
            worker,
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
        if let Some(c) = self.db.caches.read().get(&self.group_id)
            && let Some((_, entry)) = c.entries.last_key_value()
        {
            return Ok(Some(entry.log_id()));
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
        if let Some(c) = self.db.caches.read().get(&self.group_id) {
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
        if bounded
            && let Some(c) = self.db.caches.read().get(&self.group_id)
            && let Some(hit) = c.try_get_range(start_idx, end_idx)
        {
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
            .enqueue(LogIoCmd::SaveVote { key, val, done: tx });
        rx.await.map_err(io_err)?
    }

    async fn save_committed(
        &mut self,
        committed: Option<ClusterLogId>,
    ) -> std::result::Result<(), io::Error> {
        let key = encode_meta_key(self.group_id, TAG_COMMITTED);
        let val = encode_bin(&committed).map_err(io_err)?;
        self.db.worker.enqueue(LogIoCmd::SaveCommitted {
            group_id: self.group_id,
            key,
            val,
        });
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
            let val = encode_bin(entry).map_err(io_err)?;
            kvs.push((key, val));
        }
        let max_index = items.last().map(RaftEntry::index);
        if !items.is_empty() {
            self.db
                .caches
                .write()
                .entry(self.group_id)
                .or_default()
                .insert_batch(&items);
        }
        self.db.worker.enqueue(LogIoCmd::Append {
            group_id: self.group_id,
            kvs,
            max_index,
            callback,
        });
        Ok(())
    }

    async fn truncate_after(
        &mut self,
        last_log_id: Option<ClusterLogId>,
    ) -> std::result::Result<(), io::Error> {
        let start_idx = last_log_id.map_or(0, |id| id.index() + 1);
        let (tx, rx) = oneshot::channel();
        self.db.worker.enqueue(LogIoCmd::TruncateAfter {
            group_id: self.group_id,
            start_idx,
            done: tx,
        });
        rx.await.map_err(io_err)?
    }

    async fn purge(&mut self, log_id: ClusterLogId) -> std::result::Result<(), io::Error> {
        let meta_key = encode_meta_key(self.group_id, TAG_PURGED);
        let meta_val = encode_bin(&log_id).map_err(io_err)?;
        let (tx, rx) = oneshot::channel();
        self.db.worker.enqueue(LogIoCmd::Purge {
            group_id: self.group_id,
            upto_idx: log_id.index(),
            meta_key,
            meta_val,
            done: tx,
        });
        rx.await.map_err(io_err)?
    }
}

fn io_err(err: impl std::fmt::Display) -> io::Error {
    io::Error::other(err.to_string())
}

#[cfg(test)]
#[path = "raft_log_db_tests.rs"]
mod tests;
