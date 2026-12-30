//! 单机写型 Lua 同槽跨连接合批 (`StandaloneScriptCoalescer`): 保持槽级互斥语义并摊薄 worker/WAL 提交开销.

use std::collections::VecDeque;
use std::sync::Arc;

use bytes::Bytes;
use parking_lot::Mutex;
use rustc_hash::FxHashMap;
use tokio::sync::oneshot;

use crate::common::{Error, Result};
use crate::protocol::RespValue;
use crate::script::{BatchEvalItem, CachedScript, ScriptBatchOutput, ScriptRuntime};
use crate::server::locks::LockManager;
use crate::storage::{DataDB, StoreView};

const MAX_SCRIPT_BATCH: usize = 64;
const MAX_SCRIPT_BATCH_BYTES: usize = 512 * 1024;

struct ScriptRequest {
    keys: Vec<Bytes>,
    argv: Vec<Bytes>,
    entry: Arc<CachedScript>,
}

struct PendingScript {
    req: ScriptRequest,
    tx: oneshot::Sender<Result<RespValue>>,
    approx_bytes: usize,
}

struct SlotScriptQueue {
    in_flight: bool,
    pending: VecDeque<PendingScript>,
}

/// 每槽队列聚合写型 Lua, 保持 `SlotLock::write` 串行边界, 空闲首请求零等待执行.
pub(crate) struct StandaloneScriptCoalescer {
    queues: Arc<Mutex<FxHashMap<u16, Arc<Mutex<SlotScriptQueue>>>>>,
    db: Arc<DataDB>,
    locks: Arc<LockManager>,
    scripts: Arc<ScriptRuntime>,
    sync_wal: bool,
}

struct LeaderGuard {
    coalescer: StandaloneScriptCoalescer,
    queue: Arc<Mutex<SlotScriptQueue>>,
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
            handle.spawn(async move {
                coalescer.drain_loop(queue).await;
            });
        } else {
            self.queue.lock().in_flight = false;
        }
    }
}

impl StandaloneScriptCoalescer {
    pub(crate) fn new(
        db: Arc<DataDB>,
        locks: Arc<LockManager>,
        scripts: Arc<ScriptRuntime>,
        sync_wal: bool,
    ) -> Self {
        Self {
            queues: Arc::new(Mutex::new(FxHashMap::default())),
            db,
            locks,
            scripts,
            sync_wal,
        }
    }

    fn queue_for(&self, slot: u16) -> Arc<Mutex<SlotScriptQueue>> {
        if let Some(q) = self.queues.lock().get(&slot) {
            return Arc::clone(q);
        }
        let mut map = self.queues.lock();
        Arc::clone(map.entry(slot).or_insert_with(|| {
            Arc::new(Mutex::new(SlotScriptQueue {
                in_flight: false,
                pending: VecDeque::new(),
            }))
        }))
    }

