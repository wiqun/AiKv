//! 集群模式执行后端 (`ClusterBackend`): `RouteSnapshot` 路由校验, `LeaseRead` 线性读与 `DataGroup` 共识写入.

use std::sync::Arc;

use bytes::Bytes;
use tokio::sync::oneshot;

use crate::cluster::{ClusterNode, GroupId, PreparedSlot};
use crate::common::{CommandFlags, CommandMeta, Error, Result, extract_keys, single_slot};
use crate::engine::CommandEngine;
use crate::protocol::RespValue;
use crate::script::{EvalRequest, ScriptOutput, ScriptRuntime};
use crate::server::backend::{BatchItem, execute_dbsize, has_single_first_key, submit_script_eval};
use crate::server::cluster_cmd::dispatch_cluster_cmd;
use crate::server::cluster_coalescer::ClusterWriteCoalescer;
use crate::server::locks::LockManager;
use crate::server::script_batch::{ScriptPipelineItem, execute_cluster_script_pipeline};
use crate::server::script_coalescer::ClusterScriptCoalescer;
use crate::server::worker::StorageWorkerPool;
use crate::storage::{DataDB, DataSnapshot, StoreView};

const MAX_CLUSTER_PIPELINE_RUN: usize = 64;

/// 集群模式执行后端: 对接 `ClusterNode` (`MetaRaft` + `DataGroup`), `LockManager`, `ClusterWriteCoalescer` 与 `StorageWorkerPool`.
pub(crate) struct ClusterBackend {
    cluster: Arc<ClusterNode>,
    io_pool: Arc<StorageWorkerPool>,
    engine: Arc<CommandEngine>,
    locks: Arc<LockManager>,
    coalescer: ClusterWriteCoalescer,
    script_coalescer: ClusterScriptCoalescer,
}

impl ClusterBackend {
    pub(crate) fn new(
        cluster: Arc<ClusterNode>,
        io_pool: Arc<StorageWorkerPool>,
        engine: Arc<CommandEngine>,
        locks: Arc<LockManager>,
        scripts: Arc<ScriptRuntime>,
    ) -> Self {
        let coalescer = ClusterWriteCoalescer::new(
            Arc::clone(&cluster),
            Arc::clone(&locks),
            Arc::clone(&engine),
        );
        let script_coalescer =
            ClusterScriptCoalescer::new(Arc::clone(&cluster), Arc::clone(&locks), scripts);
        Self {
            cluster,
            io_pool,
            engine,
            locks,
            coalescer,
            script_coalescer,
        }
    }

    pub(crate) fn data_db(&self) -> &Arc<DataDB> {
        self.cluster.data_db()
    }

    pub(crate) fn cluster_info_summary(&self) -> crate::cluster::ClusterInfoSummary {
        self.cluster.info_summary()
    }

    pub(crate) fn write_queue_stats(
        &self,
    ) -> crate::server::cluster_coalescer::ClusterWriteQueueStats {
        self.coalescer.queue_stats()
    }

    pub(crate) fn publish_message(&self, channel: &[u8], payload: &[u8]) -> usize {
        self.cluster.publish_cluster_pubsub(channel, payload)
    }

    pub(crate) async fn handle_cluster_command(
        &self,
        args: &[Bytes],
        now_ms: u64,
    ) -> Result<RespValue> {
        dispatch_cluster_cmd(&self.cluster, &self.io_pool, args, now_ms).await
    }

