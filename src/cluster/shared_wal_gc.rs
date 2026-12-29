//! `NodeSharedWal` 段轮转, 闭段安全回收, 长尾重写压实与后台预零/定时刷盘线程.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{self, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use bytes::Bytes;
use parking_lot::Mutex as SyncMutex;
use rustc_hash::FxHashMap;

use super::{EntryLoc, NodeSharedWal, SealedSegment, WalCounters, WalEntry, WalState};
use crate::cluster::shared_wal_io::{
    WalHardState, WalRecordKind, create_prezeroed_file, encode_frame_into, open_segment_rw,
    pread_record_payload, scan_segment_file, segment_path, spare_segment_path, sync_dir,
};
use crate::cluster::types::{GroupId, NodeId};
use crate::common::{Error, Result};

const HOT_TAIL_MAX_ENTRIES: usize = 256;
const HOT_TAIL_MAX_BYTES: usize = 4 * 1024 * 1024;

#[derive(Default)]
pub(super) struct GroupIndex {
    pub(super) hard_state: WalHardState,
    pub(super) purged_index: u64,
    pub(super) purged_term: u64,
    pub(super) purged_leader_node: NodeId,
    /// `index -> (seg_seq, offset, frame_len, term, ...)`
    pub(super) locs: BTreeMap<u64, EntryLoc>,
    /// 有界内存热尾 (避免常规顺序读访问磁盘).
    pub(super) hot: BTreeMap<u64, WalEntry>,
    pub(super) hot_bytes: usize,
    /// 记录最近一次 `HardState` / `Purge` 落在哪个段, 供长尾重写与闭段卸载精确判断.
    pub(super) hard_state_seg: Option<u64>,
    pub(super) purged_seg: Option<u64>,
}

impl GroupIndex {
    pub(super) fn last_index(&self) -> u64 {
        self.locs
            .last_key_value()
            .map(|(&idx, _)| idx)
            .unwrap_or(self.purged_index)
    }

    pub(super) fn last_term(&self) -> u64 {
        self.locs
            .last_key_value()
            .map(|(_, loc)| loc.term)
            .unwrap_or(self.purged_term)
    }

    pub(super) fn last_leader_node(&self) -> NodeId {
        self.locs
            .last_key_value()
            .map(|(_, loc)| loc.leader_node)
            .unwrap_or(self.purged_leader_node)
    }

    pub(super) fn push_hot(&mut self, entry: WalEntry) {
        let idx = entry.index;
        let w = entry.payload.len().saturating_add(64);
        if let Some(old) = self.hot.insert(idx, entry) {
            self.hot_bytes = self
                .hot_bytes
                .saturating_sub(old.payload.len().saturating_add(64));
        }
        self.hot_bytes = self.hot_bytes.saturating_add(w);
        while self.hot.len() > HOT_TAIL_MAX_ENTRIES || self.hot_bytes > HOT_TAIL_MAX_BYTES {
            let Some((&first_idx, _)) = self.hot.first_key_value() else {
                break;
            };
            if let Some(old) = self.hot.remove(&first_idx) {
                self.hot_bytes = self
                    .hot_bytes
                    .saturating_sub(old.payload.len().saturating_add(64));
            }
        }
    }

    pub(super) fn truncate_after(&mut self, last_kept_index: u64) {
        let cut = last_kept_index.saturating_add(1);
        let _ = self.locs.split_off(&cut);
        let removed_hot = self.hot.split_off(&cut);
        let drop_bytes: usize = removed_hot
            .values()
            .map(|e| e.payload.len().saturating_add(64))
            .sum();
        self.hot_bytes = self.hot_bytes.saturating_sub(drop_bytes);
    }

    pub(super) fn purge_upto(
        &mut self,
        purged_index: u64,
        purged_term: u64,
        purged_leader_node: NodeId,
    ) {
        if purged_index <= self.purged_index {
            return;
        }
        self.purged_index = purged_index;
        self.purged_term = purged_term;
        self.purged_leader_node = purged_leader_node;
        let keep_from = purged_index.saturating_add(1);
        self.locs = self.locs.split_off(&keep_from);
        let new_hot = self.hot.split_off(&keep_from);
        self.hot = new_hot;
        self.hot_bytes = self
            .hot
            .values()
            .map(|e| e.payload.len().saturating_add(64))
            .sum();
    }
}

