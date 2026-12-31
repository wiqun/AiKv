//! 集群条带级并发写合批深模块 (`ClusterWriteCoalescer`): 异键直通 `OpenRaft`, 撞键合批为单条 Raft 日志.

use std::collections::VecDeque;
use std::sync::Arc;

use bytes::Bytes;
use parking_lot::Mutex;
use tokio::sync::oneshot;

use crate::cluster::{ClusterNode, GroupId, SlotState};
use crate::common::{CommandMeta, Error, Result};
use crate::engine::CommandEngine;
use crate::protocol::RespValue;
use crate::server::backend::BatchItem;
use crate::server::locks::LockManager;
use crate::storage::{StorageBatch, TxOverlay};

const MAX_DIRECT_GROUPS: usize = 64;
const GROUP_LANES: usize = 512;
const TOTAL_LANES: usize = MAX_DIRECT_GROUPS * GROUP_LANES;
const MAX_COALESCE_OPS: usize = 128;
const MAX_COALESCE_BYTES: usize = 512 * 1024;

#[inline]
fn select_lane(group_id: GroupId, lock_stripes: &[usize]) -> usize {
    let group_bucket = (group_id as usize) % MAX_DIRECT_GROUPS;
    let sub_lane = lock_stripes.first().copied().unwrap_or(0) & (GROUP_LANES - 1);
    group_bucket * GROUP_LANES + sub_lane
}

struct PendingGroupWrite {
    group_id: GroupId,
    slots: Vec<u16>,
    lock_stripes: Vec<usize>,
    ops: Vec<BatchItem>,
    approx_bytes: usize,
    tx: oneshot::Sender<Result<Vec<Result<RespValue>>>>,
}

struct GroupQueue {
    in_flight: bool,
    queue: VecDeque<PendingGroupWrite>,
}

/// 集群写合批队列实时快照, 用于定位排队延迟与内存占用.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct ClusterWriteQueueStats {
    pub depth: usize,
    pub bytes: usize,
    pub in_flight: usize,
}

/// 集群组级并发写合批器 (`ClusterWriteCoalescer`).
#[derive(Clone)]
pub(crate) struct ClusterWriteCoalescer {
    queues: Arc<Vec<Mutex<GroupQueue>>>,
    cluster: Arc<ClusterNode>,
    locks: Arc<LockManager>,
    engine: Arc<CommandEngine>,
}

struct GroupLeaderGuard {
    coalescer: ClusterWriteCoalescer,
    q_idx: usize,
    armed: bool,
}

impl GroupLeaderGuard {
    fn new(coalescer: ClusterWriteCoalescer, q_idx: usize) -> Self {
        Self {
            coalescer,
            q_idx,
            armed: true,
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for GroupLeaderGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let need_spawn = {
            let mut q = self.coalescer.queues[self.q_idx].lock();
            if q.queue.is_empty() {
                q.in_flight = false;
                false
            } else {
                true
            }
        };
        if need_spawn {
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                let c = self.coalescer.clone();
                let idx = self.q_idx;
                handle.spawn(async move {
                    c.drain_loop(idx).await;
                });
            } else {
                self.coalescer.queues[self.q_idx].lock().in_flight = false;
            }
        }
    }
}

impl ClusterWriteCoalescer {
    pub(crate) fn new(
        cluster: Arc<ClusterNode>,
        locks: Arc<LockManager>,
        engine: Arc<CommandEngine>,
    ) -> Self {
        let queues = (0..TOTAL_LANES)
            .map(|_| {
                Mutex::new(GroupQueue {
                    in_flight: false,
                    queue: VecDeque::new(),
                })
            })
            .collect();
        Self {
            queues: Arc::new(queues),
            cluster,
            locks,
            engine,
        }
    }

    pub(crate) fn queue_stats(&self) -> ClusterWriteQueueStats {
        let mut stats = ClusterWriteQueueStats::default();
        for queue in self.queues.iter() {
            let q = queue.lock();
            stats.depth += q.queue.len();
            stats.bytes += q.queue.iter().map(|p| p.approx_bytes).sum::<usize>();
            stats.in_flight += usize::from(q.in_flight);
        }
        stats
    }

