//! 服务端流水线脚本合批编排 (`EVAL` / `EVALSHA` / `EVAL_RO` / `EVALSHA_RO`): 单次工作线程调度与单次持久化/共识提交.

use std::sync::Arc;

use bytes::Bytes;
use tokio::sync::oneshot;

use crate::cluster::{ClusterNode, GroupId};
use crate::common::{CommandMeta, Error, Result, single_slot};
use crate::protocol::RespValue;
use crate::script::{BatchEvalItem, ScriptBatchOutput, ScriptRuntime};
use crate::server::cluster_backend::clone_batch_err;
use crate::server::locks::LockManager;
use crate::storage::{DataDB, StoreView};

const MAX_SCRIPT_PIPELINE_RUN: usize = 64;

/// 流水线待合批执行的单个脚本命令条目.
pub(crate) struct ScriptPipelineItem {
    pub(crate) meta: &'static CommandMeta,
    pub(crate) args: Vec<Bytes>,
}

struct ValidStandaloneItem {
    orig_idx: usize,
    item: BatchEvalItem,
}

struct ScriptChunk {
    has_write: bool,
    slots: Vec<u16>,
    stripes: Vec<usize>,
    items: Vec<BatchEvalItem>,
    orig_indices: Vec<usize>,
}

impl ScriptChunk {
    fn new() -> Self {
        Self {
            has_write: false,
            slots: Vec::new(),
            stripes: Vec::new(),
            items: Vec::new(),
            orig_indices: Vec::new(),
        }
    }
}

struct GroupScriptBucket {
    gid: GroupId,
    chunks: Vec<ScriptChunk>,
}

struct UnslottedScriptItem {
    orig_idx: usize,
    item: BatchEvalItem,
}

/// 单机流水线 `EVAL*` 合批执行: 预解析脚本后一次性加锁, 单次工作线程批次运行并单次 `apply_batch_owned` 落盘.
pub(crate) async fn execute_standalone_script_pipeline(
    db: &Arc<DataDB>,
    locks: &Arc<LockManager>,
    scripts: &ScriptRuntime,
    sync_wal: bool,
    strict_keys: bool,
    items: Vec<ScriptPipelineItem>,
) -> Result<Vec<Result<RespValue>>> {
    let total = items.len();
    let mut results: Vec<Option<Result<RespValue>>> = (0..total).map(|_| None).collect();
    let mut valid = Vec::with_capacity(total);
    let mut write_keys: Vec<Bytes> = Vec::new();
    let mut has_write = false;
    let mut all_writes_keyed = true;

    for (orig_idx, item) in items.into_iter().enumerate() {
        let ro = item.meta.name.ends_with("_RO");
        let (keys, argv) = match crate::script::parse_eval_args(&item.args) {
            Ok(parsed) => parsed,
            Err(err) => {
                results[orig_idx] = Some(Err(err));
                continue;
            }
        };
        let entry = match scripts.resolve_script(item.meta.name, &item.args[0]) {
            Ok(e) => e,
            Err(err) => {
                results[orig_idx] = Some(Err(err));
                continue;
            }
        };
        if !ro {
            has_write = true;
            if keys.is_empty() {
                all_writes_keyed = false;
            } else {
                write_keys.extend(keys.iter().cloned());
            }
        }
        valid.push(ValidStandaloneItem {
            orig_idx,
            item: BatchEvalItem {
                entry,
                keys,
                argv,
                read_only: ro,
                deadline: None,
                cancel: None,
            },
        });
    }

    if valid.is_empty() {
        return Ok(finalize_results(results));
    }

    let _guard = if has_write && !write_keys.is_empty() {
        let key_refs: Vec<&[u8]> = write_keys.iter().map(Bytes::as_ref).collect();
        if strict_keys {
            Some(locks.lock_keys_write(&key_refs).await)
        } else {
            Some(locks.lock_slots_exclusive(&key_refs).await)
        }
    } else {
        None
    };

    let view: Arc<dyn StoreView> = if has_write && all_writes_keyed {
        Arc::clone(db) as Arc<dyn StoreView>
    } else {
        Arc::new(db.owned_snapshot())
    };

    let mut orig_indices = Vec::with_capacity(valid.len());
    let mut batch_items = Vec::with_capacity(valid.len());
    for entry in valid {
        orig_indices.push(entry.orig_idx);
        batch_items.push(entry.item);
    }

    let commit_target = has_write.then(|| (Arc::clone(db), sync_wal));
    let (tx, rx) = oneshot::channel();
    let on_done = move |mut res: Result<ScriptBatchOutput>| {
        if let (Ok(out), Some((db_ref, wal))) = (&mut res, &commit_target)
            && !out.batch.is_empty()
            && let Err(err) = db_ref.apply_batch_owned(std::mem::take(&mut out.batch), *wal)
        {
            res = Err(err);
        }
        let _ = tx.send(res);
    };
    scripts.submit_eval_batch(view, batch_items, on_done)?;
    let out = rx
        .await
        .map_err(|_| Error::Script("script worker dropped before completion".into()))??;

    for (idx, res) in orig_indices.into_iter().zip(out.results) {
        results[idx] = Some(res);
    }
    Ok(finalize_results(results))
}