impl NodeSharedWal {
    pub(super) fn rotate_locked(&self, st: &mut WalState) -> Result<()> {
        let do_sync_old = self.sync_log;
        if do_sync_old {
            st.active_file
                .sync_data()
                .map_err(|e| Error::Cluster(e.to_string()))?;
        }
        let old_seq = st.active_seq;
        let old_path = segment_path(&st.dir, old_seq);
        let old_ro = File::open(&old_path).map_err(|e| Error::Cluster(e.to_string()))?;
        let old_gmax = std::mem::take(&mut st.active_group_max);
        let old_pinned = std::mem::take(&mut st.active_pinned);
        st.sealed.push_back(SealedSegment {
            seq: old_seq,
            path: old_path,
            file: Arc::new(old_ro),
            group_max_index: old_gmax,
            pinned_groups: old_pinned,
        });

        let new_seq = old_seq + 1;
        let new_path = segment_path(&st.dir, new_seq);
        let spare = spare_segment_path(&st.dir);
        let new_file = if self.spare_ready.swap(false, Ordering::AcqRel) && spare.exists() {
            std::fs::rename(&spare, &new_path).map_err(|e| Error::Cluster(e.to_string()))?;
            let mut f = open_segment_rw(&new_path).map_err(|e| Error::Cluster(e.to_string()))?;
            f.seek(SeekFrom::Start(0))
                .map_err(|e| Error::Cluster(e.to_string()))?;
            f
        } else {
            // 备文件尚未就绪时立即切到稀疏定长段文件, 绝不在热路径锁内执行 16MiB 同步清零与 sync_all.
            crate::cluster::shared_wal_io::create_fast_segment_file(&new_path, st.segment_bytes)
                .map_err(|e| Error::Cluster(e.to_string()))?
        };
        if self.sync_log {
            let _ = sync_dir(&st.dir);
        }
        self.spare_stop.1.notify_all();

        st.active_seq = new_seq;
        st.active_file = new_file;
        st.active_offset = 0;
        Ok(())
    }

    pub(super) fn gc_sealed_locked(&self, st: &mut WalState) -> Result<()> {
        // 1. O(1) 卸载全部组已过期且不持有最新元数据的旧闭段.
        while let Some(front) = st.sealed.front() {
            if !can_unlink_directly(front, &st.groups) {
                break;
            }
            if let Some(removed) = st.sealed.pop_front() {
                drop(removed.file);
                let _ = std::fs::remove_file(&removed.path);
                self.counters
                    .segments_unlinked
                    .fetch_add(1, Ordering::Relaxed);
            }
        }
        // 2. 若仍有过多闭段且最老段仅含少量长尾存活记录 (典型: 低频 `MetaRaft`), 重写至活跃段后卸载;
        //    绝不重写整段大体积活跃 DataGroup 数据, 防 O(N^2) 写放大与锁停顿.
        let mut compacted = 0usize;
        while st.sealed.len() > st.max_sealed_segments && compacted < 1 {
            let Some(front) = st.sealed.front() else {
                break;
            };
            if !self.is_small_long_tail_segment(st, front) {
                break;
            }
            let Some(front) = st.sealed.pop_front() else {
                break;
            };
            self.rewrite_surviving_records_locked(st, &front)?;
            drop(front.file);
            let _ = std::fs::remove_file(&front.path);
            self.counters
                .segments_compacted
                .fetch_add(1, Ordering::Relaxed);
            self.counters
                .segments_unlinked
                .fetch_add(1, Ordering::Relaxed);
            compacted += 1;
        }
        Ok(())
    }

    fn is_small_long_tail_segment(&self, st: &WalState, seg: &SealedSegment) -> bool {
        let mut live_count = 0usize;
        let mut live_bytes = 0u64;
        for (&gid, &max_idx) in &seg.group_max_index {
            let Some(g) = st.groups.get(&gid) else {
                continue;
            };
            if g.purged_index >= max_idx {
                continue;
            }
            for loc in g.locs.values() {
                if loc.seg_seq == seg.seq {
                    live_count += 1;
                    live_bytes = live_bytes.saturating_add(u64::from(loc.frame_len));
                    if live_count > 256 || live_bytes > 1024 * 1024 {
                        return false;
                    }
                }
            }
        }
        st.active_offset
            .saturating_add(live_bytes.saturating_add(256))
            <= st.segment_bytes
    }

