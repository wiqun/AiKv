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
}

impl ClusterBackend {
    pub(crate) fn new(
        cluster: Arc<ClusterNode>,
        io_pool: Arc<StorageWorkerPool>,
        engine: Arc<CommandEngine>,
        locks: Arc<LockManager>,
    ) -> Self {
        let coalescer = ClusterWriteCoalescer::new(
            Arc::clone(&cluster),
            Arc::clone(&locks),
            Arc::clone(&engine),
        );
        Self {
            cluster,
            io_pool,
            engine,
            locks,
            coalescer,
        }
    }

    pub(crate) fn data_db(&self) -> &Arc<DataDB> {
        self.cluster.data_db()
    }

    pub(crate) fn cluster_info_summary(&self) -> crate::cluster::ClusterInfoSummary {
        self.cluster.info_summary()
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
        args: Vec<Bytes>,
        asking: bool,
        readonly_conn: bool,
    ) -> Result<RespValue> {
        let is_ro = meta.flags.contains(CommandFlags::READONLY);
        let single_key;
        let arg_slices: Vec<&[u8]>;
        let multi_keys;
        let keys: &[&[u8]] = if has_single_first_key(meta, &args) {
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
                .submit_single(gid, s, stripes, meta, args)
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
        self.execute_and_commit(slot, pre_gid, true, asking, readonly_conn, meta, args)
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
        let mut checked_groups: Vec<GroupId> = Vec::with_capacity(4);
        let mut out = Vec::with_capacity(items.len());
        let db = self.cluster.data_db();
        let mut snap: Option<DataSnapshot<'_>> = None;
        for (meta, args) in items {
            let res = self
                .exec_readonly_pipeline_item(
                    db,
                    &mut snap,
                    &mut checked_groups,
                    readonly_conn,
                    meta,
                    &args,
                )
                .await;
            out.push(res);
        }
        Ok(out)
    }

    async fn exec_readonly_pipeline_item<'a>(
        &self,
        db: &'a Arc<DataDB>,
        snap: &mut Option<DataSnapshot<'a>>,
        checked_groups: &mut Vec<GroupId>,
        readonly_conn: bool,
        meta: &'static CommandMeta,
        args: &[Bytes],
    ) -> Result<RespValue> {
        let slot = extract_item_slot(meta, args)?;
        if let Some(s) = slot {
            let gid = self
                .cluster
                .authorize_slot(s, false, false, readonly_conn)?;
            if !readonly_conn && !checked_groups.contains(&gid) {
                self.cluster
                    .ensure_linearizable_read_for_slot(s, gid)
                    .await?;
                checked_groups.push(gid);
            }
        }
        if meta.needs_read_snapshot() {
            let s = snap.get_or_insert_with(|| db.snapshot());
            self.engine.execute_readonly_meta(s, meta, args)
        } else {
            self.engine.execute_readonly_meta(db.as_ref(), meta, args)
        }
    }