    pub(crate) async fn submit_single_one_stripe(
        &self,
        group_id: GroupId,
        slot: u16,
        stripe: usize,
        meta: &'static CommandMeta,
        args: &[Bytes],
    ) -> Result<RespValue> {
        enum SingleRole {
            Leader,
            Follower(oneshot::Receiver<Result<Vec<Result<RespValue>>>>),
        }

        let group_bucket = (group_id as usize) % MAX_DIRECT_GROUPS;
        let q_idx = group_bucket * GROUP_LANES + (stripe & (GROUP_LANES - 1));
        let role = {
            let mut q = self.queues[q_idx].lock();
            if !q.in_flight {
                q.in_flight = true;
                SingleRole::Leader
            } else {
                let (tx, rx) = oneshot::channel();
                let owned_ops = vec![(meta, args.to_vec())];
                let approx_bytes = estimate_ops_bytes(&owned_ops);
                q.queue.push_back(PendingGroupWrite {
                    group_id,
                    slots: vec![slot],
                    lock_stripes: vec![stripe],
                    ops: owned_ops,
                    approx_bytes,
                    tx,
                });
                SingleRole::Follower(rx)
            }
        };
        match role {
            SingleRole::Leader => {}
            SingleRole::Follower(rx) => {
                let mut results = rx
                    .await
                    .map_err(|_| Error::TryAgain("cluster write coalescer dropped".into()))??;
                return results
                    .pop()
                    .unwrap_or_else(|| Err(Error::Command("missing coalesced result".into())));
            }
        }
        let mut guard = GroupLeaderGuard::new(self.clone(), q_idx);
        let direct_res = self
            .execute_direct_one_stripe(group_id, slot, stripe, meta, args)
            .await;
        let need_spawn = {
            let mut q = self.queues[q_idx].lock();
            if q.queue.is_empty() {
                q.in_flight = false;
                false
            } else {
                true
            }
        };
        guard.disarm();
        if need_spawn {
            let c = self.clone();
            tokio::spawn(async move {
                c.drain_loop(q_idx).await;
            });
        }
        direct_res
    }

    pub(crate) async fn submit_single(
        &self,
        group_id: GroupId,
        slot: u16,
        mut lock_stripes: Vec<usize>,
        meta: &'static CommandMeta,
        args: &[Bytes],
    ) -> Result<RespValue> {
        enum SingleRole {
            Leader(Vec<usize>),
            Follower(oneshot::Receiver<Result<Vec<Result<RespValue>>>>),
        }

        lock_stripes.sort_unstable();
        lock_stripes.dedup();
        let q_idx = select_lane(group_id, &lock_stripes);
        let role = {
            let mut q = self.queues[q_idx].lock();
            if !q.in_flight {
                q.in_flight = true;
                SingleRole::Leader(lock_stripes)
            } else {
                let (tx, rx) = oneshot::channel();
                let owned_ops = vec![(meta, args.to_vec())];
                let approx_bytes = estimate_ops_bytes(&owned_ops);
                q.queue.push_back(PendingGroupWrite {
                    group_id,
                    slots: vec![slot],
                    lock_stripes,
                    ops: owned_ops,
                    approx_bytes,
                    tx,
                });
                SingleRole::Follower(rx)
            }
        };
        let lock_stripes = match role {
            SingleRole::Leader(st) => st,
            SingleRole::Follower(rx) => {
                let mut results = rx
                    .await
                    .map_err(|_| Error::TryAgain("cluster write coalescer dropped".into()))??;
                return results
                    .pop()
                    .unwrap_or_else(|| Err(Error::Command("missing coalesced result".into())));
            }
        };
        let mut guard = GroupLeaderGuard::new(self.clone(), q_idx);
        let direct_res = self
            .execute_direct_single(group_id, slot, lock_stripes, meta, args)
            .await;
        let need_spawn = {
            let mut q = self.queues[q_idx].lock();
            if q.queue.is_empty() {
                q.in_flight = false;
                false
            } else {
                true
            }
        };
        guard.disarm();
        if need_spawn {
            let c = self.clone();
            tokio::spawn(async move {
                c.drain_loop(q_idx).await;
            });
        }
        direct_res
    }