    fn rewrite_surviving_records_locked(
        &self,
        st: &mut WalState,
        seg: &SealedSegment,
    ) -> Result<()> {
        let mut live_entries: Vec<(GroupId, u64, EntryLoc, Bytes)> = Vec::new();
        for (&gid, &max_idx) in &seg.group_max_index {
            let Some(g) = st.groups.get(&gid) else {
                continue;
            };
            if g.purged_index >= max_idx {
                continue;
            }
            for (&idx, &loc) in &g.locs {
                if loc.seg_seq == seg.seq {
                    let payload = if let Some(cached) = g.hot.get(&idx) {
                        cached.payload.clone()
                    } else {
                        pread_record_payload(&seg.file, loc.offset, loc.frame_len)
                            .map_err(|e| Error::Cluster(e.to_string()))?
                    };
                    live_entries.push((gid, idx, loc, payload));
                }
            }
        }
        let mut rewrite_hs: Vec<(GroupId, WalHardState, u64, u64, NodeId)> = Vec::new();
        for &gid in &seg.pinned_groups {
            if let Some(g) = st.groups.get(&gid)
                && (g.hard_state_seg == Some(seg.seq) || g.purged_seg == Some(seg.seq))
            {
                rewrite_hs.push((
                    gid,
                    g.hard_state,
                    g.purged_index,
                    g.purged_term,
                    g.purged_leader_node,
                ));
            }
        }
        if live_entries.is_empty() && rewrite_hs.is_empty() {
            return Ok(());
        }

        let mut buf = Vec::with_capacity(4096);
        let mut rel_locs = Vec::with_capacity(live_entries.len());
        for (gid, idx, loc, payload) in &live_entries {
            let rel = buf.len() as u64;
            let frame_len = encode_frame_into(
                &mut buf,
                loc.kind,
                *gid,
                *idx,
                loc.term,
                loc.leader_node,
                payload,
            )
            .map_err(|e| Error::Cluster(e.to_string()))?;
            rel_locs.push((rel, frame_len as u32));
        }
        for (gid, hs, p_idx, p_term, p_node) in &rewrite_hs {
            if *p_idx > 0 {
                encode_frame_into(
                    &mut buf,
                    WalRecordKind::Purge,
                    *gid,
                    *p_idx,
                    *p_term,
                    *p_node,
                    &[],
                )
                .map_err(|e| Error::Cluster(e.to_string()))?;
            }
            let encoded = hs.encode();
            encode_frame_into(
                &mut buf,
                WalRecordKind::HardState,
                *gid,
                0,
                hs.vote_term,
                hs.vote_node,
                &encoded,
            )
            .map_err(|e| Error::Cluster(e.to_string()))?;
        }
        let base_off = st.active_offset;
        let active_seq = st.active_seq;
        st.active_file
            .write_all(&buf)
            .and_then(|()| st.active_file.sync_data())
            .map_err(|e| Error::Cluster(e.to_string()))?;
        st.active_offset = base_off + buf.len() as u64;

        for (i, (gid, idx, loc, _)) in live_entries.into_iter().enumerate() {
            if let Some(g) = st.groups.get_mut(&gid)
                && let Some(entry_loc) = g.locs.get_mut(&idx)
                && entry_loc.seg_seq == seg.seq
            {
                let (rel, frame_len) = rel_locs[i];
                *entry_loc = EntryLoc {
                    seg_seq: active_seq,
                    offset: base_off + rel,
                    frame_len,
                    ..loc
                };
                let max_e = st.active_group_max.entry(gid).or_insert(0);
                *max_e = (*max_e).max(idx);
            }
        }
        for (gid, _, _, _, _) in rewrite_hs {
            if let Some(g) = st.groups.get_mut(&gid) {
                if g.hard_state_seg == Some(seg.seq) {
                    g.hard_state_seg = Some(active_seq);
                }
                if g.purged_seg == Some(seg.seq) {
                    g.purged_seg = Some(active_seq);
                }
            }
            if !st.active_pinned.contains(&gid) {
                st.active_pinned.push(gid);
            }
        }
        Ok(())
    }
}

