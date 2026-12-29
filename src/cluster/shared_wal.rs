//! 节点级共享单预零顺序 WAL (`NodeSharedWal`).
//!
//! 全部共识组 (`MetaRaft` + `DataGroup`) 共享单条顺序预零段序列:
//! - 单轮 `Ready` 全部组追加合并为 1 次连续 `write_all` + 至多 1 次 `sync_data`;
//! - `META_GROUP_ID (0)` 与 `HardState`/截断/裁剪屏障无条件强制 `sync = true`;
//! - 每组内存热尾 + `(seg_seq, offset, frame_len)` 位置索引支持快速读与崩溃恢复;
//! - 闭段安全回收: 全组过期 O(1) `unlink`; 长尾低频组钉住旧段时重写存活记录至新段再卸载.

use std::collections::VecDeque;
use std::fs::File;
use std::io::{self, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use bytes::Bytes;
use parking_lot::Mutex as SyncMutex;
use rustc_hash::FxHashMap;

use crate::cluster::durable_barrier::DurableApplyBarrier;
use crate::cluster::shared_wal_io::{
    DEFAULT_SEGMENT_BYTES, WalHardState, WalRecordKind, create_prezeroed_file, encode_frame_into,
    list_segments, open_segment_rw, pread_record_payload, repair_segment_tail, segment_path,
    spare_segment_path, sync_dir,
};
use crate::cluster::types::{GroupId, META_GROUP_ID, NodeId};
use crate::common::{Error, Result};

const DEFAULT_MAX_SEALED_SEGMENTS: usize = 2;

/// 共享 WAL 单条逻辑日志条目 (引擎无关, 零二次编码).
#[derive(Debug, Clone)]
pub(crate) struct WalEntry {
    pub(crate) kind: WalRecordKind,
    pub(crate) index: u64,
    pub(crate) term: u64,
    pub(crate) leader_node: NodeId,
    pub(crate) payload: Bytes,
}

/// 传给 `NodeSharedWal::append_batch` 的原子操作.
#[derive(Debug, Clone)]
pub(crate) enum WalWriteOp {
    AppendEntries {
        group_id: GroupId,
        entries: Vec<WalEntry>,
    },
    SaveHardState {
        group_id: GroupId,
        state: WalHardState,
        /// 仅 `vote` 变更或 `META_GROUP_ID` 强制 `sync_data`; 纯 `committed_index` 推进不强刷.
        force_sync: bool,
    },
    TruncateAfter {
        group_id: GroupId,
        last_kept_index: u64,
    },
    Purge {
        group_id: GroupId,
        purged_index: u64,
        purged_term: u64,
        purged_leader_node: NodeId,
    },
    PurgeGroupAll {
        group_id: GroupId,
    },
}

/// 供 `INFO`/`/metrics` 暴露的共享 WAL 运行时指标快照.
#[allow(dead_code)]
#[derive(Debug, Clone, Default)]
pub(crate) struct SharedWalMetrics {
    #[allow(dead_code)]
    pub(crate) active_segments: usize,
    pub(crate) sealed_segments: usize,
    #[allow(dead_code)]
    pub(crate) total_bytes_written: u64,
    pub(crate) meta_forced_syncs: u64,
    pub(crate) unsynced_batches: u64,
    pub(crate) async_sync_count: u64,
    pub(crate) async_sync_failures: u64,
    pub(crate) segments_unlinked: u64,
    pub(crate) segments_compacted: u64,
}

#[derive(Debug, Clone, Copy)]
pub(super) struct EntryLoc {
    seg_seq: u64,
    offset: u64,
    frame_len: u32,
    kind: WalRecordKind,
    term: u64,
    leader_node: NodeId,
}

pub(super) struct SealedSegment {
    seq: u64,
    path: PathBuf,
    file: Arc<File>,
    /// 该段内出现过的所有组的最高条目索引 (仅用于快速判断整段可否 O(1) `unlink`).
    group_max_index: FxHashMap<GroupId, u64>,
    /// 该段内保存了哪些组的最新 `HardState` 或 `Purge` 元数据.
    pinned_groups: Vec<GroupId>,
}

pub(super) struct WalState {
    dir: PathBuf,
    segment_bytes: u64,
    max_sealed_segments: usize,
    active_seq: u64,
    active_file: File,
    active_offset: u64,
    active_group_max: FxHashMap<GroupId, u64>,
    active_pinned: Vec<GroupId>,
    sealed: VecDeque<SealedSegment>,
    groups: FxHashMap<GroupId, GroupIndex>,
    write_buf: Vec<u8>,
}

#[derive(Default)]
pub(super) struct WalCounters {
    total_bytes_written: AtomicU64,
    meta_forced_syncs: AtomicU64,
    unsynced_batches: AtomicU64,
    async_sync_count: AtomicU64,
    async_sync_failures: AtomicU64,
    segments_unlinked: AtomicU64,
    segments_compacted: AtomicU64,
    dirty_since_sync: AtomicBool,
}

pub(super) type PendingPurgeItem = (
    GroupId,
    u64,
    u64,
    NodeId,
    tokio::sync::oneshot::Receiver<Result<()>>,
);

/// 节点级共享单预零顺序 WAL 句柄 (`Arc` 内部状态 + 后台预零备文件, 定时刷盘与单线程延迟回收).
pub(crate) struct NodeSharedWal {
    state: Arc<SyncMutex<WalState>>,
    counters: Arc<WalCounters>,
    sync_log: bool,
    barrier: Option<DurableApplyBarrier>,
    spare_ready: Arc<AtomicBool>,
    spare_stop: Arc<(Mutex<bool>, Condvar)>,
    spare_thread: SyncMutex<Option<JoinHandle<()>>>,
    sync_stop: Arc<(Mutex<bool>, Condvar)>,
    sync_thread: SyncMutex<Option<JoinHandle<()>>>,
    purge_queue: Arc<(Mutex<Vec<PendingPurgeItem>>, Condvar)>,
    purge_stop: Arc<AtomicBool>,
    purge_thread: SyncMutex<Option<JoinHandle<()>>>,
}

impl NodeSharedWal {
    pub(crate) fn open(
        dir: impl AsRef<Path>,
        sync_log: bool,
        async_sync_interval_ms: u64,
        segment_bytes: u64,
        barrier: Option<DurableApplyBarrier>,
    ) -> Result<Self> {
        Self::open_with_limits(
            dir,
            sync_log,
            async_sync_interval_ms,
            if segment_bytes == 0 {
                DEFAULT_SEGMENT_BYTES
            } else {
                segment_bytes
            },
            DEFAULT_MAX_SEALED_SEGMENTS,
            barrier,
        )
    }

    pub(crate) fn open_with_limits(
        dir: impl AsRef<Path>,
        sync_log: bool,
        async_sync_interval_ms: u64,
        segment_bytes: u64,
        max_sealed_segments: usize,
        barrier: Option<DurableApplyBarrier>,
    ) -> Result<Self> {
        let dir = dir.as_ref().to_path_buf();
        std::fs::create_dir_all(&dir).map_err(|e| Error::Cluster(e.to_string()))?;
        let segs = list_segments(&dir).map_err(|e| Error::Cluster(e.to_string()))?;

        let mut groups: FxHashMap<GroupId, GroupIndex> = FxHashMap::default();
        let mut sealed = VecDeque::new();
        let (active_seq, mut active_file, active_offset, active_group_max, active_pinned) = if segs
            .is_empty()
        {
            let seq = 1u64;
            let path = segment_path(&dir, seq);
            let file = create_prezeroed_file(&path, segment_bytes)
                .map_err(|e| Error::Cluster(e.to_string()))?;
            sync_dir(&dir).map_err(|e| Error::Cluster(e.to_string()))?;
            (seq, file, 0u64, FxHashMap::default(), Vec::new())
        } else {
            let last_pos = segs.len() - 1;
            for &(seq, ref path) in &segs[..last_pos] {
                let mut gmax = FxHashMap::default();
                let mut pinned = Vec::new();
                let (valid_end, corrupt) =
                    replay_segment(seq, path, &mut groups, &mut gmax, &mut pinned)
                        .map_err(|e| Error::Cluster(e.to_string()))?;
                if corrupt {
                    let mut f = open_segment_rw(path).map_err(|e| Error::Cluster(e.to_string()))?;
                    repair_segment_tail(&mut f, valid_end)
                        .map_err(|e| Error::Cluster(e.to_string()))?;
                }
                let ro = File::open(path).map_err(|e| Error::Cluster(e.to_string()))?;
                sealed.push_back(SealedSegment {
                    seq,
                    path: path.clone(),
                    file: Arc::new(ro),
                    group_max_index: gmax,
                    pinned_groups: pinned,
                });
            }
            let (seq, ref path) = segs[last_pos];
            let mut gmax = FxHashMap::default();
            let mut pinned = Vec::new();
            let (valid_end, corrupt) =
                replay_segment(seq, path, &mut groups, &mut gmax, &mut pinned)
                    .map_err(|e| Error::Cluster(e.to_string()))?;
            let mut file = open_segment_rw(path).map_err(|e| Error::Cluster(e.to_string()))?;
            if corrupt {
                repair_segment_tail(&mut file, valid_end)
                    .map_err(|e| Error::Cluster(e.to_string()))?;
            } else {
                file.seek(SeekFrom::Start(valid_end))
                    .map_err(|e| Error::Cluster(e.to_string()))?;
            }
            (seq, file, valid_end, gmax, pinned)
        };

        // Remove stale spare file if any.
        let spare = spare_segment_path(&dir);
        let _ = std::fs::remove_file(&spare);
        let _ = active_file.seek(SeekFrom::Start(active_offset));
        let state = Arc::new(SyncMutex::new(WalState {
            dir: dir.clone(),
            segment_bytes,
            max_sealed_segments: max_sealed_segments.max(1),
            active_seq,
            active_file,
            active_offset,
            active_group_max,
            active_pinned,
            sealed,
            groups,
            write_buf: Vec::with_capacity(64 * 1024),
        }));
        let counters = Arc::new(WalCounters::default());
        let spare_ready = Arc::new(AtomicBool::new(false));
        let spare_stop = Arc::new((Mutex::new(false), Condvar::new()));
        let spare_thread = spawn_spare_prezero_thread(
            dir,
            segment_bytes,
            Arc::clone(&spare_ready),
            Arc::clone(&spare_stop),
        );

        let sync_stop = Arc::new((Mutex::new(false), Condvar::new()));
        let sync_thread = if !sync_log && async_sync_interval_ms > 0 {
            Some(spawn_async_sync_thread(
                Arc::clone(&state),
                Arc::clone(&counters),
                Duration::from_millis(async_sync_interval_ms),
                Arc::clone(&sync_stop),
            ))
        } else {
            None
        };

        let purge_queue: Arc<(Mutex<Vec<PendingPurgeItem>>, Condvar)> =
            Arc::new((Mutex::new(Vec::new()), Condvar::new()));
        let purge_stop = Arc::new(AtomicBool::new(false));
        let purge_thread = gc::spawn_purge_thread(
            Arc::clone(&state),
            Arc::clone(&counters),
            Arc::clone(&purge_queue),
            Arc::clone(&purge_stop),
        );

        Ok(Self {
            state,
            counters,
            sync_log,
            barrier,
            spare_ready,
            spare_stop,
            spare_thread: SyncMutex::new(Some(spare_thread)),
            sync_stop,
            sync_thread: SyncMutex::new(sync_thread),
            purge_queue,
            purge_stop,
            purge_thread: SyncMutex::new(purge_thread),
        })
    }

    /// 原子批量追加多组日志与控制屏障 (1 次 `write_all` + 至多 1 次 `sync_data`).
    ///
    /// 若批次含 `META_GROUP_ID (0)` 或任一 `HardState`/`TruncateAfter`/`Purge`/`PurgeGroupAll`,
    /// 无论 `raft_sync_log` 取值如何均无条件强制 `sync_data()`.
    pub(crate) fn append_batch(&self, ops: &[WalWriteOp], force_sync: bool) -> Result<()> {
        if ops.is_empty() {
            return Ok(());
        }
        let has_meta_or_barrier = force_sync
            || ops.iter().any(|op| match op {
                WalWriteOp::AppendEntries { group_id, .. } => *group_id == META_GROUP_ID,
                WalWriteOp::SaveHardState {
                    group_id,
                    force_sync: fs,
                    ..
                } => *fs || *group_id == META_GROUP_ID,
                WalWriteOp::TruncateAfter { .. }
                | WalWriteOp::Purge { .. }
                | WalWriteOp::PurgeGroupAll { .. } => true,
            });
        let do_sync = has_meta_or_barrier || self.sync_log;

        let mut st = self.state.lock();
        st.write_buf.clear();
        let mut op_offsets: Vec<(usize, u64, u32)> = Vec::new();

        for op in ops {
            match op {
                WalWriteOp::AppendEntries { group_id, entries } => {
                    for e in entries {
                        let rel = st.write_buf.len() as u64;
                        let frame_len = encode_frame_into(
                            &mut st.write_buf,
                            e.kind,
                            *group_id,
                            e.index,
                            e.term,
                            e.leader_node,
                            &e.payload,
                        )
                        .map_err(|err| Error::Cluster(err.to_string()))?;
                        op_offsets.push((op_offsets.len(), rel, frame_len as u32));
                    }
                }
                WalWriteOp::SaveHardState {
                    group_id, state, ..
                } => {
                    let payload = state.encode();
                    encode_frame_into(
                        &mut st.write_buf,
                        WalRecordKind::HardState,
                        *group_id,
                        0,
                        state.vote_term,
                        state.vote_node,
                        &payload,
                    )
                    .map_err(|err| Error::Cluster(err.to_string()))?;
                }
                WalWriteOp::TruncateAfter {
                    group_id,
                    last_kept_index,
                } => {
                    encode_frame_into(
                        &mut st.write_buf,
                        WalRecordKind::TruncateAfter,
                        *group_id,
                        *last_kept_index,
                        0,
                        0,
                        &[],
                    )
                    .map_err(|err| Error::Cluster(err.to_string()))?;
                }
                WalWriteOp::Purge {
                    group_id,
                    purged_index,
                    purged_term,
                    purged_leader_node,
                } => {
                    encode_frame_into(
                        &mut st.write_buf,
                        WalRecordKind::Purge,
                        *group_id,
                        *purged_index,
                        *purged_term,
                        *purged_leader_node,
                        &[],
                    )
                    .map_err(|err| Error::Cluster(err.to_string()))?;
                }
                WalWriteOp::PurgeGroupAll { group_id } => {
                    encode_frame_into(
                        &mut st.write_buf,
                        WalRecordKind::PurgeGroupAll,
                        *group_id,
                        0,
                        0,
                        0,
                        &[],
                    )
                    .map_err(|err| Error::Cluster(err.to_string()))?;
                }
            }
        }

        let batch_len = st.write_buf.len() as u64;
        if st.active_offset > 0 && st.active_offset.saturating_add(batch_len) > st.segment_bytes {
            self.rotate_locked(&mut st)?;
        }

        let base_off = st.active_offset;
        let active_seq = st.active_seq;
        let buf = std::mem::take(&mut st.write_buf);
        let write_res = st.active_file.write_all(&buf).and_then(|()| {
            if do_sync {
                st.active_file.sync_data()
            } else {
                Ok(())
            }
        });
        st.write_buf = buf;
        write_res.map_err(|err| Error::Cluster(format!("shared wal write failed: {err}")))?;
        st.active_offset = base_off + batch_len;
        self.counters
            .total_bytes_written
            .fetch_add(batch_len, Ordering::Relaxed);
        if do_sync {
            self.counters
                .dirty_since_sync
                .store(false, Ordering::Relaxed);
            if has_meta_or_barrier && !self.sync_log {
                self.counters
                    .meta_forced_syncs
                    .fetch_add(1, Ordering::Relaxed);
            }
        } else {
            self.counters
                .dirty_since_sync
                .store(true, Ordering::Relaxed);
            self.counters
                .unsynced_batches
                .fetch_add(1, Ordering::Relaxed);
        }

        // 更新内存位置索引与热尾缓存.
        let mut cursor = 0usize;
        let mut has_purge = false;
        for op in ops {
            match op {
                WalWriteOp::AppendEntries { group_id, entries } => {
                    let WalState {
                        groups,
                        active_group_max,
                        ..
                    } = &mut *st;
                    let g = groups.entry(*group_id).or_default();
                    let max_e = active_group_max.entry(*group_id).or_insert(0);
                    for e in entries {
                        let (_, rel, frame_len) = op_offsets[cursor];
                        cursor += 1;
                        g.locs.insert(
                            e.index,
                            EntryLoc {
                                seg_seq: active_seq,
                                offset: base_off + rel,
                                frame_len,
                                kind: e.kind,
                                term: e.term,
                                leader_node: e.leader_node,
                            },
                        );
                        g.push_hot(e.clone());
                        *max_e = (*max_e).max(e.index);
                    }
                }
                WalWriteOp::SaveHardState {
                    group_id, state, ..
                } => {
                    let g = st.groups.entry(*group_id).or_default();
                    g.hard_state = *state;
                    g.hard_state_seg = Some(active_seq);
                    if !st.active_pinned.contains(group_id) {
                        st.active_pinned.push(*group_id);
                    }
                }
                WalWriteOp::TruncateAfter {
                    group_id,
                    last_kept_index,
                } => {
                    if let Some(g) = st.groups.get_mut(group_id) {
                        g.truncate_after(*last_kept_index);
                    }
                }
                WalWriteOp::Purge {
                    group_id,
                    purged_index,
                    purged_term,
                    purged_leader_node,
                } => {
                    let g = st.groups.entry(*group_id).or_default();
                    g.purge_upto(*purged_index, *purged_term, *purged_leader_node);
                    g.purged_seg = Some(active_seq);
                    if !st.active_pinned.contains(group_id) {
                        st.active_pinned.push(*group_id);
                    }
                    has_purge = true;
                }
                WalWriteOp::PurgeGroupAll { group_id } => {
                    st.groups.remove(group_id);
                    has_purge = true;
                }
            }
        }

        if has_purge || st.sealed.len() > st.max_sealed_segments {
            self.gc_sealed_locked(&mut st)?;
        }
        Ok(())
    }

    /// 供 `DurableApplyBarrier` 延迟回收调用: 先由屏障刷盘 `DataDB`, 再落 `Purge` 并回收旧段.
    #[allow(dead_code)]
    pub(crate) fn purge_group_with_barrier(
        self: &Arc<Self>,
        group_id: GroupId,
        purged_index: u64,
        purged_term: u64,
        purged_leader_node: NodeId,
    ) -> Result<()> {
        if let Some(barrier) = &self.barrier
            && barrier.is_enabled()
        {
            let (tx, rx) = tokio::sync::oneshot::channel();
            if barrier.enqueue_group_purge(group_id, purged_index, tx) {
                let mut q = self.purge_queue.0.lock().unwrap_or_else(|e| e.into_inner());
                q.push((group_id, purged_index, purged_term, purged_leader_node, rx));
                self.purge_queue.1.notify_one();
                return Ok(());
            }
        }
        self.append_batch(
            &[WalWriteOp::Purge {
                group_id,
                purged_index,
                purged_term,
                purged_leader_node,
            }],
            true,
        )
    }

    pub(crate) fn hard_state(&self, group_id: GroupId) -> WalHardState {
        self.state
            .lock()
            .groups
            .get(&group_id)
            .map(|g| g.hard_state)
            .unwrap_or_default()
    }

    pub(crate) fn log_bounds(&self, group_id: GroupId) -> (u64, u64, u64, u64, NodeId) {
        let st = self.state.lock();
        let Some(g) = st.groups.get(&group_id) else {
            return (0, 0, 0, 0, 0);
        };
        (
            g.purged_index,
            g.purged_term,
            g.last_index(),
            g.last_term(),
            g.last_leader_node(),
        )
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn term_of(&self, group_id: GroupId, index: u64) -> Option<u64> {
        let st = self.state.lock();
        let g = st.groups.get(&group_id)?;
        if index == 0 {
            return Some(0);
        }
        if index == g.purged_index {
            return Some(g.purged_term);
        }
        g.locs.get(&index).map(|l| l.term)
    }

    pub(crate) fn read_entries(
        &self,
        group_id: GroupId,
        start_idx: u64,
        end_idx_inclusive: u64,
    ) -> Result<Vec<WalEntry>> {
        if start_idx > end_idx_inclusive {
            return Ok(Vec::new());
        }
        let mut out = Vec::new();
        let mut disk_reqs: Vec<(u64, EntryLoc, Option<Arc<File>>)> = Vec::new();
        let active_path: PathBuf;
        {
            let st = self.state.lock();
            let Some(g) = st.groups.get(&group_id) else {
                return Ok(Vec::new());
            };
            active_path = segment_path(&st.dir, st.active_seq);
            let active_seq = st.active_seq;
            for (&idx, &loc) in g.locs.range(start_idx..=end_idx_inclusive) {
                if let Some(cached) = g.hot.get(&idx) {
                    out.push(cached.clone());
                } else {
                    let f = if loc.seg_seq == active_seq {
                        None
                    } else {
                        st.sealed
                            .iter()
                            .find(|s| s.seq == loc.seg_seq)
                            .map(|s| Arc::clone(&s.file))
                    };
                    disk_reqs.push((idx, loc, f));
                }
            }
        }
        if disk_reqs.is_empty() {
            return Ok(out);
        }
        let mut active_ro: Option<File> = None;
        for (idx, loc, sealed_file) in disk_reqs {
            let payload = match sealed_file {
                Some(ref f) => pread_record_payload(f, loc.offset, loc.frame_len),
                None => {
                    if active_ro.is_none() {
                        active_ro = Some(
                            File::open(&active_path).map_err(|e| Error::Cluster(e.to_string()))?,
                        );
                    }
                    match active_ro.as_ref() {
                        Some(f) => pread_record_payload(f, loc.offset, loc.frame_len),
                        None => Err(io::Error::other("missing active wal reader")),
                    }
                }
            }
            .map_err(|e| Error::Cluster(format!("shared wal read idx {idx} failed: {e}")))?;
            out.push(WalEntry {
                kind: loc.kind,
                index: idx,
                term: loc.term,
                leader_node: loc.leader_node,
                payload,
            });
        }
        out.sort_unstable_by_key(|e| e.index);
        Ok(out)
    }

    pub(crate) fn flush(&self) -> Result<()> {
        let st = self.state.lock();
        st.active_file
            .sync_data()
            .map_err(|e| Error::Cluster(e.to_string()))?;
        self.counters
            .dirty_since_sync
            .store(false, Ordering::Relaxed);
        Ok(())
    }

    pub(crate) fn metrics_snapshot(&self) -> SharedWalMetrics {
        let st = self.state.lock();
        SharedWalMetrics {
            active_segments: 1,
            sealed_segments: st.sealed.len(),
            total_bytes_written: self.counters.total_bytes_written.load(Ordering::Relaxed),
            meta_forced_syncs: self.counters.meta_forced_syncs.load(Ordering::Relaxed),
            unsynced_batches: self.counters.unsynced_batches.load(Ordering::Relaxed),
            async_sync_count: self.counters.async_sync_count.load(Ordering::Relaxed),
            async_sync_failures: self.counters.async_sync_failures.load(Ordering::Relaxed),
            segments_unlinked: self.counters.segments_unlinked.load(Ordering::Relaxed),
            segments_compacted: self.counters.segments_compacted.load(Ordering::Relaxed),
        }
    }

    #[cfg(test)]
    pub(crate) fn segment_file_count(&self) -> usize {
        let st = self.state.lock();
        list_segments(&st.dir).map(|v| v.len()).unwrap_or(0)
    }
}

impl Drop for NodeSharedWal {
    fn drop(&mut self) {
        {
            let mut stop = self.spare_stop.0.lock().unwrap_or_else(|e| e.into_inner());
            *stop = true;
            self.spare_stop.1.notify_all();
        }
        if let Some(h) = self.spare_thread.lock().take() {
            let _ = h.join();
        }
        {
            let mut stop = self.sync_stop.0.lock().unwrap_or_else(|e| e.into_inner());
            *stop = true;
            self.sync_stop.1.notify_all();
        }
        if let Some(h) = self.sync_thread.lock().take() {
            let _ = h.join();
        }
        self.purge_stop.store(true, Ordering::Release);
        self.purge_queue.1.notify_all();
        if let Some(h) = self.purge_thread.lock().take() {
            let _ = h.join();
        }
        let _ = self.flush();
    }
}

#[path = "shared_wal_gc.rs"]
mod gc;
use gc::{GroupIndex, replay_segment, spawn_async_sync_thread, spawn_spare_prezero_thread};

#[cfg(test)]
#[path = "shared_wal_tests.rs"]
mod tests;