    pub(crate) async fn submit_run(
        &self,
        group_id: GroupId,
        slots: Vec<u16>,
        mut lock_stripes: Vec<usize>,
        ops: Vec<BatchItem>,
    ) -> Result<Vec<Result<RespValue>>> {
        enum SubmitRole {
            Leader(Vec<u16>, Vec<usize>, Vec<BatchItem>),
            Follower(oneshot::Receiver<Result<Vec<Result<RespValue>>>>),
        }

        lock_stripes.sort_unstable();
        lock_stripes.dedup();
        let q_idx = select_lane(group_id, &lock_stripes);
        let approx_bytes = estimate_ops_bytes(&ops);
        let role = {
            let mut q = self.queues[q_idx].lock();
            if !q.in_flight {
                q.in_flight = true;
                SubmitRole::Leader(slots, lock_stripes, ops)
            } else {
                let (tx, rx) = oneshot::channel();
                q.queue.push_back(PendingGroupWrite {
                    group_id,
                    slots,
                    lock_stripes,
                    ops,
                    approx_bytes,
                    tx,
                });
                SubmitRole::Follower(rx)
            }
        };
        let (slots, lock_stripes, ops) = match role {
            SubmitRole::Leader(s, st, o) => (s, st, o),
            SubmitRole::Follower(rx) => {
                return rx
                    .await
                    .map_err(|_| Error::TryAgain("cluster write coalescer dropped".into()))?;
            }
        };
        let mut guard = GroupLeaderGuard::new(self.clone(), q_idx);
        let direct_res = self
            .execute_direct(group_id, slots, lock_stripes, ops)
            .await;
        let need_spawn = {
            let mut q = self.queues[q_idx].lock();
            if q.queue.is_empty() {
                q.in_flight = false;
                false
            } else {
                true
            }
        };
        guard.disarm();
        if need_spawn {
            let c = self.clone();
            tokio::spawn(async move {
                c.drain_loop(q_idx).await;
            });
        }
        direct_res
    }

    async fn execute_direct_one_stripe(
        &self,
        group_id: GroupId,
        slot: u16,
        stripe: usize,
        meta: &'static CommandMeta,
        args: &[Bytes],
    ) -> Result<RespValue> {
        let _lock_guard = self.locks.lock_one_stripe_write(stripe).await;
        self.cluster
            .prepare_authorized_write(slot, group_id)
            .await?;
        let db = self.cluster.data_db();
        let (resp, batch) = self.engine.execute_meta(db.as_ref(), meta, args)?;
        if !batch.is_empty() {
            self.cluster
                .commit_group_batch(group_id, &[slot], batch)
                .await?;
        } else {
            self.cluster
                .ensure_linearizable_read_for_slot(slot, group_id)
                .await?;
        }
        Ok(resp)
    }

    async fn execute_direct_single(
        &self,
        group_id: GroupId,
        slot: u16,
        lock_stripes: Vec<usize>,
        meta: &'static CommandMeta,
        args: &[Bytes],
    ) -> Result<RespValue> {
        let _lock_guard = self.locks.lock_stripes_write(lock_stripes).await;
        self.cluster
            .prepare_authorized_write(slot, group_id)
            .await?;
        let db = self.cluster.data_db();
        let (resp, batch) = self.engine.execute_meta(db.as_ref(), meta, args)?;
        if !batch.is_empty() {
            self.cluster
                .commit_group_batch(group_id, &[slot], batch)
                .await?;
        } else {
            // T34: 空写提前返回 (如 HSET/ZADD/SETBIT 未变更) 时走 15ns 无锁 LeaseRead 保证线性一致.
            self.cluster
                .ensure_linearizable_read_for_slot(slot, group_id)
                .await?;
        }
        Ok(resp)
    }