fn can_unlink_directly(seg: &SealedSegment, groups: &FxHashMap<GroupId, GroupIndex>) -> bool {
    for (&gid, &max_idx) in &seg.group_max_index {
        if let Some(g) = groups.get(&gid)
            && g.purged_index < max_idx
        {
            return false;
        }
    }
    for &gid in &seg.pinned_groups {
        if let Some(g) = groups.get(&gid)
            && (g.hard_state_seg == Some(seg.seq) || g.purged_seg == Some(seg.seq))
        {
            return false;
        }
    }
    true
}

pub(super) fn replay_segment(
    seq: u64,
    path: &Path,
    groups: &mut FxHashMap<GroupId, GroupIndex>,
    gmax: &mut FxHashMap<GroupId, u64>,
    pinned: &mut Vec<GroupId>,
) -> io::Result<(u64, bool)> {
    scan_segment_file(path, |hdr, payload, offset, frame_len| match hdr.kind {
        WalRecordKind::EntryNormal
        | WalRecordKind::EntryConfChange
        | WalRecordKind::EntryBlank
        | WalRecordKind::EntrySlotControl => {
            let g = groups.entry(hdr.group_id).or_default();
            if hdr.index > g.purged_index {
                g.locs.insert(
                    hdr.index,
                    EntryLoc {
                        seg_seq: seq,
                        offset,
                        frame_len,
                        kind: hdr.kind,
                        term: hdr.term,
                        leader_node: hdr.leader_node,
                    },
                );
                let e = gmax.entry(hdr.group_id).or_insert(0);
                *e = (*e).max(hdr.index);
            }
        }
        WalRecordKind::HardState => {
            if let Some(hs) = WalHardState::decode(payload) {
                let g = groups.entry(hdr.group_id).or_default();
                g.hard_state = hs;
                g.hard_state_seg = Some(seq);
                if !pinned.contains(&hdr.group_id) {
                    pinned.push(hdr.group_id);
                }
            }
        }
        WalRecordKind::TruncateAfter => {
            if let Some(g) = groups.get_mut(&hdr.group_id) {
                g.truncate_after(hdr.index);
            }
        }
        WalRecordKind::Purge => {
            let g = groups.entry(hdr.group_id).or_default();
            g.purge_upto(hdr.index, hdr.term, hdr.leader_node);
            g.purged_seg = Some(seq);
            if !pinned.contains(&hdr.group_id) {
                pinned.push(hdr.group_id);
            }
        }
        WalRecordKind::PurgeGroupAll => {
            groups.remove(&hdr.group_id);
        }
    })
}

