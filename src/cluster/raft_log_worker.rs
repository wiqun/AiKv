//! `RaftLogDB` 单线程有序日志写入器 (`LogIoWorker`), 攒批合并与异步 SST 清理线程.

use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc as std_mpsc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use aidb::{ColumnFamilyHandle, DB, WriteBatch, WriteOptions};
use openraft::storage::IOFlushed;
use parking_lot::{Condvar, Mutex};
use rustc_hash::FxHashMap;
use tokio::sync::{mpsc, oneshot};

use crate::cluster::types::{ClusterTypeConfig, GroupId};
use crate::common::Result;

use super::{CacheMap, GroupCacheHandle, TAG_ENTRY, encode_entry_key, encode_meta_key, io_err};

const MAX_COALESCE_CMDS: usize = 256;
const LOG_IO_QUEUE_CAP: usize = 4096;
const GC_QUEUE_CAP: usize = 64;

pub(super) enum LogIoCmd {
    Append {
        cache: GroupCacheHandle,
        kvs: Vec<(Vec<u8>, Vec<u8>)>,
        max_index: Option<u64>,
        callback: IOFlushed<ClusterTypeConfig>,
    },
    FlushCommitted,
    SaveVote {
        key: Vec<u8>,
        val: Vec<u8>,
        done: oneshot::Sender<io::Result<()>>,
    },
    TruncateAfter {
        group_id: GroupId,
        cache: GroupCacheHandle,
        start_idx: u64,
        done: oneshot::Sender<io::Result<()>>,
    },
    Purge {
        group_id: GroupId,
        cache: GroupCacheHandle,
        upto_idx: u64,
        meta_key: Vec<u8>,
        meta_val: Vec<u8>,
        done: oneshot::Sender<io::Result<()>>,
    },
    PurgeGroupAll {
        group_id: GroupId,
        done: oneshot::Sender<io::Result<()>>,
    },
}

impl LogIoCmd {
    fn is_barrier(&self) -> bool {
        matches!(
            self,
            Self::SaveVote { .. }
                | Self::TruncateAfter { .. }
                | Self::Purge { .. }
                | Self::PurgeGroupAll { .. }
        )
    }
}

type CommittedSlots = Arc<Mutex<FxHashMap<GroupId, (Vec<u8>, Vec<u8>)>>>;
type WorkerWake = Arc<(Mutex<u64>, Condvar)>;

pub(super) struct LogIoWorker {
    tx: Option<mpsc::Sender<LogIoCmd>>,
    committed_slots: CommittedSlots,
    committed_dirty: Arc<AtomicBool>,
    wake: WorkerWake,
    has_coalesce: bool,
    handle: Option<JoinHandle<()>>,
    gc_handle: Option<JoinHandle<()>>,
}

fn notify_worker(wake: &(Mutex<u64>, Condvar)) {
    let mut seq = wake.0.lock();
    *seq = seq.wrapping_add(1);
    wake.1.notify_one();
}

