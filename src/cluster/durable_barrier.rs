//! `DurableApplyBarrier`: 集群关闭 `DataDB` 本地 WAL 时的持久化应用水位协调器.
//!
//! 普通 `purge` 请求只登记到后台协调线程, 不阻塞 `RaftCore`; 协调线程合并多个组的
//! 刷盘请求, 批量刷业务列族并写入持久化位点/成员配置, 确认持久化后由调用侧回收日志.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use parking_lot::{Condvar, Mutex};
use rustc_hash::FxHashMap;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio::sync::oneshot;

use crate::cluster::data_sm::{data_membership_key, data_meta_key};
use crate::cluster::types::{ClusterLogId, ClusterMembership, GroupId, encode_bin};
use crate::common::{Error, Result};
use crate::storage::{CfKind, DataDB};

pub(crate) type BarrierDone = oneshot::Sender<Result<()>>;

const PURGE_COALESCE_DELAY: Duration = Duration::from_millis(5);

enum BarrierCmd {
    GroupPurge {
        group_id: GroupId,
        upto_index: u64,
        done: BarrierDone,
    },
    MetaPurge {
        done: BarrierDone,
    },
}

#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct BarrierStats {
    pub flush_batches: u64,
    pub flush_failures: u64,
    pub pending_purges: usize,
    pub max_applied_durable_lag: u64,
}

#[derive(Clone, Default)]
struct GroupDurableState {
    applied: Option<ClusterLogId>,
    durable: Option<ClusterLogId>,
    membership: Option<ClusterMembership>,
}

#[derive(Default)]
struct BarrierState {
    groups: FxHashMap<GroupId, GroupDurableState>,
    flush_batches: u64,
    flush_failures: u64,
    pending_purges: usize,
    last_error: Option<String>,
}

struct Shared {
    db: Arc<DataDB>,
    flush_lock: Mutex<()>,
    state: Mutex<BarrierState>,
    apply_cv: Condvar,
    waiting_for_apply: AtomicBool,
    #[cfg(test)]
    fail_next_flush: AtomicBool,
}

struct BarrierInner {
    shared: Arc<Shared>,
    enabled: bool,
    tx: Option<UnboundedSender<BarrierCmd>>,
    worker: Mutex<Option<JoinHandle<()>>>,
}

impl Drop for BarrierInner {
    fn drop(&mut self) {
        let _ = self.tx.take();
        if let Some(handle) = self.worker.lock().take() {
            let _ = handle.join();
        }
    }
}

/// 集群状态机持久化应用水位协调器 (仅在 `DataDB` 本地 WAL 关闭时生效).
#[derive(Clone)]
pub(crate) struct DurableApplyBarrier {
    inner: Arc<BarrierInner>,
}

impl DurableApplyBarrier {
    pub(crate) fn new(db: Arc<DataDB>, enabled: bool) -> Self {
        let shared = Arc::new(Shared {
            db,
            flush_lock: Mutex::new(()),
            state: Mutex::new(BarrierState::default()),
            apply_cv: Condvar::new(),
            waiting_for_apply: AtomicBool::new(false),
            #[cfg(test)]
            fail_next_flush: AtomicBool::new(false),
        });
        let (tx, worker) = if enabled {
            let (tx, rx) = unbounded_channel();
            let worker_shared = Arc::clone(&shared);
            match thread::Builder::new()
                .name("aikv-durable-barrier".into())
                .spawn(move || run_worker(worker_shared, rx))
            {
                Ok(handle) => (Some(tx), Some(handle)),
                Err(err) => {
                    tracing::error!(error = %err, "failed to spawn durable barrier worker");
                    (None, None)
                }
            }
        } else {
            (None, None)
        };
        Self {
            inner: Arc::new(BarrierInner {
                shared,
                enabled,
                tx,
                worker: Mutex::new(worker),
            }),
        }
    }

    pub(crate) fn is_enabled(&self) -> bool {
        self.inner.enabled
    }

    /// 记录某 `DataGroup` 最新已应用到内存表 (但未必已刷盘) 的日志位点与可选成员配置.
    pub(crate) fn note_group_applied(
        &self,
        group_id: GroupId,
        applied: Option<ClusterLogId>,
        membership: Option<ClusterMembership>,
    ) {
        if !self.inner.enabled {
            return;
        }
        {
            let mut state = self.inner.shared.state.lock();
            let entry = state.groups.entry(group_id).or_default();
            entry.applied = applied;
            if let Some(membership) = membership {
                entry.membership = Some(membership);
            }
        }
        if self.inner.shared.waiting_for_apply.load(Ordering::Acquire) {
            self.inner.shared.apply_cv.notify_all();
        }
    }

