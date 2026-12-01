//! 集群模式执行后端 (`ClusterBackend`): `RouteSnapshot` 路由校验, `LeaseRead` 线性读与 `DataGroup` 共识写入.

use std::collections::BTreeMap;
use std::sync::Arc;

use bytes::Bytes;

use crate::cluster::{ClusterNode, GroupId, GroupRole, RouteSnapshot, SlotState, data_group_id};
use crate::common::{Error, Result};
use crate::engine::CommandEngine;
use crate::protocol::RespValue;
use crate::server::backend::{BoxFuture, ExecRoute, ExecutionBackend};
use crate::server::cluster_cmd::dispatch_cluster_cmd;
use crate::server::worker::StorageWorkerPool;
use crate::storage::{DataDB, StorageBatch, StorageOp, StoreView};

/// 集群模式执行后端: 对接 `ClusterNode` (`MetaRaft` + `DataGroup`) 与 `StorageWorkerPool`.
pub struct ClusterBackend {
    cluster: Arc<ClusterNode>,
    io_pool: Arc<StorageWorkerPool>,
}

impl ClusterBackend {
    pub fn new(cluster: Arc<ClusterNode>, io_pool: Arc<StorageWorkerPool>) -> Self {
        Self { cluster, io_pool }
    }

    fn resolve_group(
        &self,
        slot: u16,
        is_write: bool,
        asking: bool,
        readonly_conn: bool,
    ) -> Result<GroupId> {
        let snap = self.cluster.route_snapshot();
        if snap.version == 0 {
            return Err(Error::ClusterDown("cluster is initializing".into()));
        }
        let entry = snap
            .slot_entry(slot)
            .ok_or_else(|| Error::ClusterDown("slot out of range".into()))?;
        if entry.group_id == 0 {
            return Err(Error::ClusterDown("slot not assigned".into()));
        }
        let target_gid = resolve_slot_state(
            &self.cluster,
            &snap,
            slot,
            entry.group_id,
            entry.state,
            is_write,
            asking,
        )?;
        self.authorize_node(&snap, slot, target_gid, is_write, readonly_conn)
    }

    fn authorize_node(
        &self,
        snap: &RouteSnapshot,
        slot: u16,
        gid: GroupId,
        is_write: bool,
        readonly_conn: bool,
    ) -> Result<GroupId> {
        if self.cluster.group_role(gid) == GroupRole::Leader {
            return Ok(gid);
        }
        let local_id = self.cluster.node_id();
        let topo = snap
            .groups
            .get(&gid)
            .ok_or_else(|| Error::ClusterDown("data group missing".into()))?;
        if !is_write && readonly_conn && topo.members.contains(&local_id) {
            return Ok(gid);
        }
        let leader_id = self.cluster.group_current_leader(gid).or(topo.leader);
        if let Some(lid) = leader_id
            && lid != local_id
            && let Some(ep) = snap.nodes.get(&lid)
        {
            return Err(Error::Moved {
                slot,
                addr: ep.client_addr.clone(),
            });
        }
        Err(Error::TryAgain(format!(
            "group {gid} leader election in progress"
        )))
    }

    async fn commit_unslotted_batch(&self, batch: StorageBatch) -> Result<()> {
        let snap = self.cluster.route_snapshot();
        let mut per_group: BTreeMap<GroupId, StorageBatch> = BTreeMap::new();
        for op in batch.ops().iter().cloned() {
            if let Some(slot) = op_slot(&op) {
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
            self.resolve_group(s, is_write, asking, readonly_conn)?;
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
            let gid = self.resolve_group(s, false, asking, false)?;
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
        cmd: String,
        args: Vec<Bytes>,
    ) -> BoxFuture<'_, Result<RespValue>> {
        Box::pin(async move {
            let gid = if let Some(s) = route.slot {
                let g = self.resolve_group(s, route.is_write, route.asking, route.readonly_conn)?;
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
                    engine.execute(&snap, &cmd, &args)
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
            let Some(s) = slot.or_else(|| first_slot_in_batch(&batch)) else {
                return self.commit_unslotted_batch(batch).await;
            };
            let gid = self.resolve_group(s, true, asking, false)?;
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

    fn handle_cluster_command<'a>(&'a self, args: &'a [Bytes]) -> BoxFuture<'a, Result<RespValue>> {
        Box::pin(async move { dispatch_cluster_cmd(&self.cluster, &self.io_pool, args).await })
    }
}

fn resolve_slot_state(
    cluster: &ClusterNode,
    snap: &RouteSnapshot,
    slot: u16,
    group_id: GroupId,
    state: SlotState,
    is_write: bool,
    asking: bool,
) -> Result<GroupId> {
    match state {
        SlotState::Stable => Ok(group_id),
        SlotState::Migrating { target_group } => {
            if asking {
                if cluster.group_role(target_group) == GroupRole::Leader {
                    return Err(Error::TryAgain(format!("slot {slot} migrating")));
                }
                return Err(ask_err(snap, slot, target_group));
            }
            Ok(group_id)
        }
        SlotState::CuttingOver { target_group } => {
            if is_write {
                if asking && cluster.group_role(target_group) == GroupRole::Leader {
                    return Err(Error::TryAgain(format!("slot {slot} cutting over")));
                }
                return Err(ask_err(snap, slot, target_group));
            }
            Ok(group_id)
        }
        SlotState::Importing { .. } => {
            if !asking {
                return Err(moved_err(snap, slot, group_id));
            }
            Ok(group_id)
        }
    }
}

fn moved_err(snap: &RouteSnapshot, slot: u16, group_id: GroupId) -> Error {
    match snap.group_leader_endpoint(group_id) {
        Some(ep) => Error::Moved {
            slot,
            addr: ep.client_addr.clone(),
        },
        None => Error::TryAgain(format!("group {group_id} leader election in progress")),
    }
}

fn ask_err(snap: &RouteSnapshot, slot: u16, group_id: GroupId) -> Error {
    match snap.group_leader_endpoint(group_id) {
        Some(ep) => Error::Ask {
            slot,
            addr: ep.client_addr.clone(),
        },
        None => Error::TryAgain(format!("slot {slot} cutting over")),
    }
}

fn op_slot(op: &StorageOp) -> Option<u16> {
    match op {
        StorageOp::Put { key, .. } | StorageOp::Delete { key, .. } if key.len() >= 2 => {
            Some(u16::from_be_bytes([key[0], key[1]]))
        }
        _ => None,
    }
}

fn first_slot_in_batch(batch: &StorageBatch) -> Option<u16> {
    batch.ops().iter().find_map(op_slot)
}