impl LogIoWorker {
    pub(super) fn start(
        db: Arc<DB>,
        cf: ColumnFamilyHandle,
        caches: CacheMap,
        coalesce: Duration,
        sync_log: bool,
    ) -> Result<Self> {
        let (tx, rx) = mpsc::channel(LOG_IO_QUEUE_CAP);
        let (gc_tx, gc_rx) = std_mpsc::sync_channel(GC_QUEUE_CAP);
        let committed_slots: CommittedSlots = Arc::new(Mutex::new(FxHashMap::default()));
        let committed_dirty = Arc::new(AtomicBool::new(false));
        let wake: WorkerWake = Arc::new((Mutex::new(0), Condvar::new()));

        let gc_db = Arc::clone(&db);
        let gc_cf = cf.clone();
        let gc_handle = thread::Builder::new()
            .name("aikv-raft-gc".into())
            .spawn(move || gc_worker_loop(gc_db, gc_cf, gc_rx))
            .map_err(|e| crate::common::Error::Io(io::Error::other(e)))?;

        let slots_c = Arc::clone(&committed_slots);
        let dirty_c = Arc::clone(&committed_dirty);
        let wake_c = Arc::clone(&wake);
        let handle = match thread::Builder::new()
            .name("aikv-raft-log".into())
            .spawn(move || {
                io_worker_loop(WorkerRunArgs {
                    db,
                    cf,
                    caches,
                    committed_slots: slots_c,
                    committed_dirty: dirty_c,
                    rx,
                    wake: wake_c,
                    gc_tx,
                    coalesce,
                    sync_log,
                });
            }) {
            Ok(h) => h,
            Err(e) => {
                let _ = gc_handle.join();
                return Err(crate::common::Error::Io(io::Error::other(e)));
            }
        };

        Ok(Self {
            tx: Some(tx),
            committed_slots,
            committed_dirty,
            wake,
            has_coalesce: !coalesce.is_zero(),
            handle: Some(handle),
            gc_handle: Some(gc_handle),
        })
    }

    pub(super) async fn send(&self, cmd: LogIoCmd) -> io::Result<()> {
        let Some(tx) = &self.tx else {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "LogIoWorker closed",
            ));
        };
        tx.send(cmd)
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "LogIoWorker closed"))?;
        if self.has_coalesce {
            notify_worker(&self.wake);
        }
        Ok(())
    }

    pub(super) fn save_committed(&self, group_id: GroupId, key: Vec<u8>, val: Vec<u8>) {
        self.committed_slots.lock().insert(group_id, (key, val));
        if !self.committed_dirty.swap(true, Ordering::SeqCst)
            && let Some(tx) = &self.tx
        {
            let _ = tx.try_send(LogIoCmd::FlushCommitted);
            if self.has_coalesce {
                notify_worker(&self.wake);
            }
        }
    }
}

impl Drop for LogIoWorker {
    fn drop(&mut self) {
        self.tx.take();
        notify_worker(&self.wake);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
        if let Some(h) = self.gc_handle.take() {
            let _ = h.join();
        }
    }
}

struct WorkerRunArgs {
    db: Arc<DB>,
    cf: ColumnFamilyHandle,
    caches: CacheMap,
    committed_slots: CommittedSlots,
    committed_dirty: Arc<AtomicBool>,
    rx: mpsc::Receiver<LogIoCmd>,
    wake: WorkerWake,
    gc_tx: std_mpsc::SyncSender<(Vec<u8>, Vec<u8>)>,
    coalesce: Duration,
    sync_log: bool,
}

fn gc_worker_loop(db: Arc<DB>, cf: ColumnFamilyHandle, rx: std_mpsc::Receiver<(Vec<u8>, Vec<u8>)>) {
    while let Ok((start, end)) = rx.recv() {
        let _ = db.delete_files_in_range_cf(&cf, &start, &end);
    }
}

fn io_worker_loop(args: WorkerRunArgs) {
    let WorkerRunArgs {
        db,
        cf,
        caches,
        committed_slots,
        committed_dirty,
        mut rx,
        wake,
        gc_tx,
        coalesce,
        sync_log,
    } = args;
    let mut pending_barrier: Option<LogIoCmd> = None;
    loop {
        let first = match pending_barrier.take() {
            Some(b) => b,
            None => match rx.blocking_recv() {
                Some(cmd) => cmd,
                None => return,
            },
        };
        if first.is_barrier() {
            exec_barrier(
                &db,
                &cf,
                &caches,
                &committed_slots,
                &committed_dirty,
                &gc_tx,
                first,
            );
            continue;
        }
        let mut cmds = Vec::with_capacity(16);
        cmds.push(first);
        collect_pending(&mut rx, &mut cmds, &mut pending_barrier, &wake, coalesce);
        exec_coalesced_writes(&db, &cf, &committed_slots, &committed_dirty, cmds, sync_log);
    }
}