    async fn execute_mixed_pipeline(
        &self,
        items: Vec<BatchItem>,
        readonly_conn: bool,
    ) -> Result<Vec<Result<RespValue>>> {
        let mut out = Vec::with_capacity(items.len());
        let mut run_gid: Option<GroupId> = None;
        let mut run_has_write = false;
        let mut run_slots: Vec<u16> = Vec::new();
        let mut run_stripes: Vec<usize> = Vec::new();
        let mut run_ops: Vec<BatchItem> = Vec::new();

        for (meta, args) in items {
            let is_write = !meta.flags.contains(CommandFlags::READONLY);
            let route = self.route_pipeline_item(meta, &args, is_write, readonly_conn);
            let Ok((slot, gid, stripes)) = route else {
                self.flush_mixed_run(
                    &mut run_gid,
                    &mut run_has_write,
                    &mut run_slots,
                    &mut run_stripes,
                    &mut run_ops,
                    readonly_conn,
                    &mut out,
                )
                .await;
                if let Err(err) = route {
                    out.push(Err(err));
                }
                continue;
            };
            let same_group = run_gid == Some(gid);
            if !run_ops.is_empty() && (!same_group || run_ops.len() >= MAX_CLUSTER_PIPELINE_RUN) {
                self.flush_mixed_run(
                    &mut run_gid,
                    &mut run_has_write,
                    &mut run_slots,
                    &mut run_stripes,
                    &mut run_ops,
                    readonly_conn,
                    &mut out,
                )
                .await;
            }
            run_gid = Some(gid);
            run_has_write |= is_write;
            if let Some(s) = slot
                && !run_slots.contains(&s)
            {
                run_slots.push(s);
            }
            run_stripes.extend(stripes);
            run_ops.push((meta, args));
        }

        self.flush_mixed_run(
            &mut run_gid,
            &mut run_has_write,
            &mut run_slots,
            &mut run_stripes,
            &mut run_ops,
            readonly_conn,
            &mut out,
        )
        .await;
        Ok(out)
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
    async fn flush_mixed_run(
        &self,
        run_gid: &mut Option<GroupId>,
        run_has_write: &mut bool,
        run_slots: &mut Vec<u16>,
        run_stripes: &mut Vec<usize>,
        run_ops: &mut Vec<BatchItem>,
        readonly_conn: bool,
        out: &mut Vec<Result<RespValue>>,
    ) {
        let Some(gid) = run_gid.take() else {
            return;
        };
        let was_write = std::mem::replace(run_has_write, false);
        let slots = std::mem::take(run_slots);
        let stripes = std::mem::take(run_stripes);
        let ops = std::mem::take(run_ops);
        let op_len = ops.len();
        if !was_write {
            match self.execute_readonly_pipeline(ops, readonly_conn).await {
                Ok(res) => out.extend(res),
                Err(err) => out.extend((0..op_len).map(|_| Err(Error::Cluster(err.to_string())))),
            }
            return;
        }
        match self.coalescer.submit_run(gid, slots, stripes, ops).await {
            Ok(res) => out.extend(res),
            Err(err) => out.extend((0..op_len).map(|_| Err(clone_batch_err(&err)))),
        }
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
        if !read_only && let Some(s) = slot {
            self.cluster
                .authorize_slot(s, true, asking, readonly_conn)?;
        }
        // 集群脚本按 Redis Cluster 规范仅访问 KEYS 声明的键, 用 Key 级写锁代替整 Slot 排他锁以释放并发度
        let _guard = if read_only {
            None
        } else {
            Some(self.locks.lock_keys_write(&key_refs).await)
        };
        let prepared = self
            .cluster
            .prepare_slot_access(slot, !read_only, asking, readonly_conn)
            .await?;
        let view: Arc<dyn StoreView> = Arc::new(self.cluster.data_db().owned_snapshot());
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

    #[allow(clippy::too_many_arguments)]
    async fn execute_and_commit(
        &self,
        slot: Option<u16>,
        pre_authorized_gid: Option<crate::cluster::GroupId>,
        is_write: bool,
        asking: bool,
        readonly_conn: bool,
        meta: &'static CommandMeta,
        args: Vec<Bytes>,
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
            return execute_dbsize(self.cluster.data_db(), &self.io_pool, &self.engine, &args)
                .await;
        }
        let db = self.cluster.data_db();
        let (resp, batch) = if meta.is_blocking_offload() {
            let db_c = Arc::clone(db);
            let engine = Arc::clone(&self.engine);
            self.io_pool
                .run(move || {
                    let snap = db_c.snapshot();
                    engine.execute_meta(&snap, meta, &args)
                })
                .await??
        } else if !is_write {
            let resp = if meta.needs_read_snapshot() {
                let snap = db.snapshot();
                self.engine.execute_readonly_meta(&snap, meta, &args)?
            } else {
                self.engine
                    .execute_readonly_meta(db.as_ref(), meta, &args)?
            };
            return Ok(resp);
        } else if slot.is_some() {
            self.engine.execute_meta(db.as_ref(), meta, &args)?
        } else {
            let snap = db.snapshot();
            self.engine.execute_meta(&snap, meta, &args)?
        };
        if !batch.is_empty() {
            self.cluster
                .commit_slot_batch(prepared, asking, batch)
                .await?;
        }
        Ok(resp)
    }
}

fn extract_item_slot(meta: &'static CommandMeta, args: &[Bytes]) -> Result<Option<u16>> {
    if has_single_first_key(meta, args) {
        return single_slot(std::iter::once(args[0].as_ref()));
    }
    let slices: Vec<&[u8]> = args.iter().map(Bytes::as_ref).collect();
    let keys = extract_keys(meta, &slices)?;
    single_slot(keys.iter().copied())
}

fn clone_batch_err(err: &Error) -> Error {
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