    async fn execute_direct(
        &self,
        group_id: GroupId,
        slots: Vec<u16>,
        lock_stripes: Vec<usize>,
        ops: Vec<BatchItem>,
    ) -> Result<Vec<Result<RespValue>>> {
        let Some(&first_slot) = slots.first() else {
            return Err(Error::Cluster("missing slot in write batch".into()));
        };
        let _lock_guard = self.locks.lock_stripes_write(lock_stripes).await;
        self.cluster
            .prepare_authorized_write(first_slot, group_id)
            .await?;
        let db = self.cluster.data_db();
        if ops.len() == 1 {
            let (meta, args) = &ops[0];
            let (resp, batch) = match self.engine.execute_meta(db.as_ref(), meta, args) {
                Ok(out) => out,
                Err(err) => return Ok(vec![Err(err)]),
            };
            if !batch.is_empty() {
                self.cluster
                    .commit_group_batch(group_id, &slots, batch)
                    .await?;
            } else {
                self.cluster
                    .ensure_linearizable_read_for_slot(first_slot, group_id)
                    .await?;
            }
            return Ok(vec![Ok(resp)]);
        }
        let mut batch_ov = TxOverlay::new_direct_indexed(db.as_ref());
        let mut replies = Vec::with_capacity(ops.len());
        let now_ms = self.engine.now_ms();
        for (meta, args) in &ops {
            let len_before = batch_ov.op_len();
            let res = self
                .engine
                .execute_meta_in_overlay_at(&mut batch_ov, meta, args, now_ms);
            if res.is_err() {
                batch_ov.truncate_to(len_before);
            }
            replies.push(res);
        }
        let storage_batch = batch_ov.into_batch();
        if !storage_batch.is_empty() {
            self.cluster
                .commit_group_batch(group_id, &slots, storage_batch)
                .await?;
        } else {
            self.cluster
                .ensure_linearizable_read_for_slot(first_slot, group_id)
                .await?;
        }
        Ok(replies)
    }

    async fn drain_loop(&self, q_idx: usize) {
        let mut guard = GroupLeaderGuard::new(self.clone(), q_idx);
        loop {
            let batch = self.pop_group_batch(q_idx);
            if batch.is_empty() {
                guard.disarm();
                return;
            }
            self.execute_group_batch(batch).await;
        }
    }

    fn pop_group_batch(&self, q_idx: usize) -> Vec<PendingGroupWrite> {
        let mut q = self.queues[q_idx].lock();
        let Some(first) = q.queue.pop_front() else {
            q.in_flight = false;
            return Vec::new();
        };
        let target_gid = first.group_id;
        let mut op_count = first.ops.len();
        let mut byte_count = first.approx_bytes;
        let mut batch = vec![first];
        while let Some(front) = q.queue.front() {
            if front.group_id != target_gid {
                break;
            }
            if op_count + front.ops.len() > MAX_COALESCE_OPS
                || byte_count + front.approx_bytes > MAX_COALESCE_BYTES
            {
                break;
            }
            if let Some(item) = q.queue.pop_front() {
                op_count += item.ops.len();
                byte_count += item.approx_bytes;
                batch.push(item);
            }
        }
        batch
    }

    async fn execute_group_batch(&self, batch: Vec<PendingGroupWrite>) {
        let valid = self.filter_routable_requests(batch);
        if valid.is_empty() {
            return;
        }
        let group_id = valid[0].group_id;
        let Some(first_slot) = valid.iter().find_map(|r| r.slots.first().copied()) else {
            reply_all_err(valid, || {
                Error::Cluster("missing slot in write batch".into())
            });
            return;
        };
        let (all_stripes, all_slots) = collect_stripes_and_slots(&valid);
        let _lock_guard = self.locks.lock_stripes_write(all_stripes).await;
        if let Err(err) = self
            .cluster
            .prepare_authorized_write(first_slot, group_id)
            .await
        {
            reply_all_err(valid, || clone_route_err(&err));
            return;
        }

        let (replies, storage_batch) = self.eval_isolated_batch(&valid);
        let linear_res = if !storage_batch.is_empty() {
            self.cluster
                .commit_group_batch(group_id, &all_slots, storage_batch)
                .await
        } else {
            self.cluster
                .ensure_linearizable_read_for_slot(first_slot, group_id)
                .await
        };
        if let Err(err) = linear_res {
            reply_all_err(valid, || clone_route_err(&err));
            return;
        }
        for (req, res) in valid.into_iter().zip(replies) {
            let _ = req.tx.send(Ok(res));
        }
    }