fn collect_pending(
    rx: &mut mpsc::Receiver<LogIoCmd>,
    cmds: &mut Vec<LogIoCmd>,
    pending_barrier: &mut Option<LogIoCmd>,
    wake: &(Mutex<u64>, Condvar),
    coalesce: Duration,
) {
    let deadline = (!coalesce.is_zero()).then(|| Instant::now() + coalesce);
    loop {
        if cmds.len() >= MAX_COALESCE_CMDS {
            return;
        }
        match rx.try_recv() {
            Ok(cmd) if cmd.is_barrier() => {
                *pending_barrier = Some(cmd);
                return;
            }
            Ok(cmd) => cmds.push(cmd),
            Err(mpsc::error::TryRecvError::Disconnected) => return,
            Err(mpsc::error::TryRecvError::Empty) => {
                let Some(dl) = deadline else {
                    return;
                };
                if Instant::now() >= dl {
                    return;
                }
                let mut seq = wake.0.lock();
                match rx.try_recv() {
                    Ok(cmd) if cmd.is_barrier() => {
                        *pending_barrier = Some(cmd);
                        return;
                    }
                    Ok(cmd) => {
                        cmds.push(cmd);
                        continue;
                    }
                    Err(mpsc::error::TryRecvError::Disconnected) => return,
                    Err(mpsc::error::TryRecvError::Empty) => {}
                }
                let _ = wake.1.wait_until(&mut seq, dl);
            }
        }
    }
}

fn drain_committed_into(
    committed_dirty: &AtomicBool,
    committed_slots: &CommittedSlots,
    cf: &ColumnFamilyHandle,
    wb: &mut WriteBatch,
) {
    // 先清 dirty 再加锁清槽位, 保证并发滑入的新值要么随本次落盘, 要么在清完后重触发通知
    committed_dirty.store(false, Ordering::SeqCst);
    let mut guard = committed_slots.lock();
    for (_, (k, v)) in guard.drain() {
        wb.put_cf(cf, &k, &v);
    }
}

fn exec_barrier(
    db: &DB,
    cf: &ColumnFamilyHandle,
    caches: &CacheMap,
    committed_slots: &CommittedSlots,
    committed_dirty: &AtomicBool,
    gc_tx: &std_mpsc::SyncSender<(Vec<u8>, Vec<u8>)>,
    cmd: LogIoCmd,
) {
    match cmd {
        LogIoCmd::SaveVote { key, val, done } => {
            let mut wb = WriteBatch::with_capacity(2);
            wb.put_cf(cf, &key, &val);
            drain_committed_into(committed_dirty, committed_slots, cf, &mut wb);
            let _ = done.send(write_batch(db, wb, true));
        }
        LogIoCmd::TruncateAfter {
            group_id,
            cache,
            start_idx,
            done,
        } => {
            let res = run_truncate_after(db, cf, &cache, group_id, start_idx);
            let _ = done.send(res);
        }
        LogIoCmd::Purge {
            group_id,
            cache,
            upto_idx,
            meta_key,
            meta_val,
            done,
        } => {
            let res = run_purge(
                db, cf, &cache, gc_tx, group_id, upto_idx, &meta_key, &meta_val,
            );
            let _ = done.send(res);
        }
        LogIoCmd::PurgeGroupAll { group_id, done } => {
            committed_slots.lock().remove(&group_id);
            if let Some(c) = caches.write().remove(&group_id) {
                c.write().clear();
            }
            let start = encode_meta_key(group_id, 0x00);
            let end = encode_meta_key(group_id, TAG_ENTRY + 1);
            let mut wb = WriteBatch::with_capacity(1);
            wb.delete_range_cf(cf, &start, &end);
            let res = write_batch(db, wb, true);
            if res.is_ok() {
                let _ = gc_tx.try_send((start, end));
            }
            let _ = done.send(res);
        }
        LogIoCmd::Append { .. } | LogIoCmd::FlushCommitted => {}
    }
}

