//! 集群模式执行后端 (`ClusterBackend`): `RouteSnapshot` 路由校验, `LeaseRead` 线性读与 `DataGroup` 共识写入.

use std::sync::Arc;

use bytes::Bytes;
use tokio::sync::oneshot;

use crate::cluster::{ClusterNode, PreparedSlot};
use crate::common::{CommandFlags, CommandMeta, Error, Result, extract_keys, single_slot};
use crate::engine::CommandEngine;
use crate::protocol::RespValue;
use crate::script::{EvalRequest, ScriptOutput, ScriptRuntime};
use crate::server::backend::{execute_dbsize, has_single_first_key, submit_script_eval};
use crate::server::cluster_cmd::dispatch_cluster_cmd;
use crate::server::locks::LockManager;
use crate::server::worker::StorageWorkerPool;
use crate::storage::{DataDB, StoreView};

/// 集群模式执行后端: 对接 `ClusterNode` (`MetaRaft` + `DataGroup`), `LockManager` 与 `StorageWorkerPool`.
pub(crate) struct ClusterBackend {
    cluster: Arc<ClusterNode>,
    io_pool: Arc<StorageWorkerPool>,
    engine: Arc<CommandEngine>,
    locks: Arc<LockManager>,
}

impl ClusterBackend {
    pub(crate) fn new(
        cluster: Arc<ClusterNode>,
        io_pool: Arc<StorageWorkerPool>,
        engine: Arc<CommandEngine>,
        locks: Arc<LockManager>,
    ) -> Self {
        Self {
            cluster,
            io_pool,
            engine,
            locks,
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
