//! 单机同键并发写合批器 (`StandaloneCoalescer`): 将同槽同锁桶的并发单键写合并为单次 `io_pool` + `WriteBatch` 提交.

use std::collections::VecDeque;
use std::sync::Arc;

use bytes::Bytes;
use parking_lot::Mutex;
use tokio::sync::oneshot;

use crate::common::{CommandMeta, Error, Result};
use crate::engine::CommandEngine;
use crate::protocol::RespValue;
use crate::server::backend::{BatchItem, ExecRoute, ExecutionBackend};
use crate::server::locks::LockManager;

const STRIPE_COUNT: usize = 1024;
const MAX_COALESCE_BATCH: usize = 64;

struct PendingWrite {
    slot: u16,
    lock_stripe: usize,
    key: Bytes,
    meta: &'static CommandMeta,
    args: Vec<Bytes>,
    tx: oneshot::Sender<Result<RespValue>>,
}

struct StripeQueue {
    in_flight: bool,
    queue: VecDeque<PendingWrite>,
}

/// 单机同键并发写合批器.
#[derive(Clone)]
pub(crate) struct StandaloneCoalescer {
    stripes: Arc<Vec<Mutex<StripeQueue>>>,
    locks: Arc<LockManager>,
    engine: Arc<CommandEngine>,
    backend: Arc<dyn ExecutionBackend>,
}

struct LeaderGuard {
    coalescer: StandaloneCoalescer,
    q_idx: usize,
    armed: bool,
}

impl LeaderGuard {
    fn new(coalescer: StandaloneCoalescer, q_idx: usize) -> Self {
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

impl Drop for LeaderGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let need_spawn = {
            let mut q = self.coalescer.stripes[self.q_idx].lock();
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
                    c.drain_queue(idx).await;
                });
            } else {
                self.coalescer.stripes[self.q_idx].lock().in_flight = false;
            }
        }
    }
}

impl StandaloneCoalescer {
    pub(crate) fn new(
        locks: Arc<LockManager>,
        engine: Arc<CommandEngine>,
        backend: Arc<dyn ExecutionBackend>,
    ) -> Self {
        let stripes = (0..STRIPE_COUNT)
            .map(|_| {
                Mutex::new(StripeQueue {
                    in_flight: false,
                    queue: VecDeque::new(),
                })
            })
            .collect();
        Self {
            stripes: Arc::new(stripes),
            locks,
            engine,
            backend,
        }
    }

    /// 无竞争快速直通: 尝试零 `.await` 同步锁且分片空闲时直接原地执行, 跳过合批队列.
    pub(crate) fn try_fast_direct(
        &self,
        key: &[u8],
        slot: u16,
        meta: &'static CommandMeta,
        args: &[Bytes],
    ) -> Option<Result<RespValue>> {
        let lock_guard = self.locks.try_lock_single_sync(key)?;
        let q_idx = self.locks.stripe_index(key) & (STRIPE_COUNT - 1);
        if self.stripes[q_idx].lock().in_flight {
            return None;
        }
        let route = ExecRoute {
            slot: Some(slot),
            is_write: true,
            asking: false,
            readonly_conn: false,
        };
        let res = self
            .backend
            .execute_standalone_direct(&self.engine, route, meta, args);
        drop(lock_guard);
        res
    }