    /// 将数据组日志裁剪请求异步入队, 由后台线程完成刷盘后通知调用侧回收日志.
    pub(crate) fn enqueue_group_purge(
        &self,
        group_id: GroupId,
        upto_index: u64,
        done: BarrierDone,
    ) -> bool {
        if !self.inner.enabled {
            return false;
        }
        let Some(tx) = &self.inner.tx else {
            return false;
        };
        tx.send(BarrierCmd::GroupPurge {
            group_id,
            upto_index,
            done,
        })
        .is_ok()
    }

    /// 将 `MetaRaft` 日志裁剪前的 `RaftMetaCF` 刷盘请求异步入队.
    pub(crate) fn enqueue_meta_purge(&self, done: BarrierDone) -> bool {
        if !self.inner.enabled {
            return false;
        }
        let Some(tx) = &self.inner.tx else {
            return false;
        };
        tx.send(BarrierCmd::MetaPurge { done }).is_ok()
    }

    fn group_state(&self, group_id: GroupId) -> Option<GroupDurableState> {
        self.inner
            .shared
            .state
            .lock()
            .groups
            .get(&group_id)
            .cloned()
    }

    /// 将指定组业务列族刷盘, 再持久化应用位点与成员配置到 `RaftMetaCF`, 要求持久化位点不落后于 `min_index`.
    pub(crate) fn flush_group_until(&self, group_id: GroupId, min_index: u64) -> Result<()> {
        if !self.inner.enabled {
            return Ok(());
        }
        let state = self.group_state(group_id);
        let applied_index = state
            .as_ref()
            .and_then(|s| s.applied)
            .map_or(0, |id| id.index());
        if applied_index < min_index {
            return Err(Error::Cluster(format!(
                "durable barrier refuses to purge group {group_id} log up to {min_index}: applied durable state only {applied_index}"
            )));
        }
        self.sync_flush_groups(&[(group_id, state)])
    }

    /// 将指定组当前已应用数据与位点立即持久化, 不校验最小日志索引 (用于离组清理/同步控制面).
    pub(crate) fn flush_group_latest(&self, group_id: GroupId) -> Result<()> {
        if !self.inner.enabled {
            return Ok(());
        }
        let state = self.group_state(group_id);
        self.sync_flush_groups(&[(group_id, state)])
    }

    /// `MetaRaft` 状态与路由快照同处 `RaftMetaCF`, 日志裁剪前仅需确保该列族已持久化.
    pub(crate) fn flush_meta(&self) -> Result<()> {
        if !self.inner.enabled {
            return Ok(());
        }
        let _serial = self.inner.shared.flush_lock.lock();
        #[cfg(test)]
        if self.injected_failure() {
            return Err(Error::Cluster("injected barrier flush failure".into()));
        }
        self.inner.shared.db.flush_raft_meta_cf()?;
        self.inner.shared.state.lock().flush_batches += 1;
        Ok(())
    }

    fn sync_flush_groups(&self, groups: &[(GroupId, Option<GroupDurableState>)]) -> Result<()> {
        let _serial = self.inner.shared.flush_lock.lock();
        #[cfg(test)]
        if self.injected_failure() {
            return Err(Error::Cluster("injected barrier flush failure".into()));
        }
        match flush_groups_batch(&self.inner.shared.db, groups) {
            Ok(()) => {
                let mut state = self.inner.shared.state.lock();
                state.flush_batches += 1;
                for (group_id, group) in groups {
                    let Some(group) = group else { continue };
                    let Some(applied) = group.applied else {
                        continue;
                    };
                    let entry = state.groups.entry(*group_id).or_default();
                    let replace = entry
                        .durable
                        .is_none_or(|durable| applied.index() >= durable.index());
                    if replace {
                        entry.durable = Some(applied);
                    }
                }
                Ok(())
            }
            Err(err) => {
                let mut state = self.inner.shared.state.lock();
                state.flush_failures = state.flush_failures.saturating_add(1);
                state.last_error = Some(err.to_string());
                Err(err)
            }
        }
    }

    #[cfg(test)]
    fn injected_failure(&self) -> bool {
        self.inner
            .shared
            .fail_next_flush
            .swap(false, Ordering::SeqCst)
    }

