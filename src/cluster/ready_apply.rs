//! `ReadyDriver` 单线程事件循环与同步状态机应用 (`MetaState` / `DataDB` / `Witness`).

use std::collections::{BTreeSet, VecDeque};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use bytes::Bytes;
use parking_lot::RwLock as SyncRwLock;
use rustc_hash::FxHashMap;
use tokio::sync::{Notify, oneshot};

use super::{
    DriverCmd, DriverQueue, META_SM_KEY, ManagedGroup, ReadyDataMeta, ReadyMetaState,
    TICK_INTERVAL, ready_data_meta_key,
};
use crate::cluster::consensus::{ForwardInfo, GroupMetrics, ProposeError, ReadError};
use crate::cluster::durable_barrier::DurableApplyBarrier;
use crate::cluster::migration::SlotOwnerFence;
use crate::cluster::raft_core::{ConfChangeCmd, CoreConfig, RaftCore, RaftWireMsg, ReadyBatch};
use crate::cluster::ready_net::ReadyNetDispatcher;
use crate::cluster::route::{RouteSnapshot, RouteStore, apply_meta_command};
use crate::cluster::rpc::RpcClientPool;
use crate::cluster::shared_wal::{NodeSharedWal, WalEntry, WalWriteOp};
use crate::cluster::shared_wal_io::WalRecordKind;
use crate::cluster::snapshot_transfer::SnapshotReceiver;
use crate::cluster::types::{
    GroupId, META_GROUP_ID, NodeId, RaftPayload, RaftResponse, decode_bin, encode_bin,
};
use crate::common::{Error, Result};
use crate::storage::{CfKind, DataDB, StorageBatch, StorageOp, StoreView};

#[path = "ready_ops.rs"]
mod ops;

pub(super) struct DriverRunner {
    pub(super) node_id: NodeId,
    pub(super) heartbeat_ticks: u32,
    pub(super) election_min_ticks: u32,
    pub(super) election_max_ticks: u32,
    pub(super) snapshot_logs_threshold: u64,
    pub(super) queue: Arc<DriverQueue>,
    pub(super) wal: Arc<NodeSharedWal>,
    pub(super) data_db: Arc<DataDB>,
    pub(super) route_store: RouteStore,
    pub(super) slot_fence: Arc<SlotOwnerFence>,
    pub(super) rpc_pool: Arc<RpcClientPool>,
    pub(super) snap_dir: PathBuf,
    pub(super) snap_receiver: Arc<SnapshotReceiver>,
    pub(super) net: ReadyNetDispatcher,
    pub(super) barrier: Option<DurableApplyBarrier>,
    pub(super) runtime_handle: tokio::runtime::Handle,
    pub(super) groups: FxHashMap<GroupId, ManagedGroup>,
}