/// 集群流水线 `EVAL*` 按 `DataGroup` 分桶并发合批: 组内一次 `KeyLock` + 一次工作线程执行 + 单条 Raft 共识批写.
pub(crate) async fn execute_cluster_script_pipeline(
    cluster: &Arc<ClusterNode>,
    locks: &Arc<LockManager>,
    scripts: &ScriptRuntime,
    items: Vec<ScriptPipelineItem>,
    readonly_conn: bool,
) -> Result<Vec<Result<RespValue>>> {
    let total = items.len();
    let mut results: Vec<Option<Result<RespValue>>> = (0..total).map(|_| None).collect();
    let mut buckets: Vec<GroupScriptBucket> = Vec::new();
    let mut unslotted: Vec<UnslottedScriptItem> = Vec::new();

    for (orig_idx, item) in items.into_iter().enumerate() {
        let ro = item.meta.name.ends_with("_RO");
        let (keys, argv) = match crate::script::parse_eval_args(&item.args) {
            Ok(parsed) => parsed,
            Err(err) => {
                results[orig_idx] = Some(Err(err));
                continue;
            }
        };
        let key_refs: Vec<&[u8]> = keys.iter().map(Bytes::as_ref).collect();
        let slot = match single_slot(key_refs.iter().copied()) {
            Ok(s) => s,
            Err(err) => {
                results[orig_idx] = Some(Err(err));
                continue;
            }
        };
        let Some(s) = slot else {
            let entry = match scripts.resolve_script(item.meta.name, &item.args[0]) {
                Ok(e) => e,
                Err(err) => {
                    results[orig_idx] = Some(Err(err));
                    continue;
                }
            };
            unslotted.push(UnslottedScriptItem {
                orig_idx,
                item: BatchEvalItem {
                    entry,
                    keys,
                    argv,
                    read_only: ro,
                    deadline: None,
                    cancel: None,
                },
            });
            continue;
        };
        let gid = match cluster.authorize_slot(s, !ro, false, readonly_conn) {
            Ok(g) => g,
            Err(err) => {
                results[orig_idx] = Some(Err(err));
                continue;
            }
        };
        let entry = match scripts.resolve_script(item.meta.name, &item.args[0]) {
            Ok(e) => e,
            Err(err) => {
                results[orig_idx] = Some(Err(err));
                continue;
            }
        };
        let b_idx = match buckets.iter().position(|b| b.gid == gid) {
            Some(idx) => idx,
            None => {
                buckets.push(GroupScriptBucket {
                    gid,
                    chunks: Vec::with_capacity(1),
                });
                buckets.len() - 1
            }
        };
        let bucket = &mut buckets[b_idx];
        if bucket
            .chunks
            .last()
            .is_none_or(|c| c.items.len() >= MAX_SCRIPT_PIPELINE_RUN)
        {
            bucket.chunks.push(ScriptChunk::new());
        }
        let c_idx = bucket.chunks.len() - 1;
        let chunk = &mut bucket.chunks[c_idx];
        chunk.has_write |= !ro;
        if !chunk.slots.contains(&s) {
            chunk.slots.push(s);
        }
        if !ro {
            for k in &key_refs {
                chunk.stripes.push(locks.stripe_index(k));
            }
        }
        chunk.items.push(BatchEvalItem {
            entry,
            keys,
            argv,
            read_only: ro,
            deadline: None,
            cancel: None,
        });
        chunk.orig_indices.push(orig_idx);
    }

    if buckets.len() == 1 {
        if let Some(bucket) = buckets.pop() {
            for (idx, res) in
                execute_cluster_bucket(cluster, locks, scripts, bucket, readonly_conn).await
            {
                results[idx] = Some(res);
            }
        }
    } else if !buckets.is_empty() {
        let all_res = futures_util::future::join_all(
            buckets
                .into_iter()
                .map(|b| execute_cluster_bucket(cluster, locks, scripts, b, readonly_conn)),
        )
        .await;
        for group_res in all_res {
            for (idx, res) in group_res {
                results[idx] = Some(res);
            }
        }
    }

    for entry in unslotted {
        let res = execute_cluster_unslotted(cluster, scripts, entry.item).await;
        results[entry.orig_idx] = Some(res);
    }

    Ok(finalize_results(results))
}