    pub(crate) fn stats(&self) -> BarrierStats {
        if !self.inner.enabled {
            return BarrierStats::default();
        }
        let state = self.inner.shared.state.lock();
        let mut max_applied_durable_lag = 0u64;
        for group in state.groups.values() {
            if let Some(applied) = group.applied {
                let durable = group.durable.map_or(0, |id| id.index());
                max_applied_durable_lag =
                    max_applied_durable_lag.max(applied.index().saturating_sub(durable));
            }
        }
        BarrierStats {
            flush_batches: state.flush_batches,
            flush_failures: state.flush_failures,
            pending_purges: state.pending_purges,
            max_applied_durable_lag,
        }
    }

    #[cfg(test)]
    pub(crate) fn barrier_stats(&self) -> (u64, u64, usize, Option<String>) {
        let stats = self.stats();
        (
            stats.flush_batches,
            stats.flush_failures,
            stats.pending_purges,
            self.inner.shared.state.lock().last_error.clone(),
        )
    }
}

fn flush_groups_batch(db: &DataDB, groups: &[(GroupId, Option<GroupDurableState>)]) -> Result<()> {
    db.flush_data_cfs()?;
    let marker_count: usize = groups
        .iter()
        .filter_map(|(_, state)| state.as_ref())
        .map(|state| 1 + usize::from(state.membership.is_some()))
        .sum();
    if marker_count > 0 {
        let mut wb = db.new_write_batch(marker_count);
        for (group_id, state) in groups {
            let Some(state) = state else { continue };
            let meta_val = encode_bin(&state.applied)?;
            wb.put_cf(
                db.cf_handle(CfKind::RaftMeta),
                &data_meta_key(*group_id),
                &meta_val,
            );
            if let Some(membership) = &state.membership {
                let membership_val = encode_bin(membership)?;
                wb.put_cf(
                    db.cf_handle(CfKind::RaftMeta),
                    &data_membership_key(*group_id),
                    &membership_val,
                );
            }
        }
        if !wb.is_empty() {
            db.write_raw_batch(wb, false)?;
        }
    }
    db.flush_raft_meta_cf()?;
    Ok(())
}

struct PendingPurge {
    upto_index: u64,
    waiters: Vec<BarrierDone>,
}

struct Worker {
    shared: Arc<Shared>,
    rx: UnboundedReceiver<BarrierCmd>,
    pending_purges: FxHashMap<GroupId, PendingPurge>,
    pending_meta: Vec<BarrierDone>,
}

impl Worker {
    fn ingest(&mut self, cmd: BarrierCmd) {
        match cmd {
            BarrierCmd::GroupPurge {
                group_id,
                upto_index,
                done,
            } => {
                let entry = self.pending_purges.entry(group_id).or_insert(PendingPurge {
                    upto_index,
                    waiters: Vec::new(),
                });
                entry.upto_index = entry.upto_index.max(upto_index);
                entry.waiters.push(done);
            }
            BarrierCmd::MetaPurge { done } => self.pending_meta.push(done),
        }
        self.shared.state.lock().pending_purges = self.pending_purges.len();
    }

    fn drain(&mut self) -> bool {
        let mut received = false;
        while let Ok(cmd) = self.rx.try_recv() {
            received = true;
            self.ingest(cmd);
        }
        received
    }

    fn process(&mut self) -> bool {
        let group_states = self.shared.state.lock().groups.clone();
        let mut resolve_groups: Vec<GroupId> = Vec::new();
        let mut flush_groups: Vec<(GroupId, Option<GroupDurableState>)> = Vec::new();
        for (&group_id, pending) in &self.pending_purges {
            let state = group_states.get(&group_id);
            let durable_index = state
                .and_then(|state| state.durable)
                .map_or(0, |id| id.index());
            let applied_index = state
                .and_then(|state| state.applied)
                .map_or(0, |id| id.index());
            if durable_index >= pending.upto_index {
                resolve_groups.push(group_id);
            } else if applied_index >= pending.upto_index {
                flush_groups.push((group_id, state.cloned()));
            }
        }
        for group_id in resolve_groups {
            self.complete_purge(group_id, Ok(()));
        }
        let need_meta = !self.pending_meta.is_empty();
        if !flush_groups.is_empty() || need_meta {
            let result = self.execute_flush(&flush_groups, need_meta);
            match result {
                Ok(()) => {
                    for (group_id, _) in &flush_groups {
                        self.complete_purge(*group_id, Ok(()));
                    }
                    for waiter in self.pending_meta.drain(..) {
                        let _ = waiter.send(Ok(()));
                    }
                }
                Err(err) => {
                    let message = err.to_string();
                    for (group_id, _) in &flush_groups {
                        self.complete_purge(*group_id, Err(Error::Cluster(message.clone())));
                    }
                    for waiter in self.pending_meta.drain(..) {
                        let _ = waiter.send(Err(Error::Cluster(message.clone())));
                    }
                }
            }
        }
        self.shared.state.lock().pending_purges = self.pending_purges.len();
        !self.pending_purges.is_empty() || !self.pending_meta.is_empty()
    }

