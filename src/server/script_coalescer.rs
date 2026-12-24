//! 集群写型 Lua 跨连接合批 (`ClusterScriptCoalescer`): 同 DataGroup 的并发脚本合并为单条 Raft 提案.

use std::collections::VecDeque;
use std::sync::Arc;

use bytes::Bytes;
use parking_lot::Mutex;
use rustc_hash::FxHashMap;
use tokio::sync::oneshot;

use crate::cluster::{ClusterNode, GroupId};
use crate::common::{Error, Result};
use crate::protocol::RespValue;
use crate::script::{BatchEvalItem, CachedScript, ScriptRuntime};
use crate::server::locks::LockManager;
use crate::storage::StoreView;

const MAX_SCRIPT_BATCH: usize = 64;
const MAX_SCRIPT_BATCH_BYTES: usize = 512 * 1024;

struct ScriptRequest {
    group_id: GroupId,
    slot: u16,
    keys: Vec<Bytes>,
    argv: Vec<Bytes>,
    entry: Arc<CachedScript>,
}

struct PendingScript {
    req: ScriptRequest,
    tx: oneshot::Sender<Result<RespValue>>,
    approx_bytes: usize,
}

struct GroupScriptQueue {
    in_flight: bool,
    pending: VecDeque<PendingScript>,
}

/// 每节点按 `DataGroup` 队列聚合写型 Lua, 空闲首个请求零等待执行, 在途期间聚下一批.
pub(crate) struct ClusterScriptCoalescer {
    queues: Arc<Mutex<FxHashMap<GroupId, Arc<Mutex<GroupScriptQueue>>>>>,
    cluster: Arc<ClusterNode>,
    locks: Arc<LockManager>,
    scripts: Arc<ScriptRuntime>,
}

struct LeaderGuard {
    coalescer: ClusterScriptCoalescer,
    queue: Arc<Mutex<GroupScriptQueue>>,
    group_id: GroupId,
}

impl Drop for LeaderGuard {
    fn drop(&mut self) {
        let need_spawn = {
            let mut q = self.queue.lock();
            if q.pending.is_empty() {
                q.in_flight = false;
                false
            } else {
                true
            }
        };
        if !need_spawn {
            return;
        }
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let coalescer = self.coalescer.clone();
            let queue = Arc::clone(&self.queue);
            let group_id = self.group_id;
            handle.spawn(async move {
                coalescer.drain_loop(queue, group_id).await;
            });
        } else {
            self.queue.lock().in_flight = false;
        }
    }
}

impl ClusterScriptCoalescer {
    pub(crate) fn new(
        cluster: Arc<ClusterNode>,
        locks: Arc<LockManager>,
        scripts: Arc<ScriptRuntime>,
    ) -> Self {
        Self {
            queues: Arc::new(Mutex::new(FxHashMap::default())),
            cluster,
            locks,
            scripts,
        }
    }

    fn queue_for(&self, group_id: GroupId) -> Arc<Mutex<GroupScriptQueue>> {
        if let Some(q) = self.queues.lock().get(&group_id) {
            return Arc::clone(q);
        }
        let mut map = self.queues.lock();
        Arc::clone(map.entry(group_id).or_insert_with(|| {
            Arc::new(Mutex::new(GroupScriptQueue {
                in_flight: false,
                pending: VecDeque::new(),
            }))
        }))
    }

    pub(crate) async fn submit(
        &self,
        group_id: GroupId,
        slot: u16,
        keys: Vec<Bytes>,
        argv: Vec<Bytes>,
        entry: Arc<CachedScript>,
    ) -> Result<RespValue> {
        let mut req = Some(ScriptRequest {
            group_id,
            slot,
            keys,
            argv,
            entry,
        });
        let queue = self.queue_for(group_id);
        let follower = {
            let mut q = queue.lock();
            if !q.in_flight {
                q.in_flight = true;
                None
            } else {
                let (tx, rx) = oneshot::channel();
                let Some(pending_req) = req.take() else {
                    return Err(Error::Script("missing script request".into()));
                };
                let approx_bytes = request_bytes(&pending_req);
                q.pending.push_back(PendingScript {
                    req: pending_req,
                    tx,
                    approx_bytes,
                });
                Some(rx)
            }
        };
        if let Some(rx) = follower {
            let res = rx
                .await
                .map_err(|_| Error::TryAgain("cluster script coalescer dropped".into()))?;
            return res;
        }
        let Some(req) = req.take() else {
            return Err(Error::Script("missing script request".into()));
        };
        let _guard = LeaderGuard {
            coalescer: self.clone(),
            queue: Arc::clone(&queue),
            group_id,
        };
        let mut results = self.execute_batch_requests(vec![req]).await;
        results
            .pop()
            .unwrap_or_else(|| Err(Error::Script("missing script coalescer result".into())))
    }