fn exec_coalesced_writes(
    db: &DB,
    cf: &ColumnFamilyHandle,
    committed_slots: &CommittedSlots,
    committed_dirty: &AtomicBool,
    cmds: Vec<LogIoCmd>,
    sync_log: bool,
) {
    let mut wb = WriteBatch::new();
    let mut callbacks = Vec::new();
    let mut persisted_max: Vec<(GroupCacheHandle, u64)> = Vec::new();
    let mut has_append = false;

    for cmd in cmds {
        match cmd {
            LogIoCmd::Append {
                cache,
                kvs,
                max_index,
                callback,
            } => {
                has_append = true;
                for (k, v) in kvs {
                    wb.put_cf(cf, &k, &v);
                }
                if let Some(idx) = max_index {
                    if let Some((_, cur)) = persisted_max
                        .iter_mut()
                        .find(|(c, _)| Arc::ptr_eq(c, &cache))
                    {
                        *cur = (*cur).max(idx);
                    } else {
                        persisted_max.push((cache, idx));
                    }
                }
                callbacks.push(callback);
            }
            LogIoCmd::FlushCommitted
            | LogIoCmd::SaveVote { .. }
            | LogIoCmd::TruncateAfter { .. }
            | LogIoCmd::Purge { .. }
            | LogIoCmd::PurgeGroupAll { .. } => {}
        }
    }
    drain_committed_into(committed_dirty, committed_slots, cf, &mut wb);

    let write_res = if wb.is_empty() {
        Ok(())
    } else {
        write_batch(db, wb, has_append && sync_log)
    };
    finish_coalesced_writes(persisted_max, callbacks, write_res);
}

fn finish_coalesced_writes(
    persisted_max: Vec<(GroupCacheHandle, u64)>,
    callbacks: Vec<IOFlushed<ClusterTypeConfig>>,
    write_res: io::Result<()>,
) {
    if write_res.is_ok() {
        for (cache, max_idx) in persisted_max {
            cache.write().on_persisted(max_idx);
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
    cache: &GroupCacheHandle,
    group_id: GroupId,
    start_idx: u64,
) -> io::Result<()> {
    let start_key = encode_entry_key(group_id, start_idx);
    let end_exclusive = encode_meta_key(group_id, TAG_ENTRY + 1);
    let mut wb = WriteBatch::with_capacity(1);
    wb.delete_range_cf(cf, &start_key, &end_exclusive);
    write_batch(db, wb, true)?;
    cache.write().on_truncate_after(start_idx);
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn run_purge(
    db: &DB,
    cf: &ColumnFamilyHandle,
    cache: &GroupCacheHandle,
    gc_tx: &std_mpsc::SyncSender<(Vec<u8>, Vec<u8>)>,
    group_id: GroupId,
    upto_idx: u64,
    meta_key: &[u8],
    meta_val: &[u8],
) -> io::Result<()> {
    let start_key = encode_entry_key(group_id, 0);
    let end_exclusive = encode_entry_end_exclusive(group_id, upto_idx);
    let mut wb = WriteBatch::with_capacity(2);
    wb.put_cf(cf, meta_key, meta_val);
    wb.delete_range_cf(cf, &start_key, &end_exclusive);
    write_batch(db, wb, true)?;
    cache.write().on_purge(upto_idx);
    let _ = gc_tx.try_send((start_key, end_exclusive));
    Ok(())
}

fn encode_entry_end_exclusive(group_id: GroupId, upto_idx: u64) -> Vec<u8> {
    match upto_idx.checked_add(1) {
        Some(next) => encode_entry_key(group_id, next),
        None => encode_meta_key(group_id, TAG_ENTRY + 1),
    }
}

fn write_batch(db: &DB, wb: WriteBatch, sync: bool) -> io::Result<()> {
    let wo = WriteOptions {
        sync,
        disable_wal: false,
        no_slowdown: false,
    };
    db.write(&wo, wb).map_err(io_err)
}