    fn execute_flush(
        &self,
        flush_groups: &[(GroupId, Option<GroupDurableState>)],
        _need_meta: bool,
    ) -> Result<()> {
        let _serial = self.shared.flush_lock.lock();
        #[cfg(test)]
        if self.shared.fail_next_flush.swap(false, Ordering::SeqCst) {
            let mut state = self.shared.state.lock();
            state.flush_failures = state.flush_failures.saturating_add(1);
            state.last_error = Some("injected barrier flush failure".into());
            return Err(Error::Cluster("injected barrier flush failure".into()));
        }
        let result = if flush_groups.is_empty() {
            self.shared.db.flush_raft_meta_cf()
        } else {
            flush_groups_batch(&self.shared.db, flush_groups)
        };
        match result {
            Ok(()) => {
                let mut state = self.shared.state.lock();
                state.flush_batches += 1;
                for (group_id, group) in flush_groups {
                    let Some(group) = group else { continue };
                    let Some(applied) = group.applied else {
                        continue;
                    };
                    let entry = state.groups.entry(*group_id).or_default();
                    let replace = entry
                        .durable
                        .is_none_or(|durable| applied.index() >= durable.index());
                    if replace {
                        entry.durable = Some(applied);
                    }
                }
                Ok(())
            }
            Err(err) => {
                let mut state = self.shared.state.lock();
                state.flush_failures = state.flush_failures.saturating_add(1);
                state.last_error = Some(err.to_string());
                Err(err)
            }
        }
    }

    fn complete_purge(&mut self, group_id: GroupId, result: Result<()>) {
        let Some(pending) = self.pending_purges.remove(&group_id) else {
            return;
        };
        let message = result.as_ref().err().map(ToString::to_string);
        for waiter in pending.waiters {
            let reply = match &message {
                Some(message) => Err(Error::Cluster(message.clone())),
                None => Ok(()),
            };
            let _ = waiter.send(reply);
        }
    }

    fn fail_all_pending(&mut self) {
        let message = "durable barrier stopped".to_string();
        let purges: Vec<GroupId> = self.pending_purges.keys().copied().collect();
        for group_id in purges {
            self.complete_purge(group_id, Err(Error::Cluster(message.clone())));
        }
        for waiter in self.pending_meta.drain(..) {
            let _ = waiter.send(Err(Error::Cluster(message.clone())));
        }
        self.shared.state.lock().pending_purges = 0;
    }
}

fn run_worker(shared: Arc<Shared>, rx: UnboundedReceiver<BarrierCmd>) {
    let mut worker = Worker {
        shared: Arc::clone(&shared),
        rx,
        pending_purges: FxHashMap::default(),
        pending_meta: Vec::new(),
    };
    loop {
        let fresh;
        if worker.pending_purges.is_empty() && worker.pending_meta.is_empty() {
            match worker.rx.blocking_recv() {
                Some(cmd) => {
                    worker.ingest(cmd);
                    let mut received = true;
                    received |= worker.drain();
                    fresh = received;
                }
                None => break,
            }
        } else {
            fresh = worker.drain();
        }
        if fresh && (!worker.pending_purges.is_empty() || !worker.pending_meta.is_empty()) {
            // 短暂合批窗口: 只延迟后台刷盘与日志回收, 不阻塞 purge 调用与 RaftCore.
            thread::sleep(PURGE_COALESCE_DELAY);
            worker.drain();
        }
        let has_pending = worker.process();
        if worker.rx.is_closed() && (has_pending || !worker.pending_purges.is_empty()) {
            worker.fail_all_pending();
            break;
        }
        if has_pending {
            shared.waiting_for_apply.store(true, Ordering::Release);
            let mut guard = shared.state.lock();
            shared
                .apply_cv
                .wait_for(&mut guard, Duration::from_millis(20));
            drop(guard);
            shared.waiting_for_apply.store(false, Ordering::Release);
        } else if worker.rx.is_closed() {
            break;
        }
    }
    worker.fail_all_pending();
}

#[cfg(test)]
#[path = "durable_barrier_tests.rs"]
mod tests;