    pub(crate) async fn execute_data_cmd(
        &self,
        meta: &'static CommandMeta,
        args: &[Bytes],
        asking: bool,
        readonly_conn: bool,
    ) -> Result<RespValue> {
        let is_ro = meta.flags.contains(CommandFlags::READONLY);
        let single_key;
        let arg_slices: Vec<&[u8]>;
        let multi_keys;
        let keys: &[&[u8]] = if has_single_first_key(meta, args) {
            single_key = [args[0].as_ref()];
            &single_key
        } else {
            arg_slices = args.iter().map(Bytes::as_ref).collect();
            multi_keys = extract_keys(meta, &arg_slices)?;
            &multi_keys
        };
        let slot = single_slot(keys.iter().copied())?;
        if !is_ro
            && !asking
            && !meta.is_blocking_offload()
            && let Some(s) = slot
        {
            let gid = self.cluster.authorize_slot(s, true, false, readonly_conn)?;
            if keys.len() == 1 {
                let stripe = self.locks.stripe_index(keys[0]);
                return self
                    .coalescer
                    .submit_single_one_stripe(gid, s, stripe, meta, args)
                    .await;
            }
            let stripes = keys.iter().map(|k| self.locks.stripe_index(k)).collect();
            return self
                .coalescer
                .submit_single(gid, s, stripes, meta, args)
                .await;
        }
        let pre_gid = if !is_ro && let Some(s) = slot {
            Some(
                self.cluster
                    .authorize_slot(s, true, asking, readonly_conn)?,
            )
        } else {
            None
        };
        let _guard = if is_ro {
            None
        } else {
            Some(self.locks.lock_keys_write(keys).await)
        };
        self.execute_and_commit(slot, pre_gid, !is_ro, asking, readonly_conn, meta, args)
            .await
    }

    pub(crate) async fn execute_atom_cmd(
        &self,
        meta: &'static CommandMeta,
        args: Vec<Bytes>,
        keys: &[Vec<u8>],
        asking: bool,
        readonly_conn: bool,
    ) -> Result<RespValue> {
        let key_refs: Vec<&[u8]> = keys.iter().map(Vec::as_slice).collect();
        let slot = single_slot(key_refs.iter().copied())?;
        if !asking && let Some(s) = slot {
            let gid = self.cluster.authorize_slot(s, true, false, readonly_conn)?;
            let stripes = key_refs
                .iter()
                .map(|k| self.locks.stripe_index(k))
                .collect();
            return self
                .coalescer
                .submit_single(gid, s, stripes, meta, &args)
                .await;
        }
        let pre_gid = match slot {
            Some(s) => Some(
                self.cluster
                    .authorize_slot(s, true, asking, readonly_conn)?,
            ),
            None => None,
        };
        let _guard = self.locks.lock_keys_write(&key_refs).await;
        self.execute_and_commit(slot, pre_gid, true, asking, readonly_conn, meta, &args)
            .await
    }

    pub(crate) async fn execute_pipeline_batch(
        &self,
        items: Vec<BatchItem>,
        has_write: bool,
        readonly_conn: bool,
    ) -> Result<Vec<Result<RespValue>>> {
        if !has_write {
            return self.execute_readonly_pipeline(items, readonly_conn).await;
        }
        self.execute_mixed_pipeline(items, readonly_conn).await
    }

