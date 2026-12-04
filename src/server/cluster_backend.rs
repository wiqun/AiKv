//! 集群模式执行后端 (`ClusterBackend`): `RouteSnapshot` 路由校验, `LeaseRead` 线性读与 `DataGroup` 共识写入.

use std::collections::BTreeMap;
use std::sync::Arc;

use bytes::Bytes;
use tokio::sync::oneshot;

use crate::cluster::{ClusterNode, GroupId, data_group_id};
use crate::common::{CommandFlags, CommandMeta, Error, Result, extract_keys, single_slot};
use crate::engine::CommandEngine;
use crate::protocol::RespValue;
use crate::script::{EvalRequest, ScriptOutput, ScriptRuntime};
use crate::server::backend::{has_single_first_key, submit_script_eval};
use crate::server::cluster_cmd::dispatch_cluster_cmd;
use crate::server::locks::LockManager;
use crate::server::worker::StorageWorkerPool;
use crate::storage::{DataDB, StorageBatch, StoreView};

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
        if let Some(s) = slot {
            self.cluster
                .authorize_slot(s, !is_ro, asking, readonly_conn)?;
        }
        let _guard = if is_ro {
            None
        } else {
            Some(self.locks.lock_keys_write(keys).await)
        };
        self.execute_and_commit(slot, !is_ro, asking, readonly_conn, meta, args)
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
        if let Some(s) = slot {
            self.cluster
                .authorize_slot(s, true, asking, readonly_conn)?;
        }
        let _guard = self.locks.lock_keys_write(&key_refs).await;
        self.execute_and_commit(slot, true, asking, readonly_conn, meta, args)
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
        if let Some(s) = slot {
            self.cluster
                .authorize_slot(s, !read_only, asking, readonly_conn)?;
        }
        // 集群脚本按 Redis Cluster 规范仅访问 KEYS 声明的键, 用 Key 级写锁代替整 Slot 排他锁以释放并发度
        let _guard = if read_only {
            None
        } else {
            Some(self.locks.lock_keys_write(&key_refs).await)
        };
        if let Some(s) = slot
            && !(read_only && readonly_conn)
        {
            let gid = self.cluster.authorize_slot(s, false, asking, false)?;
            self.cluster
                .ensure_linearizable_read_for_slot(s, gid)
                .await?;
        }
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
            self.commit_batch(slot, asking, out.batch).await?;
        }
        Ok(out.value)
    }

    async fn execute_and_commit(
        &self,
        slot: Option<u16>,
        is_write: bool,
        asking: bool,
        readonly_conn: bool,
        meta: &'static CommandMeta,
        args: Vec<Bytes>,
    ) -> Result<RespValue> {
        let gid = if let Some(s) = slot {
            let g = self
                .cluster
                .authorize_slot(s, is_write, asking, readonly_conn)?;
            if is_write {
                if !self.cluster.ensure_write_leader_ready(s, g)? {
                    self.cluster.ensure_linearizable_read_for_slot(s, g).await?;
                }
            } else if !readonly_conn {
                self.cluster.ensure_linearizable_read_for_slot(s, g).await?;
            }
            Some((s, g))
        } else {
            None
        };
        let (resp, batch) = if meta.is_blocking_offload() {
            let db = Arc::clone(self.cluster.data_db());
            let engine = Arc::clone(&self.engine);
            self.io_pool
                .run(move || {
                    let snap = db.snapshot();
                    engine.execute_meta(&snap, meta, &args)
                })
                .await??
        } else {
            let snap = self.cluster.data_db().snapshot();
            self.engine.execute_meta(&snap, meta, &args)?
        };
        if !batch.is_empty() {
            match gid {
                Some((s, g)) => {
                    self.cluster
                        .propose_data_batch_for_slot(s, g, batch)
                        .await?
                }
                None => self.commit_unslotted_batch(batch).await?,
            }
        }
        Ok(resp)
    }

    async fn commit_batch(
        &self,
        slot: Option<u16>,
        asking: bool,
        batch: StorageBatch,
    ) -> Result<()> {
        if batch.is_empty() {
            return Ok(());
        }
        let Some(s) = slot.or_else(|| batch.ops().iter().find_map(|op| op.single_slot())) else {
            return self.commit_unslotted_batch(batch).await;
        };
        let gid = self.cluster.authorize_slot(s, true, asking, false)?;
        self.cluster
            .propose_data_batch_for_slot(s, gid, batch)
            .await
    }

    async fn commit_unslotted_batch(&self, batch: StorageBatch) -> Result<()> {
        let snap = self.cluster.route_snapshot();
        let mut per_group: BTreeMap<GroupId, StorageBatch> = BTreeMap::new();
        for op in batch.ops().iter().cloned() {
            if let Some(slot) = op.single_slot() {
                let gid = snap
                    .slot_entry(slot)
                    .map(|e| e.group_id)
                    .filter(|&g| g > 0)
                    .unwrap_or_else(|| data_group_id(0));
                per_group.entry(gid).or_default().push(op);
            } else {
                for idx in 0..self.cluster.data_group_count() {
                    let gid = data_group_id(idx);
                    per_group.entry(gid).or_default().push(op.clone());
                }
            }
        }
        for (gid, sub) in per_group {
            self.cluster.propose_data_batch(gid, sub).await?;
        }
        Ok(())
    }
}