async fn execute_cluster_bucket(
    cluster: &Arc<ClusterNode>,
    locks: &Arc<LockManager>,
    scripts: &ScriptRuntime,
    bucket: GroupScriptBucket,
    readonly_conn: bool,
) -> Vec<(usize, Result<RespValue>)> {
    let total: usize = bucket.chunks.iter().map(|c| c.orig_indices.len()).sum();
    let mut out = Vec::with_capacity(total);
    for mut chunk in bucket.chunks {
        let Some(&first_slot) = chunk.slots.first() else {
            continue;
        };
        let orig_indices = chunk.orig_indices;
        if !chunk.has_write {
            if !readonly_conn
                && let Err(err) = cluster
                    .ensure_linearizable_read_for_slot(first_slot, bucket.gid)
                    .await
            {
                push_chunk_err(&mut out, orig_indices, &err);
                continue;
            }
            let view: Arc<dyn StoreView> = Arc::new(cluster.data_db().owned_snapshot());
            match run_script_batch_async(scripts, view, chunk.items).await {
                Ok(batch_out) => out.extend(orig_indices.into_iter().zip(batch_out.results)),
                Err(err) => push_chunk_raw_err(&mut out, orig_indices, err),
            }
            continue;
        }

        chunk.slots.sort_unstable();
        chunk.slots.dedup();
        let _guard = locks.lock_stripes_write(chunk.stripes).await;
        if let Err(err) = cluster
            .prepare_authorized_write(first_slot, bucket.gid)
            .await
        {
            push_chunk_err(&mut out, orig_indices, &err);
            continue;
        }
        let view: Arc<dyn StoreView> = Arc::clone(cluster.data_db()) as Arc<dyn StoreView>;
        let batch_out = match run_script_batch_async(scripts, view, chunk.items).await {
            Ok(res) => res,
            Err(err) => {
                push_chunk_raw_err(&mut out, orig_indices, err);
                continue;
            }
        };
        if !batch_out.batch.is_empty()
            && let Err(err) = cluster
                .commit_group_batch(bucket.gid, &chunk.slots, batch_out.batch)
                .await
        {
            push_chunk_err(&mut out, orig_indices, &err);
            continue;
        }
        out.extend(orig_indices.into_iter().zip(batch_out.results));
    }
    out
}

async fn execute_cluster_unslotted(
    cluster: &Arc<ClusterNode>,
    scripts: &ScriptRuntime,
    item: BatchEvalItem,
) -> Result<RespValue> {
    let ro = item.read_only;
    let view: Arc<dyn StoreView> = Arc::new(cluster.data_db().owned_snapshot());
    let mut batch_out = run_script_batch_async(scripts, view, vec![item]).await?;
    if !ro && !batch_out.batch.is_empty() {
        cluster
            .commit_slot_batch(None, false, batch_out.batch)
            .await?;
    }
    batch_out
        .results
        .pop()
        .unwrap_or_else(|| Err(Error::Script("missing unslotted script result".into())))
}

async fn run_script_batch_async(
    scripts: &ScriptRuntime,
    view: Arc<dyn StoreView>,
    items: Vec<BatchEvalItem>,
) -> Result<ScriptBatchOutput> {
    let (tx, rx) = oneshot::channel();
    scripts.submit_eval_batch(view, items, move |res| {
        let _ = tx.send(res);
    })?;
    rx.await
        .map_err(|_| Error::Script("script worker dropped before completion".into()))?
}

fn push_chunk_err(
    out: &mut Vec<(usize, Result<RespValue>)>,
    orig_indices: Vec<usize>,
    err: &Error,
) {
    for idx in orig_indices {
        out.push((idx, Err(clone_batch_err(err))));
    }
}

fn push_chunk_raw_err(
    out: &mut Vec<(usize, Result<RespValue>)>,
    orig_indices: Vec<usize>,
    err: Error,
) {
    for idx in orig_indices {
        out.push((idx, Err(clone_script_err(&err))));
    }
}

fn clone_script_err(err: &Error) -> Error {
    match err {
        Error::Script(msg) => Error::Script(msg.clone()),
        Error::ReadOnly(msg) => Error::ReadOnly(msg.clone()),
        Error::NoScript(msg) => Error::NoScript(msg.clone()),
        other => Error::Script(other.to_string()),
    }
}

fn finalize_results(results: Vec<Option<Result<RespValue>>>) -> Vec<Result<RespValue>> {
    results
        .into_iter()
        .map(|item| {
            item.unwrap_or_else(|| Err(Error::Script("missing script pipeline result".into())))
        })
        .collect()
}