pub(super) fn spawn_purge_thread(
    state: Arc<SyncMutex<WalState>>,
    counters: Arc<WalCounters>,
    queue: Arc<(Mutex<Vec<super::PendingPurgeItem>>, Condvar)>,
    stop: Arc<AtomicBool>,
) -> Option<JoinHandle<()>> {
    std::thread::Builder::new()
        .name("aikv-wal-purge".into())
        .spawn(move || {
            let mut local = Vec::new();
            loop {
                {
                    let mut g = queue.0.lock().unwrap_or_else(|e| e.into_inner());
                    while g.is_empty() && local.is_empty() && !stop.load(Ordering::Acquire) {
                        let (ng, _) = queue
                            .1
                            .wait_timeout(g, Duration::from_millis(20))
                            .unwrap_or_else(|e| e.into_inner());
                        g = ng;
                    }
                    if stop.load(Ordering::Acquire) && g.is_empty() {
                        return;
                    }
                    local.append(&mut *g);
                }
                let mut still_pending = Vec::new();
                let mut batch_purges = Vec::new();
                for (gid, p_idx, p_term, p_node, mut rx) in local.drain(..) {
                    match rx.try_recv() {
                        Ok(Ok(())) => batch_purges.push((gid, p_idx, p_term, p_node)),
                        Ok(Err(_)) | Err(tokio::sync::oneshot::error::TryRecvError::Closed) => {}
                        Err(tokio::sync::oneshot::error::TryRecvError::Empty) => {
                            still_pending.push((gid, p_idx, p_term, p_node, rx));
                        }
                    }
                }
                local = still_pending;
                if !batch_purges.is_empty() {
                    let mut st = state.lock();
                    st.write_buf.clear();
                    for &(gid, p_idx, p_term, p_node) in &batch_purges {
                        let _ = encode_frame_into(
                            &mut st.write_buf,
                            WalRecordKind::Purge,
                            gid,
                            p_idx,
                            p_term,
                            p_node,
                            &[],
                        );
                    }
                    let active_seq = st.active_seq;
                    let base_off = st.active_offset;
                    let buf = std::mem::take(&mut st.write_buf);
                    let wr = st
                        .active_file
                        .write_all(&buf)
                        .and_then(|()| st.active_file.sync_data());
                    st.write_buf = buf;
                    if wr.is_ok() {
                        st.active_offset = base_off + st.write_buf.len() as u64;
                        counters.dirty_since_sync.store(false, Ordering::Relaxed);
                        for (gid, p_idx, p_term, p_node) in batch_purges {
                            let g = st.groups.entry(gid).or_default();
                            g.purge_upto(p_idx, p_term, p_node);
                            g.purged_seg = Some(active_seq);
                            if !st.active_pinned.contains(&gid) {
                                st.active_pinned.push(gid);
                            }
                        }
                        while let Some(front) = st.sealed.front() {
                            if !can_unlink_directly(front, &st.groups) {
                                break;
                            }
                            if let Some(removed) = st.sealed.pop_front() {
                                drop(removed.file);
                                let _ = std::fs::remove_file(&removed.path);
                                counters.segments_unlinked.fetch_add(1, Ordering::Relaxed);
                            }
                        }
                    }
                }
                if !local.is_empty() {
                    std::thread::sleep(Duration::from_millis(5));
                }
            }
        })
        .ok()
}

pub(super) fn spawn_spare_prezero_thread(
    dir: PathBuf,
    segment_bytes: u64,
    ready: Arc<AtomicBool>,
    stop: Arc<(Mutex<bool>, Condvar)>,
) -> JoinHandle<()> {
    std::thread::Builder::new()
        .name("aikv-wal-spare".into())
        .spawn(move || {
            let spare = spare_segment_path(&dir);
            loop {
                {
                    let mut guard = stop.0.lock().unwrap_or_else(|e| e.into_inner());
                    while !*guard && ready.load(Ordering::Acquire) {
                        guard = stop.1.wait(guard).unwrap_or_else(|e| e.into_inner());
                    }
                    if *guard {
                        let _ = std::fs::remove_file(&spare);
                        return;
                    }
                }
                if create_prezeroed_file(&spare, segment_bytes).is_ok() {
                    ready.store(true, Ordering::Release);
                }
            }
        })
        .unwrap_or_else(|_| std::thread::spawn(|| {}))
}

pub(super) fn spawn_async_sync_thread(
    state: Arc<SyncMutex<WalState>>,
    counters: Arc<WalCounters>,
    interval: Duration,
    stop: Arc<(Mutex<bool>, Condvar)>,
) -> JoinHandle<()> {
    std::thread::Builder::new()
        .name("aikv-wal-sync".into())
        .spawn(move || {
            loop {
                let should_stop = {
                    let guard = stop.0.lock().unwrap_or_else(|e| e.into_inner());
                    let (g, _) = stop
                        .1
                        .wait_timeout_while(guard, interval, |s| !*s)
                        .unwrap_or_else(|e| e.into_inner());
                    *g
                };
                if should_stop {
                    return;
                }
                if !counters.dirty_since_sync.swap(false, Ordering::Relaxed) {
                    continue;
                }
                let res = state.lock().active_file.sync_data();
                match res {
                    Ok(()) => {
                        counters.async_sync_count.fetch_add(1, Ordering::Relaxed);
                    }
                    Err(_) => {
                        counters.dirty_since_sync.store(true, Ordering::Relaxed);
                        counters.async_sync_failures.fetch_add(1, Ordering::Relaxed);
                    }
                }
            }
        })
        .unwrap_or_else(|_| std::thread::spawn(|| {}))
}