    async fn execute_readonly_pipeline(
        &self,
        items: Vec<BatchItem>,
        readonly_conn: bool,
    ) -> Result<Vec<Result<RespValue>>> {
        let mut routed = Vec::with_capacity(items.len());
        let mut distinct_groups: Vec<(GroupId, u16)> = Vec::with_capacity(4);
        for (meta, args) in items {
            let slot_res = extract_item_slot(meta, &args).and_then(|slot| match slot {
                Some(s) => {
                    let gid = self
                        .cluster
                        .authorize_slot(s, false, false, readonly_conn)?;
                    if !readonly_conn && !distinct_groups.iter().any(|&(g, _)| g == gid) {
                        distinct_groups.push((gid, s));
                    }
                    Ok(Some(gid))
                }
                None => Ok(None),
            });
            routed.push((meta, args, slot_res));
        }

        let mut group_errs: Vec<(GroupId, Option<Error>)> = Vec::new();
        if !distinct_groups.is_empty() {
            if distinct_groups.len() == 1 {
                let (gid, slot) = distinct_groups[0];
                if let Err(err) = self
                    .cluster
                    .ensure_linearizable_read_for_slot(slot, gid)
                    .await
                {
                    group_errs.push((gid, Some(err)));
                }
            } else {
                let futs = distinct_groups.iter().map(|&(gid, slot)| async move {
                    (
                        gid,
                        self.cluster
                            .ensure_linearizable_read_for_slot(slot, gid)
                            .await
                            .err(),
                    )
                });
                group_errs = futures_util::future::join_all(futs).await;
            }
        }

        let mut out = Vec::with_capacity(routed.len());
        let db = self.cluster.data_db();
        let mut snap: Option<DataSnapshot<'_>> = None;
        let now_ms = self.engine.now_ms();
        let mut i = 0usize;
        while i < routed.len() {
            let (meta, args, slot_res) = &routed[i];
            let can_batch = meta.name == "GET"
                && args.len() == 1
                && !meta.needs_read_snapshot()
                && match slot_res {
                    Ok(Some(gid)) => !group_errs.iter().any(|(g, e)| g == gid && e.is_some()),
                    _ => false,
                };
            if can_batch {
                let mut keys: Vec<&[u8]> = Vec::new();
                let mut end = i;
                while end < routed.len() {
                    let (m, a, s) = &routed[end];
                    let ok = m.name == "GET"
                        && a.len() == 1
                        && !m.needs_read_snapshot()
                        && match s {
                            Ok(Some(gid)) => {
                                !group_errs.iter().any(|(g, e)| g == gid && e.is_some())
                            }
                            _ => false,
                        };
                    if !ok {
                        break;
                    }
                    keys.push(a[0].as_ref());
                    end += 1;
                }
                out.extend(self.engine.execute_get_batch(db.as_ref(), &keys, now_ms));
                i = end;
                continue;
            }
            let res = match slot_res {
                Err(err) => Err(clone_batch_err(err)),
                Ok(gid_opt) => {
                    if let Some(gid) = gid_opt
                        && let Some((_, Some(err))) = group_errs.iter().find(|(g, _)| g == gid)
                    {
                        Err(clone_batch_err(err))
                    } else if meta.needs_read_snapshot() {
                        let s = snap.get_or_insert_with(|| db.snapshot());
                        self.engine.execute_readonly_meta_at(s, meta, args, now_ms)
                    } else {
                        self.engine
                            .execute_readonly_meta_at(db.as_ref(), meta, args, now_ms)
                    }
                }
            };
            out.push(res);
            i += 1;
        }
        Ok(out)
    }

