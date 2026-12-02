//! 集群模式执行后端 (`ClusterBackend`): `RouteSnapshot` 路由校验, `LeaseRead` 线性读与 `DataGroup` 共识写入.

use std::collections::BTreeMap;
use std::sync::Arc;

use bytes::Bytes;

use crate::cluster::{ClusterNode, GroupId, data_group_id};
use crate::common::{CommandMeta, Result};
use crate::engine::CommandEngine;
use crate::protocol::RespValue;
use crate::server::backend::{BoxFuture, ExecRoute, ExecutionBackend};
use crate::server::cluster_cmd::dispatch_cluster_cmd;
use crate::server::worker::StorageWorkerPool;
use crate::storage::{DataDB, StorageBatch, StoreView};

/// 集群模式执行后端: 对接 `ClusterNode` (`MetaRaft` + `DataGroup`) 与 `StorageWorkerPool`.
pub struct ClusterBackend {
    cluster: Arc<ClusterNode>,
    io_pool: Arc<StorageWorkerPool>,
}

impl ClusterBackend {
    pub fn new(cluster: Arc<ClusterNode>, io_pool: Arc<StorageWorkerPool>) -> Self {
        Self { cluster, io_pool }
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

impl ExecutionBackend for ClusterBackend {
    fn check_route(
        &self,
        slot: Option<u16>,
        is_write: bool,
        asking: bool,
        readonly_conn: bool,
    ) -> Result<()> {
        if let Some(s) = slot {
            self.cluster
                .authorize_slot(s, is_write, asking, readonly_conn)?;
        }
        Ok(())
    }

    fn prepare_read(
        &self,
        slot: Option<u16>,
        asking: bool,
        readonly_conn: bool,
    ) -> BoxFuture<'_, Result<()>> {
        Box::pin(async move {
            let Some(s) = slot else {
                return Ok(());
            };
            if readonly_conn {
                return Ok(());
            }
            let gid = self.cluster.authorize_slot(s, false, asking, false)?;
            self.cluster.ensure_linearizable_read_for_slot(s, gid).await
        })
    }

    fn read_snapshot(&self) -> Arc<dyn StoreView> {
        Arc::new(self.cluster.data_db().owned_snapshot())
    }

    fn execute_and_commit(
        &self,
        engine: Arc<CommandEngine>,
        route: ExecRoute,
        meta: &'static CommandMeta,
        args: Vec<Bytes>,
    ) -> BoxFuture<'_, Result<RespValue>> {
        Box::pin(async move {
            let gid = if let Some(s) = route.slot {
                let g = self.cluster.authorize_slot(
                    s,
                    route.is_write,
                    route.asking,
                    route.readonly_conn,
                )?;
                if route.is_write {
                    if !self.cluster.ensure_write_leader_ready(s, g)? {
                        self.cluster.ensure_linearizable_read_for_slot(s, g).await?;
                    }
                } else if !route.readonly_conn {
                    self.cluster.ensure_linearizable_read_for_slot(s, g).await?;
                }
                Some((s, g))
            } else {
                None
            };
            let db = Arc::clone(self.cluster.data_db());
            let (resp, batch) = self
                .io_pool
                .run(move || {
                    let snap = db.snapshot();
                    engine.execute_meta(&snap, meta, &args)
                })
                .await??;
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
        })
    }

    fn commit_batch(
        &self,
        slot: Option<u16>,
        asking: bool,
        batch: StorageBatch,
    ) -> BoxFuture<'_, Result<()>> {
        Box::pin(async move {
            if batch.is_empty() {
                return Ok(());
            }
            let Some(s) = slot.or_else(|| batch.ops().iter().find_map(|op| op.single_slot()))
            else {
                return self.commit_unslotted_batch(batch).await;
            };
            let gid = self.cluster.authorize_slot(s, true, asking, false)?;
            self.cluster
                .propose_data_batch_for_slot(s, gid, batch)
                .await
        })
    }

    fn publish_message(&self, channel: &[u8], payload: &[u8]) -> usize {
        self.cluster.publish_cluster_pubsub(channel, payload)
    }

    fn data_db(&self) -> &Arc<DataDB> {
        self.cluster.data_db()
    }

    fn is_cluster_enabled(&self) -> bool {
        true
    }

    fn handle_cluster_command<'a>(
        &'a self,
        args: &'a [Bytes],
        now_ms: u64,
    ) -> BoxFuture<'a, Result<RespValue>> {
        Box::pin(
            async move { dispatch_cluster_cmd(&self.cluster, &self.io_pool, args, now_ms).await },
        )
    }
}