impl DriverRunner {
    pub(super) fn run(&mut self) {
        let mut next_tick = Instant::now() + TICK_INTERVAL;
        let mut batch = Vec::with_capacity(128);
        let mut readys: FxHashMap<GroupId, ReadyBatch> = FxHashMap::default();
        loop {
            batch.clear();
            self.queue.drain_or_wait(next_tick, &mut batch);
            let mut should_stop = false;
            readys.clear();

            for cmd in batch.drain(..) {
                match cmd {
                    DriverCmd::Shutdown => should_stop = true,
                    DriverCmd::AddGroup {
                        group_id,
                        metrics,
                        fast_state,
                        lease_until_ns,
                        notify,
                        done,
                    } => {
                        let res = self.handle_add_group(
                            group_id,
                            metrics,
                            fast_state,
                            lease_until_ns,
                            notify,
                        );
                        let _ = done.send(res);
                    }
                    DriverCmd::RemoveGroup { group_id, done } => {
                        self.groups.remove(&group_id);
                        let _ = self
                            .wal
                            .append_batch(&[WalWriteOp::PurgeGroupAll { group_id }], true);
                        let _ = done.send(());
                    }
                    DriverCmd::InitGroup {
                        group_id,
                        voters,
                        learners,
                        done,
                    } => {
                        if let Some(mg) = self.groups.get_mut(&group_id) {
                            mg.core.bootstrap_membership(voters, learners);
                            let out = readys.entry(group_id).or_default();
                            let wal = &self.wal;
                            let reader = |s: u64, e: u64| {
                                wal.read_entries(group_id, s, e).unwrap_or_default()
                            };
                            mg.core.tick(out, &reader);
                            let _ = done.send(Ok(()));
                        } else {
                            let _ =
                                done.send(Err(Error::Cluster(format!("group {group_id} missing"))));
                        }
                    }
                    DriverCmd::Propose {
                        group_id,
                        payload,
                        done,
                    } => self.handle_propose(group_id, payload, done, &mut readys),
                    DriverCmd::ConfChange {
                        group_id,
                        cmd,
                        done,
                    } => self.handle_conf_change(group_id, cmd, done, &mut readys),
                    DriverCmd::LinearRead { group_id, done } => {
                        self.handle_linear_read(group_id, done, &mut readys)
                    }
                    DriverCmd::TransferLeader {
                        group_id,
                        target,
                        done,
                    } => {
                        let ok = self.groups.get_mut(&group_id).is_some_and(|mg| {
                            mg.lease_until_ns
                                .store(0, std::sync::atomic::Ordering::Release);
                            mg.core
                                .transfer_leader(target, readys.entry(group_id).or_default())
                        });
                        let _ = done.send(if ok {
                            Ok(())
                        } else {
                            Err(Error::TryAgain("transfer leader rejected".into()))
                        });
                    }
                    DriverCmd::InboundBatch(msgs) => {
                        for msg in msgs {
                            let gid = msg.group_id;
                            let is_ack = matches!(
                                msg.payload,
                                crate::cluster::raft_core::RaftMsgPayload::AppendResp { .. }
                            );
                            let Some(mg) = self.groups.get_mut(&gid) else {
                                continue;
                            };
                            let out = readys.entry(gid).or_default();
                            let wal = &self.wal;
                            let reader =
                                |s: u64, e: u64| wal.read_entries(gid, s, e).unwrap_or_default();
                            mg.core.step(msg, out, &reader);
                            // T35: 心跳 AppendResp 常产出空 ReadyBatch, 必须就地续租 lease_until_ns.
                            if is_ack {
                                mg.refresh_lease();
                            }
                        }
                    }
                    DriverCmd::TriggerHeartbeat(gid) => {
                        if let Some(mg) = self.groups.get_mut(&gid) {
                            let out = readys.entry(gid).or_default();
                            let wal = &self.wal;
                            let reader =
                                |s: u64, e: u64| wal.read_entries(gid, s, e).unwrap_or_default();
                            mg.core.tick(out, &reader);
                        }
                    }
                    DriverCmd::TriggerSnapshot { group_id, done } => {
                        self.handle_trigger_snapshot(group_id, Some(done));
                    }
                    DriverCmd::SnapshotSent {
                        group_id,
                        target,
                        term,
                        last_index,
                        success,
                    } => {
                        self.handle_snapshot_sent(group_id, target, term, last_index, success);
                    }
                    DriverCmd::InstallCommittedSnapshot { meta, route, done } => {
                        self.handle_install_committed_snapshot(meta, route, done);
                    }
                    DriverCmd::HeavyApplyDone {
                        group_id,
                        applied_index,
                        applied_term,
                        err,
                    } => {
                        self.handle_heavy_apply_done(group_id, applied_index, applied_term, err);
                    }
                }
            }

            let now = Instant::now();
            if now >= next_tick {
                next_tick = now + TICK_INTERVAL;
                for (&gid, mg) in &mut self.groups {
                    let out = readys.entry(gid).or_default();
                    let wal = &self.wal;
                    let reader = |s: u64, e: u64| wal.read_entries(gid, s, e).unwrap_or_default();
                    mg.core.tick(out, &reader);
                }
            }

            if !readys.is_empty() {
                self.flush_ready_round(&mut readys);
            }
            if should_stop {
                return;
            }
        }
    }