    async fn execute_mixed_pipeline(
        &self,
        items: Vec<BatchItem>,
        readonly_conn: bool,
    ) -> Result<Vec<Result<RespValue>>> {
        let total_len = items.len();
        let mut direct_errs: Vec<(usize, Error)> = Vec::new();
        let mut buckets: Vec<GroupBucket> = Vec::with_capacity(4);

        for (orig_idx, (meta, args)) in items.into_iter().enumerate() {
            let is_write = !meta.flags.contains(CommandFlags::READONLY);
            let (slot, gid, stripes) =
                match self.route_pipeline_item(meta, &args, is_write, readonly_conn) {
                    Ok(r) => r,
                    Err(err) => {
                        direct_errs.push((orig_idx, err));
                        continue;
                    }
                };
            let b_idx = match buckets.iter().position(|b| b.gid == gid) {
                Some(idx) => idx,
                None => {
                    buckets.push(GroupBucket {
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
                .is_none_or(|c| c.ops.len() >= MAX_CLUSTER_PIPELINE_RUN)
            {
                bucket.chunks.push(PipelineChunk::new());
            }
            let c_idx = bucket.chunks.len() - 1;
            let chunk = &mut bucket.chunks[c_idx];
            chunk.has_write |= is_write;
            if let Some(s) = slot
                && !chunk.slots.contains(&s)
            {
                chunk.slots.push(s);
            }
            chunk.stripes.extend(stripes);
            chunk.ops.push((meta, args));
            chunk.orig_indices.push(orig_idx);
        }

        let mut out: Vec<Option<Result<RespValue>>> = (0..total_len).map(|_| None).collect();
        for (idx, err) in direct_errs {
            out[idx] = Some(Err(err));
        }
        if buckets.len() == 1 {
            if let Some(bucket) = buckets.pop() {
                for (idx, res) in self.execute_group_bucket(bucket, readonly_conn).await {
                    out[idx] = Some(res);
                }
            }
        } else if !buckets.is_empty() {
            let all_group_results = futures_util::future::join_all(
                buckets
                    .into_iter()
                    .map(|b| self.execute_group_bucket(b, readonly_conn)),
            )
            .await;
            for group_res in all_group_results {
                for (idx, res) in group_res {
                    out[idx] = Some(res);
                }
            }
        }
        Ok(out
            .into_iter()
            .map(|item| {
                item.unwrap_or_else(|| Err(Error::Cluster("missing pipeline result".into())))
            })
            .collect())
    }

    async fn execute_group_bucket(
        &self,
        bucket: GroupBucket,
        readonly_conn: bool,
    ) -> Vec<(usize, Result<RespValue>)> {
        let total: usize = bucket.chunks.iter().map(|c| c.orig_indices.len()).sum();
        let mut out = Vec::with_capacity(total);
        for chunk in bucket.chunks {
            let orig_indices = chunk.orig_indices;
            let res_list = if !chunk.has_write {
                match self
                    .execute_readonly_pipeline(chunk.ops, readonly_conn)
                    .await
                {
                    Ok(res) => res,
                    Err(err) => orig_indices
                        .iter()
                        .map(|_| Err(clone_batch_err(&err)))
                        .collect(),
                }
            } else {
                match self
                    .coalescer
                    .submit_run(bucket.gid, chunk.slots, chunk.stripes, chunk.ops)
                    .await
                {
                    Ok(res) => res,
                    Err(err) => orig_indices
                        .iter()
                        .map(|_| Err(clone_batch_err(&err)))
                        .collect(),
                }
            };
            out.extend(orig_indices.into_iter().zip(res_list));
        }
        out
    }

    fn route_pipeline_item(
        &self,
        meta: &'static CommandMeta,
        args: &[Bytes],
        is_write: bool,
        readonly_conn: bool,
    ) -> Result<(Option<u16>, GroupId, Vec<usize>)> {
        let (slot, stripes) = if has_single_first_key(meta, args) {
            let k = args[0].as_ref();
            let s = single_slot(std::iter::once(k))?;
            let st = if is_write {
                vec![self.locks.stripe_index(k)]
            } else {
                Vec::new()
            };
            (s, st)
        } else {
            let slices: Vec<&[u8]> = args.iter().map(Bytes::as_ref).collect();
            let keys = extract_keys(meta, &slices)?;
            let s = single_slot(keys.iter().copied())?;
            let st = if is_write {
                keys.iter().map(|k| self.locks.stripe_index(k)).collect()
            } else {
                Vec::new()
            };
            (s, st)
        };
        let Some(s) = slot else {
            return Err(Error::Cluster("missing slot for pipeline command".into()));
        };
        let gid = self
            .cluster
            .authorize_slot(s, is_write, false, readonly_conn)?;
        Ok((Some(s), gid, stripes))
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn execute_script_eval(
        &self,
        scripts: &ScriptRuntime,
        cmd_name: &str,
        head: &Bytes,
        keys: Vec<Bytes>,
        argv: Vec<Bytes>,
        read_only: bool,
        asking: bool,
        readonly_conn: bool,
    ) -> Result<RespValue> {
        let key_refs: Vec<&[u8]> = keys.iter().map(Bytes::as_ref).collect();
        let slot = single_slot(key_refs.iter().copied())?;
        let pre_gid = if !read_only && let Some(s) = slot {
            Some(
                self.cluster
                    .authorize_slot(s, true, asking, readonly_conn)?,
            )
        } else {
            None
        };
        if !read_only
            && !asking
            && !readonly_conn
            && !keys.is_empty()
            && let (Some(s), Some(gid)) = (slot, pre_gid)
        {
            let entry = scripts.resolve_script(cmd_name, head)?;
            return self
                .script_coalescer
                .submit(gid, s, keys, argv, entry)
                .await;
        }
        // 集群脚本按 Redis Cluster 规范仅访问 KEYS 声明的键, 用 Key 级写锁代替整 Slot 排他锁以释放并发度
        let _guard = if read_only {
            None
        } else {
            Some(self.locks.lock_keys_write(&key_refs).await)
        };
        let prepared = if let Some(s) = slot
            && let Some(gid) = pre_gid
        {
            Some(self.cluster.prepare_authorized_write(s, gid).await?)
        } else {
            self.cluster
                .prepare_slot_access(slot, !read_only, asking, readonly_conn)
                .await?
        };
        let view: Arc<dyn StoreView> = if !read_only && !keys.is_empty() {
            Arc::clone(self.cluster.data_db()) as Arc<dyn StoreView>
        } else {
            Arc::new(self.cluster.data_db().owned_snapshot())
        };
        let (tx, rx) = oneshot::channel();
        let req = EvalRequest {
            view,
            keys,
            argv,
            read_only,
        };
        submit_script_eval(scripts, cmd_name, head, req, move |res| {
            let _ = tx.send(res);
        })?;
        let out: ScriptOutput = rx
            .await
            .map_err(|_| Error::Script("script worker dropped before completion".into()))??;
        if !read_only && !out.batch.is_empty() {
            self.cluster
                .commit_slot_batch(prepared, asking, out.batch)
                .await?;
        }
        Ok(out.value)
    }

    pub(crate) async fn execute_script_pipeline(
        &self,
        scripts: &ScriptRuntime,
        items: Vec<ScriptPipelineItem>,
        readonly_conn: bool,
    ) -> Result<Vec<Result<RespValue>>> {
        execute_cluster_script_pipeline(&self.cluster, &self.locks, scripts, items, readonly_conn)
            .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn execute_and_commit(
        &self,
        slot: Option<u16>,
        pre_authorized_gid: Option<crate::cluster::GroupId>,
        is_write: bool,
        asking: bool,
        readonly_conn: bool,
        meta: &'static CommandMeta,
        args: &[Bytes],
    ) -> Result<RespValue> {
        let prepared: Option<PreparedSlot> = match (slot, pre_authorized_gid) {
            (Some(s), Some(gid)) if is_write => {
                Some(self.cluster.prepare_authorized_write(s, gid).await?)
            }
            _ => {
                self.cluster
                    .prepare_slot_access(slot, is_write, asking, readonly_conn)
                    .await?
            }
        };
        if meta.name == "DBSIZE" {
            return execute_dbsize(self.cluster.data_db(), &self.io_pool, &self.engine, args).await;
        }
        let db = self.cluster.data_db();
        let (resp, batch) = if meta.is_blocking_offload() {
            let db_c = Arc::clone(db);
            let engine = Arc::clone(&self.engine);
            let args_owned = args.to_vec();
            self.io_pool
                .run(move || {
                    let snap = db_c.snapshot();
                    engine.execute_meta(&snap, meta, &args_owned)
                })
                .await??
        } else if !is_write {
            let resp = if meta.needs_read_snapshot() {
                let snap = db.snapshot();
                self.engine.execute_readonly_meta(&snap, meta, args)?
            } else {
                self.engine.execute_readonly_meta(db.as_ref(), meta, args)?
            };
            return Ok(resp);
        } else if slot.is_some() {
            self.engine.execute_meta(db.as_ref(), meta, args)?
        } else {
            let snap = db.snapshot();
            self.engine.execute_meta(&snap, meta, args)?
        };
        if !batch.is_empty() {
            self.cluster
                .commit_slot_batch(prepared, asking, batch)
                .await?;
        }
        Ok(resp)
    }
}

struct PipelineChunk {
    has_write: bool,
    slots: Vec<u16>,
    stripes: Vec<usize>,
    ops: Vec<BatchItem>,
    orig_indices: Vec<usize>,
}

impl PipelineChunk {
    fn new() -> Self {
        Self {
            has_write: false,
            slots: Vec::new(),
            stripes: Vec::new(),
            ops: Vec::new(),
            orig_indices: Vec::new(),
        }
    }
}

struct GroupBucket {
    gid: GroupId,
    chunks: Vec<PipelineChunk>,
}

fn extract_item_slot(meta: &'static CommandMeta, args: &[Bytes]) -> Result<Option<u16>> {
    if has_single_first_key(meta, args) {
        return single_slot(std::iter::once(args[0].as_ref()));
    }
    let slices: Vec<&[u8]> = args.iter().map(Bytes::as_ref).collect();
    let keys = extract_keys(meta, &slices)?;
    single_slot(keys.iter().copied())
}

pub(super) fn clone_batch_err(err: &Error) -> Error {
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