    async fn drain_loop(&self, queue: Arc<Mutex<GroupScriptQueue>>, _group_id: GroupId) {
        loop {
            let batch = {
                let mut q = queue.lock();
                if q.pending.is_empty() {
                    q.in_flight = false;
                    return;
                }
                let mut batch = Vec::new();
                let mut bytes = 0usize;
                while let Some(front) = q.pending.front() {
                    if batch.len() >= MAX_SCRIPT_BATCH {
                        break;
                    }
                    if !batch.is_empty() && bytes + front.approx_bytes > MAX_SCRIPT_BATCH_BYTES {
                        break;
                    }
                    let Some(item) = q.pending.pop_front() else {
                        break;
                    };
                    bytes = bytes.saturating_add(item.approx_bytes);
                    batch.push(item);
                }
                batch
            };
            let mut reqs = Vec::with_capacity(batch.len());
            let mut txs = Vec::with_capacity(batch.len());
            for item in batch {
                reqs.push(item.req);
                txs.push(item.tx);
            }
            let results = self.execute_batch_requests(reqs).await;
            for (tx, res) in txs.into_iter().zip(results) {
                let _ = tx.send(res);
            }
        }
    }

    async fn execute_batch_requests(&self, reqs: Vec<ScriptRequest>) -> Vec<Result<RespValue>> {
        let total = reqs.len();
        let mut out: Vec<Option<Result<RespValue>>> = (0..total).map(|_| None).collect();
        let mut valid: Vec<(usize, ScriptRequest)> = Vec::with_capacity(total);
        for (idx, req) in reqs.into_iter().enumerate() {
            match self.cluster.authorize_slot(req.slot, true, false, false) {
                Ok(gid) if gid == req.group_id => valid.push((idx, req)),
                Ok(_) => {
                    out[idx] = Some(Err(Error::TryAgain("group ownership changed".into())));
                }
                Err(err) => out[idx] = Some(Err(clone_error(&err))),
            }
        }
        if valid.is_empty() {
            return finalize(out);
        }
        let mut slots = Vec::with_capacity(valid.len());
        let mut stripes = Vec::with_capacity(valid.len() * 2);
        for (_, req) in &valid {
            slots.push(req.slot);
            stripes.extend(req.keys.iter().map(|k| self.locks.stripe_index(k)));
        }
        slots.sort_unstable();
        slots.dedup();
        let group_id = valid[0].1.group_id;
        let first_slot = valid[0].1.slot;
        let _guard = self.locks.lock_stripes_write(stripes).await;
        if let Err(err) = self
            .cluster
            .prepare_authorized_write(first_slot, group_id)
            .await
        {
            for (idx, _) in &valid {
                out[*idx] = Some(Err(clone_error(&err)));
            }
            return finalize(out);
        }
        let mut items = Vec::with_capacity(valid.len());
        for (_, req) in &valid {
            items.push(BatchEvalItem {
                entry: Arc::clone(&req.entry),
                keys: req.keys.clone(),
                argv: req.argv.clone(),
                read_only: false,
            });
        }
        let view: Arc<dyn StoreView> = Arc::clone(self.cluster.data_db()) as Arc<dyn StoreView>;
        let (tx, rx) = oneshot::channel();
        if let Err(err) = self.scripts.submit_eval_batch(view, items, move |res| {
            let _ = tx.send(res);
        }) {
            let err = clone_error(&err);
            for (idx, _) in &valid {
                out[*idx] = Some(Err(clone_error(&err)));
            }
            return finalize(out);
        }
        let batch_out = match rx.await {
            Ok(Ok(out)) => out,
            Ok(Err(err)) => {
                for (idx, _) in &valid {
                    out[*idx] = Some(Err(clone_error(&err)));
                }
                return finalize(out);
            }
            Err(_) => {
                for (idx, _) in &valid {
                    out[*idx] = Some(Err(Error::Script(
                        "script worker dropped before completion".into(),
                    )));
                }
                return finalize(out);
            }
        };
        let crate::script::ScriptBatchOutput { results, batch } = batch_out;
        if !batch.is_empty()
            && let Err(err) = self
                .cluster
                .commit_group_batch(group_id, &slots, batch)
                .await
        {
            let err = clone_error(&err);
            for (idx, _) in &valid {
                out[*idx] = Some(Err(clone_error(&err)));
            }
            return finalize(out);
        }
        for ((idx, _), res) in valid.into_iter().zip(results) {
            out[idx] = Some(res);
        }
        finalize(out)
    }
}

impl Clone for ClusterScriptCoalescer {
    fn clone(&self) -> Self {
        Self {
            queues: Arc::clone(&self.queues),
            cluster: Arc::clone(&self.cluster),
            locks: Arc::clone(&self.locks),
            scripts: Arc::clone(&self.scripts),
        }
    }
}

fn request_bytes(req: &ScriptRequest) -> usize {
    64usize
        .saturating_add(req.keys.iter().map(Bytes::len).sum::<usize>())
        .saturating_add(req.argv.iter().map(Bytes::len).sum::<usize>())
}

fn finalize(out: Vec<Option<Result<RespValue>>>) -> Vec<Result<RespValue>> {
    out.into_iter()
        .map(|item| item.unwrap_or_else(|| Err(Error::Script("missing coalesced result".into()))))
        .collect()
}

fn clone_error(err: &Error) -> Error {
    match err {
        Error::WrongType => Error::WrongType,
        Error::CrossSlot => Error::CrossSlot,
        Error::Moved { slot, addr } => Error::Moved {
            slot: *slot,
            addr: addr.clone(),
        },
        Error::Ask { slot, addr } => Error::Ask {
            slot: *slot,
            addr: addr.clone(),
        },
        Error::BusyKey => Error::BusyKey,
        Error::NoAuth => Error::NoAuth,
        Error::NotInteger => Error::NotInteger,
        Error::NotFloat => Error::NotFloat,
        _ => Error::Script(err.to_string()),
    }
}