    fn handle_add_group(
        &mut self,
        group_id: GroupId,
        metrics: Arc<SyncRwLock<GroupMetrics>>,
        fast_state: Arc<std::sync::atomic::AtomicU64>,
        lease_until_ns: Arc<std::sync::atomic::AtomicU64>,
        notify: Arc<Notify>,
    ) -> Result<()> {
        let hs = self.wal.hard_state(group_id);
        let (purged_idx, purged_term, last_idx, last_term, _) = self.wal.log_bounds(group_id);
        let (voters, learners, meta_snapshot, persisted_applied) = if group_id == META_GROUP_ID {
            match self.data_db.get_pinned(CfKind::RaftMeta, META_SM_KEY)? {
                Some(raw) => {
                    let st: ReadyMetaState = decode_bin(&raw)?;
                    self.slot_fence.sync_from_route(&st.snapshot);
                    self.route_store.publish(st.snapshot.clone());
                    (
                        st.voters,
                        st.learners,
                        Some(st.snapshot),
                        (st.last_applied_index, st.last_applied_term),
                    )
                }
                None => (
                    BTreeSet::new(),
                    BTreeSet::new(),
                    Some(RouteSnapshot::new_empty()),
                    (0, 0),
                ),
            }
        } else {
            let key = ready_data_meta_key(group_id);
            match self.data_db.get_pinned(CfKind::RaftMeta, &key)? {
                Some(raw) => {
                    let st: ReadyDataMeta = decode_bin(&raw)?;
                    (
                        st.voters,
                        st.learners,
                        None,
                        (st.last_applied_index, st.last_applied_term),
                    )
                }
                None => (BTreeSet::new(), BTreeSet::new(), None, (0, 0)),
            }
        };
        let cfg = CoreConfig {
            group_id,
            node_id: self.node_id,
            heartbeat_ticks: self.heartbeat_ticks,
            election_min_ticks: self.election_min_ticks,
            election_max_ticks: self.election_max_ticks,
            lease_ticks: (self.election_min_ticks / 2).max(1),
        };
        let mut core = RaftCore::new(
            cfg,
            hs,
            purged_idx,
            purged_term,
            last_idx,
            last_term,
            voters,
            learners,
        );
        if last_idx > purged_idx {
            let tail_start = last_idx.saturating_sub(255).max(purged_idx + 1);
            let entries = self.wal.read_entries(group_id, tail_start, last_idx)?;
            core.seed_mem_log(entries);
        }
        if persisted_applied.0 > 0 {
            core.seed_applied_state(persisted_applied.0, persisted_applied.1);
        }
        let mut mg = ManagedGroup {
            group_id,
            core,
            metrics,
            fast_state,
            lease_until_ns,
            last_metrics_key: u64::MAX,
            last_term_key: (u64::MAX, false, usize::MAX, usize::MAX),
            last_metrics_at: Instant::now(),
            notify,
            pending_writes: Vec::new(),
            pending_conf: Vec::new(),
            pending_reads: FxHashMap::default(),
            meta_snapshot,
            heavy_op_inflight: false,
            pending_apply_queue: VecDeque::new(),
            snapshot_build_inflight: false,
        };
        mg.refresh_metrics(self.node_id);
        self.groups.insert(group_id, mg);
        Ok(())
    }

    fn handle_propose(
        &mut self,
        group_id: GroupId,
        payload: RaftPayload,
        done: oneshot::Sender<std::result::Result<RaftResponse, ProposeError>>,
        readys: &mut FxHashMap<GroupId, ReadyBatch>,
    ) {
        let Some(mg) = self.groups.get_mut(&group_id) else {
            let _ = done.send(Err(ProposeError::Other(format!(
                "group {group_id} missing"
            ))));
            return;
        };
        let (kind, bytes) = match &payload {
            RaftPayload::DataBatch(b) => (WalRecordKind::EntryNormal, b.clone()),
            RaftPayload::InstallSlotRange { .. } | RaftPayload::PurgeMigratedSlot { .. } => {
                match encode_bin(&payload) {
                    Ok(v) => (WalRecordKind::EntrySlotControl, Bytes::from(v)),
                    Err(e) => {
                        let _ = done.send(Err(ProposeError::Other(e.to_string())));
                        return;
                    }
                }
            }
            other => match encode_bin(other) {
                Ok(v) => (WalRecordKind::EntryNormal, Bytes::from(v)),
                Err(e) => {
                    let _ = done.send(Err(ProposeError::Other(e.to_string())));
                    return;
                }
            },
        };
        let out = readys.entry(group_id).or_default();
        let wal = &self.wal;
        let reader = |s: u64, e: u64| wal.read_entries(group_id, s, e).unwrap_or_default();
        match mg.core.propose(kind, bytes, out, &reader) {
            Ok(idx) => mg.pending_writes.push((idx, done)),
            Err(leader_id) => {
                let _ = done.send(Err(ProposeError::Forward(ForwardInfo {
                    leader_id,
                    is_transfer: false,
                })));
            }
        }
    }