    pub(crate) async fn submit(
        &self,
        slot: u16,
        keys: Vec<Bytes>,
        argv: Vec<Bytes>,
        entry: Arc<CachedScript>,
    ) -> Result<RespValue> {
        let mut req = Some(ScriptRequest { keys, argv, entry });
        let queue = self.queue_for(slot);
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
                .map_err(|_| Error::TryAgain("standalone script coalescer dropped".into()))?;
            return res;
        }
        let Some(req) = req.take() else {
            return Err(Error::Script("missing script request".into()));
        };
        let _guard = LeaderGuard {
            coalescer: self.clone(),
            queue: Arc::clone(&queue),
        };
        let mut results = self.execute_batch_requests(vec![req]).await;
        results
            .pop()
            .unwrap_or_else(|| Err(Error::Script("missing coalesced result".into())))
    }

    async fn drain_loop(&self, queue: Arc<Mutex<SlotScriptQueue>>) {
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
        if reqs.is_empty() {
            return Vec::new();
        }
        let total = reqs.len();
        let Some(first_key) = reqs.first().and_then(|req| req.keys.first()).cloned() else {
            return fail_all(total, &Error::Script("missing script key".into()));
        };
        let _guard = self.locks.lock_slots_exclusive(&[first_key.as_ref()]).await;
        let items = reqs
            .into_iter()
            .map(|req| BatchEvalItem {
                entry: req.entry,
                keys: req.keys,
                argv: req.argv,
                read_only: false,
                deadline: None,
                cancel: None,
            })
            .collect();
        let view: Arc<dyn StoreView> = Arc::clone(&self.db) as Arc<dyn StoreView>;
        let (tx, rx) = oneshot::channel();
        if let Err(err) = self.scripts.submit_eval_batch(view, items, move |res| {
            let _ = tx.send(res);
        }) {
            return fail_all(total, &err);
        }
        let batch_out = match rx.await {
            Ok(Ok(out)) => out,
            Ok(Err(err)) => return fail_all(total, &err),
            Err(_) => {
                return fail_all(
                    total,
                    &Error::Script("script worker dropped before completion".into()),
                );
            }
        };
        let ScriptBatchOutput { results, batch } = batch_out;
        if !batch.is_empty()
            && let Err(err) = self.db.apply_batch_owned(batch, self.sync_wal)
        {
            return fail_all(total, &err);
        }
        results
    }
}

impl Clone for StandaloneScriptCoalescer {
    fn clone(&self) -> Self {
        Self {
            queues: Arc::clone(&self.queues),
            db: Arc::clone(&self.db),
            locks: Arc::clone(&self.locks),
            scripts: Arc::clone(&self.scripts),
            sync_wal: self.sync_wal,
        }
    }
}

fn request_bytes(req: &ScriptRequest) -> usize {
    64usize
        .saturating_add(req.keys.iter().map(Bytes::len).sum::<usize>())
        .saturating_add(req.argv.iter().map(Bytes::len).sum::<usize>())
}

fn fail_all(total: usize, err: &Error) -> Vec<Result<RespValue>> {
    (0..total).map(|_| Err(clone_error(err))).collect()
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
        Error::TryAgain(msg) => Error::TryAgain(msg.clone()),
        _ => Error::Script(err.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::{AiKvConfig, StorageConfig, key_slot};
    use crate::engine::CommandEngine;
    use tempfile::tempdir;

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn srv_script_sa_01_standalone_coalescer_same_slot_preserves_all_increments() {
        let dir = tempdir().expect("tmp");
        let db = Arc::new(DataDB::open(dir.path(), &StorageConfig::default()).expect("open"));
        let engine = Arc::new(CommandEngine::new(1).expect("engine"));
        let cfg = AiKvConfig::for_testing();
        let scripts = Arc::new(ScriptRuntime::new(engine, &cfg.script, 2).expect("scripts"));
        let locks = Arc::new(LockManager::new_standalone(64));
        let coalescer =
            StandaloneScriptCoalescer::new(Arc::clone(&db), locks, Arc::clone(&scripts), false);
        let entry = scripts
            .resolve_script(
                "EVAL",
                &Bytes::from_static(b"return redis.call('INCR', KEYS[1])"),
            )
            .expect("entry");
        let key = Bytes::from_static(b"{same}:counter");
        let slot = key_slot(&key);

        let mut tasks = Vec::new();
        for _ in 0..128 {
            let c = coalescer.clone();
            let k = key.clone();
            let e = Arc::clone(&entry);
            tasks.push(tokio::spawn(async move {
                c.submit(slot, vec![k], Vec::new(), e).await
            }));
        }
        let mut values = Vec::with_capacity(128);
        for task in tasks {
            let RespValue::Integer(v) = task.await.expect("join").expect("submit") else {
                panic!("expected integer");
            };
            values.push(v);
        }
        values.sort_unstable();
        assert_eq!(values, (1..=128).collect::<Vec<_>>());
    }
}