    fn filter_routable_requests(&self, batch: Vec<PendingGroupWrite>) -> Vec<PendingGroupWrite> {
        let snap = self.cluster.route_snapshot();
        let local_node = self.cluster.node_id();
        let mut valid = Vec::with_capacity(batch.len());
        for req in batch {
            let mut slot_err = None;
            for &slot in &req.slots {
                if let Some(entry) = snap.slot_entry(slot) {
                    if let SlotState::CuttingOver { target_group } = entry.state {
                        let lid = self.cluster.resolved_group_leader(&snap, target_group);
                        slot_err = Some(snap.ask_or_tryagain(
                            local_node,
                            slot,
                            lid,
                            &format!("slot {slot} cutting over"),
                        ));
                        break;
                    }
                    if entry.group_id != req.group_id {
                        let lid = self.cluster.resolved_group_leader(&snap, entry.group_id);
                        slot_err = Some(snap.moved_or_tryagain(
                            local_node,
                            slot,
                            lid,
                            "group leader election in progress",
                        ));
                        break;
                    }
                }
            }
            match slot_err {
                Some(err) => {
                    let _ = req.tx.send(Err(err));
                }
                None => valid.push(req),
            }
        }
        valid
    }

    fn eval_isolated_batch(
        &self,
        valid: &[PendingGroupWrite],
    ) -> (Vec<Vec<Result<RespValue>>>, StorageBatch) {
        let db = self.cluster.data_db();
        let mut batch_ov = TxOverlay::new_direct_indexed(db.as_ref());
        let mut all_replies = Vec::with_capacity(valid.len());
        let now_ms = self.engine.now_ms();
        for req in valid {
            let mut req_replies = Vec::with_capacity(req.ops.len());
            for (meta, args) in &req.ops {
                let len_before = batch_ov.op_len();
                let res = self
                    .engine
                    .execute_meta_in_overlay_at(&mut batch_ov, meta, args, now_ms);
                if res.is_err() {
                    batch_ov.truncate_to(len_before);
                }
                req_replies.push(res);
            }
            all_replies.push(req_replies);
        }
        (all_replies, batch_ov.into_batch())
    }
}

fn estimate_ops_bytes(ops: &[BatchItem]) -> usize {
    ops.iter()
        .map(|(_, args)| 32 + args.iter().map(Bytes::len).sum::<usize>())
        .sum()
}

fn collect_stripes_and_slots(valid: &[PendingGroupWrite]) -> (Vec<usize>, Vec<u16>) {
    let mut stripes = Vec::with_capacity(valid.len() * 2);
    let mut slots = Vec::with_capacity(valid.len());
    for req in valid {
        stripes.extend_from_slice(&req.lock_stripes);
        slots.extend_from_slice(&req.slots);
    }
    slots.sort_unstable();
    slots.dedup();
    (stripes, slots)
}

fn reply_all_err<F>(batch: Vec<PendingGroupWrite>, mut make_err: F)
where
    F: FnMut() -> Error,
{
    for req in batch {
        let _ = req.tx.send(Err(make_err()));
    }
}

fn clone_route_err(err: &Error) -> Error {
    match err {
        Error::Moved { slot, addr } => Error::Moved {
            slot: *slot,
            addr: addr.clone(),
        },
        Error::Ask { slot, addr } => Error::Ask {
            slot: *slot,
            addr: addr.clone(),
        },
        Error::TryAgain(msg) => Error::TryAgain(msg.clone()),
        Error::ClusterDown(msg) => Error::ClusterDown(msg.clone()),
        other => Error::Cluster(other.to_string()),
    }
}