    fn handle_conf_change(
        &mut self,
        group_id: GroupId,
        cmd: ConfChangeCmd,
        done: oneshot::Sender<Result<()>>,
        readys: &mut FxHashMap<GroupId, ReadyBatch>,
    ) {
        let Some(mg) = self.groups.get_mut(&group_id) else {
            let _ = done.send(Err(Error::Cluster(format!("group {group_id} missing"))));
            return;
        };
        let Ok(raw) = postcard::to_allocvec(&cmd) else {
            let _ = done.send(Err(Error::Codec("encode conf change failed".into())));
            return;
        };
        let out = readys.entry(group_id).or_default();
        let wal = &self.wal;
        let reader = |s: u64, e: u64| wal.read_entries(group_id, s, e).unwrap_or_default();
        match mg.core.propose(
            WalRecordKind::EntryConfChange,
            Bytes::from(raw),
            out,
            &reader,
        ) {
            Ok(idx) => mg.pending_conf.push((idx, done)),
            Err(_) => {
                let _ = done.send(Err(Error::TryAgain("not group leader".into())));
            }
        }
    }

    fn handle_linear_read(
        &mut self,
        group_id: GroupId,
        done: oneshot::Sender<std::result::Result<(), ReadError>>,
        readys: &mut FxHashMap<GroupId, ReadyBatch>,
    ) {
        let Some(mg) = self.groups.get_mut(&group_id) else {
            let _ = done.send(Err(ReadError::Other(format!("group {group_id} missing"))));
            return;
        };
        let out = readys.entry(group_id).or_default();
        let wal = &self.wal;
        let reader = |s: u64, e: u64| wal.read_entries(group_id, s, e).unwrap_or_default();
        match mg.core.read_linearizable(out, &reader) {
            Ok((None, _)) => {
                mg.refresh_lease();
                let _ = done.send(Ok(()));
            }
            Ok((Some(ctx), _)) => {
                mg.pending_reads.insert(ctx, done);
            }
            Err(leader_id) => {
                let _ = done.send(Err(ReadError::Forward(ForwardInfo {
                    leader_id,
                    is_transfer: false,
                })));
            }
        }
    }

