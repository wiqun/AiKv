//! 单机同键并发写合批器 (`StandaloneCoalescer`): 将同槽同锁桶的并发单键写合并为单次 `io_pool` + `WriteBatch` 提交.

use std::collections::VecDeque;
use std::sync::Arc;

use bytes::Bytes;
use parking_lot::Mutex;
use tokio::sync::oneshot;

use crate::common::{CommandMeta, Error, Result};
use crate::engine::CommandEngine;
use crate::protocol::RespValue;
use crate::server::backend::{BatchItem, ExecutionBackend};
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

    pub(crate) async fn submit(
        &self,
        key: Bytes,
        slot: u16,
        meta: &'static CommandMeta,
        args: Vec<Bytes>,
    ) -> Result<RespValue> {
        let lock_stripe = self.locks.stripe_index(&key);
        let q_idx = lock_stripe & (STRIPE_COUNT - 1);
        let (tx, rx) = oneshot::channel();
        let become_leader = {
            let mut q = self.stripes[q_idx].lock();
            q.queue.push_back(PendingWrite {
                slot,
                lock_stripe,
                key,
                meta,
                args,
                tx,
            });
            if q.in_flight {
                false
            } else {
                q.in_flight = true;
                true
            }
        };
        if become_leader {
            self.drain_queue(q_idx).await;
        }
        rx.await
            .map_err(|_| Error::Command("write coalescer dropped before completion".into()))?
    }

    async fn drain_queue(&self, q_idx: usize) {
        let mut guard = LeaderGuard::new(self.clone(), q_idx);
        loop {
            let Some((slot, lock_stripe, first_key)) = self.peek_front(q_idx) else {
                self.finish_queue(q_idx, &mut guard);
                return;
            };
            let lock_guard = self.locks.lock_keys_write(&[first_key.as_ref()]).await;
            let batch = self.pop_matching_batch(q_idx, slot, lock_stripe);
            if batch.is_empty() {
                drop(lock_guard);
                continue;
            }
            let (items, txs): (Vec<BatchItem>, Vec<oneshot::Sender<Result<RespValue>>>) =
                batch.into_iter().map(|p| ((p.meta, p.args), p.tx)).unzip();
            let exec_res = self
                .backend
                .execute_write_batch(Arc::clone(&self.engine), items)
                .await;
            drop(lock_guard);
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

    fn pop_matching_batch(&self, q_idx: usize, slot: u16, lock_stripe: usize) -> Vec<PendingWrite> {
        let mut q = self.stripes[q_idx].lock();
        let mut batch = Vec::with_capacity(q.queue.len().min(MAX_COALESCE_BATCH));
        while batch.len() < MAX_COALESCE_BATCH {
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