    pub(crate) async fn submit(
        &self,
        key: Bytes,
        slot: u16,
        meta: &'static CommandMeta,
        args: Vec<Bytes>,
    ) -> Result<RespValue> {
        enum SubmitRole {
            Leader(Bytes, &'static CommandMeta, Vec<Bytes>),
            Follower(oneshot::Receiver<Result<RespValue>>),
        }

        let lock_stripe = self.locks.stripe_index(&key);
        let q_idx = lock_stripe & (STRIPE_COUNT - 1);
        let role = {
            let mut q = self.stripes[q_idx].lock();
            if !q.in_flight {
                q.in_flight = true;
                SubmitRole::Leader(key, meta, args)
            } else {
                let (tx, rx) = oneshot::channel();
                q.queue.push_back(PendingWrite {
                    slot,
                    lock_stripe,
                    key,
                    meta,
                    args,
                    tx,
                });
                SubmitRole::Follower(rx)
            }
        };
        match role {
            SubmitRole::Leader(k, m, a) => {
                self.run_leader_fast_path(k, slot, lock_stripe, q_idx, m, a)
                    .await
            }
            SubmitRole::Follower(rx) => rx
                .await
                .map_err(|_| Error::Command("write coalescer dropped before completion".into()))?,
        }
    }

    async fn run_leader_fast_path(
        &self,
        key: Bytes,
        slot: u16,
        lock_stripe: usize,
        q_idx: usize,
        meta: &'static CommandMeta,
        args: Vec<Bytes>,
    ) -> Result<RespValue> {
        let mut guard = LeaderGuard::new(self.clone(), q_idx);
        let slot_guard = self.locks.lock_slot_reads_async(&[key.as_ref()]).await;
        let followers = self.pop_matching_batch(q_idx, slot, lock_stripe, MAX_COALESCE_BATCH - 1);
        if followers.is_empty() {
            let route = ExecRoute {
                slot: Some(slot),
                is_write: true,
                asking: false,
                readonly_conn: false,
            };
            let res = {
                let _key_guard = self.locks.lock_sync_keys_only(&[key.as_ref()]);
                match self
                    .backend
                    .execute_standalone_direct(&self.engine, route, meta, &args)
                {
                    Some(r) => r,
                    None => unreachable!("StandaloneCoalescer requires StandaloneBackend"),
                }
            };
            drop(slot_guard);
            self.try_complete_if_empty(q_idx, &mut guard);
            return res;
        }
        let mut items = Vec::with_capacity(1 + followers.len());
        let mut txs = Vec::with_capacity(followers.len());
        items.push((meta, args));
        for p in followers {
            items.push((p.meta, p.args));
            txs.push(p.tx);
        }
        let exec_res = {
            let _key_guard = self.locks.lock_sync_keys_only(&[key.as_ref()]);
            match self
                .backend
                .execute_write_batch_direct(&self.engine, &items)
            {
                Some(r) => Ok(r),
                None => unreachable!("StandaloneCoalescer requires StandaloneBackend"),
            }
        };
        drop(slot_guard);
        self.try_complete_if_empty(q_idx, &mut guard);
        deliver_leader_batch(exec_res, txs)
    }

    async fn drain_queue(&self, q_idx: usize) {
        let mut guard = LeaderGuard::new(self.clone(), q_idx);
        loop {
            let Some((slot, lock_stripe, first_key)) = self.peek_front(q_idx) else {
                self.finish_queue(q_idx, &mut guard);
                return;
            };
            let slot_guard = self
                .locks
                .lock_slot_reads_async(&[first_key.as_ref()])
                .await;
            let batch = self.pop_matching_batch(q_idx, slot, lock_stripe, MAX_COALESCE_BATCH);
            if batch.is_empty() {
                drop(slot_guard);
                continue;
            }
            let (items, txs): (Vec<BatchItem>, Vec<oneshot::Sender<Result<RespValue>>>) =
                batch.into_iter().map(|p| ((p.meta, p.args), p.tx)).unzip();
            let exec_res = {
                let _key_guard = self.locks.lock_sync_keys_only(&[first_key.as_ref()]);
                match self
                    .backend
                    .execute_write_batch_direct(&self.engine, &items)
                {
                    Some(r) => Ok(r),
                    None => unreachable!("StandaloneCoalescer requires StandaloneBackend"),
                }
            };
            drop(slot_guard);
            deliver_batch_results(exec_res, txs);
            if self.try_complete_if_empty(q_idx, &mut guard) {
                return;
            }
        }
    }

    fn peek_front(&self, q_idx: usize) -> Option<(u16, usize, Bytes)> {
        let q = self.stripes[q_idx].lock();
        q.queue
            .front()
            .map(|front| (front.slot, front.lock_stripe, front.key.clone()))
    }

    fn pop_matching_batch(
        &self,
        q_idx: usize,
        slot: u16,
        lock_stripe: usize,
        limit: usize,
    ) -> Vec<PendingWrite> {
        let mut q = self.stripes[q_idx].lock();
        let mut batch = Vec::with_capacity(q.queue.len().min(limit));
        while batch.len() < limit {
            let matches = q
                .queue
                .front()
                .is_some_and(|p| p.slot == slot && p.lock_stripe == lock_stripe);
            if !matches {
                break;
            }
            if let Some(item) = q.queue.pop_front() {
                batch.push(item);
            }
        }
        batch
    }

    fn finish_queue(&self, q_idx: usize, guard: &mut LeaderGuard) {
        self.stripes[q_idx].lock().in_flight = false;
        guard.disarm();
    }

    fn try_complete_if_empty(&self, q_idx: usize, guard: &mut LeaderGuard) -> bool {
        let mut q = self.stripes[q_idx].lock();
        if q.queue.is_empty() {
            q.in_flight = false;
            guard.disarm();
            true
        } else {
            false
        }
    }
}

fn deliver_leader_batch(
    exec_res: Result<Vec<Result<RespValue>>>,
    txs: Vec<oneshot::Sender<Result<RespValue>>>,
) -> Result<RespValue> {
    match exec_res {
        Ok(results) => {
            let mut it = results.into_iter();
            let first = it
                .next()
                .unwrap_or_else(|| Err(Error::Command("missing coalesced batch result".into())));
            for (tx, res) in txs.into_iter().zip(it) {
                let _ = tx.send(res);
            }
            first
        }
        Err(err) => {
            let msg = err.to_string();
            for tx in txs {
                let _ = tx.send(Err(Error::Command(msg.clone())));
            }
            Err(err)
        }
    }
}

fn deliver_batch_results(
    exec_res: Result<Vec<Result<RespValue>>>,
    txs: Vec<oneshot::Sender<Result<RespValue>>>,
) {
    match exec_res {
        Ok(results) => {
            for (tx, res) in txs.into_iter().zip(results) {
                let _ = tx.send(res);
            }
        }
        Err(err) => {
            let msg = err.to_string();
            for tx in txs {
                let _ = tx.send(Err(Error::Command(msg.clone())));
            }
        }
    }
}