    /// 核心批处理流水线 (Raft §10.2.1): 先发网 `MultiRaftBatch`, 再写 `NodeSharedWal`, 最后应用并回调.
    fn flush_ready_round(&mut self, readys: &mut FxHashMap<GroupId, ReadyBatch>) {
        let mut all_outbound: Vec<RaftWireMsg> = Vec::new();
        let mut wal_ops: Vec<WalWriteOp> = Vec::new();
        let mut durable_max: Vec<(GroupId, u64)> = Vec::new();
        let mut dirty_groups: Vec<GroupId> = Vec::new();

        for (&gid, rb) in readys.iter_mut() {
            if rb.is_empty() {
                continue;
            }
            if rb.need_broadcast
                && let Some(mg) = self.groups.get_mut(&gid)
            {
                let wal = &self.wal;
                let reader = |s: u64, e: u64| wal.read_entries(gid, s, e).unwrap_or_default();
                mg.core.flush_pending_broadcast(rb, &reader);
            }
            dirty_groups.push(gid);
            if !rb.outbound_msgs.is_empty() {
                all_outbound.append(&mut rb.outbound_msgs);
            }
            if let Some(keep) = rb.wal_truncate_after.take() {
                wal_ops.push(WalWriteOp::TruncateAfter {
                    group_id: gid,
                    last_kept_index: keep,
                });
            }
            if !rb.wal_entries.is_empty() {
                if let Some(last) = rb.wal_entries.last() {
                    durable_max.push((gid, last.index));
                }
                wal_ops.push(WalWriteOp::AppendEntries {
                    group_id: gid,
                    entries: std::mem::take(&mut rb.wal_entries),
                });
            }
            if let Some((hs, hs_force_sync)) = rb.hard_state_to_save.take() {
                wal_ops.push(WalWriteOp::SaveHardState {
                    group_id: gid,
                    state: hs,
                    force_sync: hs_force_sync,
                });
            }
        }

        // Step 1: 先将全部组出站消息按 peer 单帧非阻塞发出 (与本地 WAL 落盘重叠!).
        if !all_outbound.is_empty() {
            self.net.send_grouped(all_outbound);
        }

        // Step 2: 合并全部组日志与状态为 1 次顺序 write + 至多 1 次 fdatasync.
        if !wal_ops.is_empty()
            && let Err(err) = self.wal.append_batch(&wal_ops, false)
        {
            tracing::error!(error = %err, "NodeSharedWal append_batch failed");
        }

        // Step 3: 推进持久化水位, 检查是否立即触发新提交 (Leader 并行收 ack 场景).
        for (gid, max_idx) in durable_max {
            if let Some(mg) = self.groups.get_mut(&gid) {
                let rb = readys.entry(gid).or_default();
                mg.core.on_wal_persisted(max_idx, rb);
            }
        }

        // Step 4: 应用已提交条目至 MetaState / DataDB (Witness 跳过业务 CF) 并立即唤醒客户端 waiters.
        let mut follow_outbound = Vec::new();
        let mut snap_jobs: Vec<(GroupId, Vec<NodeId>)> = Vec::new();
        for gid in dirty_groups {
            let Some(rb) = readys.get_mut(&gid) else {
                continue;
            };
            let committed = std::mem::take(&mut rb.committed_entries);
            let mut ready_reads = std::mem::take(&mut rb.ready_reads);
            let snap_targets = std::mem::take(&mut rb.need_send_snapshot_to);
            if !snap_targets.is_empty() {
                snap_jobs.push((gid, snap_targets));
            }
            if !committed.is_empty() {
                self.apply_committed_batch(gid, committed, &mut ready_reads);
            }
            if let Some(mg) = self.groups.get_mut(&gid) {
                for ctx in ready_reads {
                    if let Some(tx) = mg.pending_reads.remove(&ctx) {
                        let _ = tx.send(Ok(()));
                    }
                }
                if !rb.outbound_msgs.is_empty() {
                    follow_outbound.append(&mut rb.outbound_msgs);
                }
                // 切主/降级为 Follower 时立即退回未提交的写/读等待者, 严禁客户端请求挂死等待下一次当选.
                if mg.core.role() != crate::cluster::raft_core::CoreRole::Leader {
                    let lid = mg.core.current_leader();
                    for (_, tx) in mg.pending_writes.drain(..) {
                        let _ = tx.send(Err(ProposeError::Forward(ForwardInfo {
                            leader_id: lid,
                            is_transfer: true,
                        })));
                    }
                    for (_, tx) in mg.pending_conf.drain(..) {
                        let _ = tx.send(Err(Error::TryAgain("leadership changed".into())));
                    }
                    for (_, tx) in mg.pending_reads.drain() {
                        let _ = tx.send(Err(ReadError::Forward(ForwardInfo {
                            leader_id: lid,
                            is_transfer: true,
                        })));
                    }
                }
                mg.refresh_metrics(self.node_id);
            }
        }
        if !follow_outbound.is_empty() {
            self.net.send_grouped(follow_outbound);
        }
        for (gid, targets) in snap_jobs {
            self.spawn_send_snapshots(gid, targets);
        }
    }

    fn apply_committed_batch(
        &mut self,
        gid: GroupId,
        entries: Vec<WalEntry>,
        ready_reads: &mut Vec<u64>,
    ) {
        let mut heavy_to_spawn: Option<(WalEntry, bool)> = None;
        let mut should_auto_snap = false;
        {
            let Some(mg) = self.groups.get_mut(&gid) else {
                return;
            };
            if mg.heavy_op_inflight {
                mg.pending_apply_queue.extend(entries);
                return;
            }
            let mut last_idx = mg.core.applied_index();
            let mut last_term = mg.core.applied_term();
            let mut meta_ver = 0u64;
            let mut wb = aidb::WriteBatch::with_capacity(256);
            let mut cache_inv = Vec::new();
            let cache_enabled = self.data_db.hot_cache_enabled();
            let mut wrote_data = false;
            let mut conf_changed = false;
            let route_snap = self.route_store.load();
            let is_witness = gid != META_GROUP_ID
                && route_snap
                    .groups
                    .get(&gid)
                    .is_some_and(|g| g.is_witness(self.node_id));

            let mut iter = entries.into_iter();
            while let Some(e) = iter.next() {
                if e.kind == WalRecordKind::EntrySlotControl && gid != META_GROUP_ID {
                    mg.heavy_op_inflight = true;
                    mg.lease_until_ns
                        .store(0, std::sync::atomic::Ordering::Release);
                    mg.pending_apply_queue.extend(iter);
                    heavy_to_spawn = Some((e, is_witness));
                    break;
                }
                last_idx = e.index;
                last_term = e.term;
                match e.kind {
                    WalRecordKind::EntryBlank => {}
                    WalRecordKind::EntryConfChange => {
                        if let Ok(cc) = postcard::from_bytes::<ConfChangeCmd>(&e.payload) {
                            let mut voters = mg.core.voters().clone();
                            let mut learners = mg.core.learners().clone();
                            match cc {
                                ConfChangeCmd::SetMembership {
                                    voters: v,
                                    learners: l,
                                } => {
                                    voters = v;
                                    learners = l;
                                }
                                ConfChangeCmd::AddLearner { node_id } => {
                                    if !voters.contains(&node_id) {
                                        learners.insert(node_id);
                                    }
                                }
                                ConfChangeCmd::AddVoter { node_id } => {
                                    learners.remove(&node_id);
                                    voters.insert(node_id);
                                }
                                ConfChangeCmd::RemoveVoter { node_id } => {
                                    voters.remove(&node_id);
                                }
                                ConfChangeCmd::RemoveNode { node_id } => {
                                    voters.remove(&node_id);
                                    learners.remove(&node_id);
                                }
                            }
                            mg.core.set_membership(voters, learners);
                            conf_changed = true;
                        }
                    }
                    WalRecordKind::EntryNormal => {
                        if gid == META_GROUP_ID {
                            if let Ok(RaftPayload::Meta(cmd)) =
                                decode_bin::<RaftPayload>(&e.payload)
                                && let Some(ms) = mg.meta_snapshot.as_mut()
                            {
                                apply_meta_command(ms, &cmd);
                                meta_ver = ms.version;
                            }
                        } else if !is_witness {
                            let _ = StorageBatch::visit_encoded_bytes(&e.payload, |op| {
                                if !self.slot_fence.should_apply_slot(gid, op.single_slot()) {
                                    return;
                                }
                                if cache_enabled {
                                    match &op {
                                        crate::storage::EncodedStorageOp::Put {
                                            cf, key, ..
                                        }
                                        | crate::storage::EncodedStorageOp::Delete { cf, key } => {
                                            cache_inv.push(crate::storage::CacheInvalidation::Key(
                                                *cf,
                                                key.clone(),
                                            ));
                                        }
                                        crate::storage::EncodedStorageOp::DeleteRange {
                                            cf,
                                            ..
                                        } => {
                                            cache_inv.push(
                                                crate::storage::CacheInvalidation::ClearCf(*cf),
                                            );
                                        }
                                    }
                                }
                                self.data_db.push_encoded_op(&mut wb, op);
                                wrote_data = true;
                            });
                        }
                    }
                    _ => {}
                }
            }

            if gid == META_GROUP_ID {
                if let Some(ms) = mg.meta_snapshot.as_ref() {
                    let st = ReadyMetaState {
                        last_applied_index: last_idx,
                        last_applied_term: last_term,
                        voters: mg.core.voters().clone(),
                        learners: mg.core.learners().clone(),
                        snapshot: ms.clone(),
                    };
                    if let Ok(raw) = encode_bin(&st) {
                        let mut mb = StorageBatch::new();
                        mb.push(StorageOp::Put {
                            cf: CfKind::RaftMeta,
                            key: META_SM_KEY.to_vec(),
                            value: raw,
                        });
                        let _ = self.data_db.apply_batch(&mb, true);
                        if self.data_db.wal_disabled() {
                            let _ = self.data_db.flush_raft_meta_cf();
                        }
                    }
                    meta_ver = ms.version;
                    self.slot_fence.sync_from_route(ms);
                    self.route_store.publish(ms.clone());
                }
            } else {
                let barrier_enabled = self.barrier.as_ref().is_some_and(|b| b.is_enabled());
                // T33: 无 WAL 模式下仅在 ConfChange 时落 ReadyDataMeta, 消除每笔 SET 的 BTreeSet clone 与 RaftMetaCF 写.
                if (!barrier_enabled || conf_changed)
                    && (wrote_data || last_idx > mg.core.applied_index() || conf_changed)
                {
                    let st = ReadyDataMeta {
                        last_applied_index: last_idx,
                        last_applied_term: last_term,
                        voters: mg.core.voters().clone(),
                        learners: mg.core.learners().clone(),
                    };
                    if let Ok(raw) = encode_bin(&st) {
                        wb.put_cf(
                            self.data_db.cf_handle(CfKind::RaftMeta),
                            &ready_data_meta_key(gid),
                            &raw,
                        );
                        wrote_data = true;
                    }
                }
                if wrote_data {
                    let _ = self
                        .data_db
                        .write_raw_batch_with_invalidation(wb, false, &cache_inv);
                }
                if let Some(barrier) = &self.barrier
                    && barrier.is_enabled()
                {
                    let applied_id = crate::cluster::types::BarrierLogId::new(
                        last_term,
                        mg.core.current_leader().unwrap_or(self.node_id),
                        last_idx,
                    );
                    barrier.note_group_applied(gid, Some(applied_id));
                }
            }

            let mut post_rb = ReadyBatch::default();
            mg.core.on_applied(last_idx, last_term, &mut post_rb);
            ready_reads.extend(post_rb.ready_reads);

            // 定期裁剪已应用旧日志 (绝不越过活跃从节点复制水位), 超出 snapshot_logs_threshold 时触发快照.
            if gid != META_GROUP_ID {
                let min_peer = mg.core.min_peer_match_index();
                let gap = last_idx.saturating_sub(mg.core.purged_index());
                if gap >= self.snapshot_logs_threshold && !mg.snapshot_build_inflight {
                    should_auto_snap = true;
                } else if let Some(m) = min_peer {
                    if gap >= 4096 {
                        let new_purge = last_idx.saturating_sub(512).min(m);
                        if new_purge > mg.core.purged_index() {
                            let purge_term = mg.core.term_of_mem(new_purge).unwrap_or(last_term);
                            mg.core.on_purged(new_purge, purge_term);
                            let _ = self.wal.purge_group_with_barrier(
                                gid,
                                new_purge,
                                purge_term,
                                self.node_id,
                            );
                        }
                    }
                } else if gap >= 16_384 {
                    let new_purge = last_idx.saturating_sub(4096);
                    if new_purge > mg.core.purged_index() {
                        let purge_term = mg.core.term_of_mem(new_purge).unwrap_or(last_term);
                        mg.core.on_purged(new_purge, purge_term);
                        let _ = self.wal.purge_group_with_barrier(
                            gid,
                            new_purge,
                            purge_term,
                            self.node_id,
                        );
                    }
                }
            }

            // 唤醒所有 <= last_idx 的写入与成员变更等待者.
            let mut rem_writes = Vec::new();
            for (idx, tx) in mg.pending_writes.drain(..) {
                if idx <= last_idx {
                    let resp = if gid == META_GROUP_ID {
                        RaftResponse::TopologyVersion(meta_ver)
                    } else {
                        RaftResponse::Ok
                    };
                    let _ = tx.send(Ok(resp));
                } else {
                    rem_writes.push((idx, tx));
                }
            }
            mg.pending_writes = rem_writes;

            let mut rem_conf = Vec::new();
            for (idx, tx) in mg.pending_conf.drain(..) {
                if idx <= last_idx {
                    let _ = tx.send(Ok(()));
                } else {
                    rem_conf.push((idx, tx));
                }
            }
            mg.pending_conf = rem_conf;
        }
        if let Some((heavy_entry, is_wit)) = heavy_to_spawn {
            self.spawn_heavy_slot_op(gid, heavy_entry, is_wit);
        }
        if should_auto_snap {
            self.handle_trigger_snapshot(gid, None);
        }
    }
}
