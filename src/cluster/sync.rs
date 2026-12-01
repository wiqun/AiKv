//! 集群后台 Leader 同步, `MetaRaft` 请求转发与 `MOVED`/`TRYAGAIN` 重定向映射.

use std::collections::BTreeMap;
use std::io::Cursor;
use std::sync::Arc;
use std::time::Duration;

use openraft::Snapshot;
use openraft::async_runtime::watch::WatchReceiver;
use openraft::error::{
    ClientWriteError, ForwardReason, ForwardToLeader, LinearizableReadError, RaftError,
};
use parking_lot::RwLock;
use rustc_hash::{FxHashMap, FxHashSet};
use tokio::sync::watch;

use crate::cluster::migration::MigrationManager;
use crate::cluster::node::ClusterRaft;
use crate::cluster::route::{MetaCommand, RouteSnapshot, RouteStore};
use crate::cluster::rpc::{ChannelKind, RpcClientPool, RpcRequest, RpcResponse};
use crate::cluster::types::{
    AppendReply, ClusterTypeConfig, GroupId, META_GROUP_ID, NodeEndpoint, NodeId, RaftPayload,
    RaftResponse, data_group_id,
};
use crate::common::{Error, Result};
use crate::pubsub::PubSubHub;

pub(crate) struct SyncCtx {
    pub(crate) node_id: NodeId,
    pub(crate) data_group_count: u16,
    pub(crate) auto_balance_leaders: bool,
    pub(crate) groups: Arc<FxHashMap<GroupId, ClusterRaft>>,
    pub(crate) route_store: RouteStore,
    pub(crate) rpc_pool: Arc<RpcClientPool>,
    pub(crate) initial_peers: Arc<RwLock<Vec<NodeEndpoint>>>,
}

pub(crate) async fn leader_sync_loop(ctx: SyncCtx, mut shutdown_rx: watch::Receiver<bool>) {
    let mut ticker = tokio::time::interval(Duration::from_millis(100));
    let mut balanced: FxHashSet<GroupId> = FxHashSet::default();
    loop {
        tokio::select! {
            _ = shutdown_rx.changed() => break,
            _ = ticker.tick() => sync_once(&ctx, &mut balanced).await,
        }
    }
}

async fn sync_once(ctx: &SyncCtx, balanced: &mut FxHashSet<GroupId>) {
    maybe_init_topology(ctx).await;
    sync_group_leaders(ctx).await;
    if ctx.auto_balance_leaders {
        maybe_balance_group_leaders(ctx, balanced).await;
    }
}

async fn maybe_init_topology(ctx: &SyncCtx) {
    let Some(meta_raft) = ctx.groups.get(&META_GROUP_ID) else {
        return;
    };
    let meta_leader = meta_raft.metrics().borrow_watched().current_leader;
    if ctx.route_store.load().version != 0 || meta_leader != Some(ctx.node_id) {
        return;
    }
    let peers = ctx.initial_peers.read().clone();
    if peers.is_empty() {
        return;
    }
    let nodes: BTreeMap<NodeId, NodeEndpoint> =
        peers.into_iter().map(|ep| (ep.node_id, ep)).collect();
    let mut init = RouteSnapshot::new_uniform(nodes, ctx.data_group_count);
    for g in init.groups.values_mut() {
        g.leader = None;
    }
    let _ = propose_meta_via_leader(
        ctx.node_id,
        &ctx.groups,
        &ctx.route_store,
        &ctx.rpc_pool,
        MetaCommand::InitTopology(init),
    )
    .await;
}

async fn sync_group_leaders(ctx: &SyncCtx) {
    let snap = ctx.route_store.load();
    if snap.version == 0 {
        return;
    }
    for idx in 0..ctx.data_group_count {
        let gid = data_group_id(idx);
        let Some(raft) = ctx.groups.get(&gid) else {
            continue;
        };
        if raft.metrics().borrow_watched().state != openraft::ServerState::Leader {
            continue;
        }
        if snap.groups.get(&gid).and_then(|g| g.leader) == Some(ctx.node_id) {
            continue;
        }
        let _ = propose_meta_via_leader(
            ctx.node_id,
            &ctx.groups,
            &ctx.route_store,
            &ctx.rpc_pool,
            MetaCommand::UpdateGroupLeader {
                group_id: gid,
                leader: Some(ctx.node_id),
            },
        )
        .await;
    }
}

async fn maybe_balance_group_leaders(ctx: &SyncCtx, balanced: &mut FxHashSet<GroupId>) {
    let snap = ctx.route_store.load();
    if snap.version == 0 || snap.nodes.len() <= 1 {
        return;
    }
    let node_ids: Vec<NodeId> = snap.nodes.keys().copied().collect();
    for idx in 0..ctx.data_group_count {
        let gid = data_group_id(idx);
        if balanced.contains(&gid) {
            continue;
        }
        let Some(raft) = ctx.groups.get(&gid) else {
            continue;
        };
        let m = raft.metrics().borrow_watched().clone();
        if m.state != openraft::ServerState::Leader || m.last_applied.is_none() {
            continue;
        }
        let target = node_ids[(idx as usize) % node_ids.len()];
        balanced.insert(gid);
        if target != ctx.node_id
            && snap
                .groups
                .get(&gid)
                .is_some_and(|g| g.members.contains(&target))
        {
            let _ = raft.trigger().transfer_leader(target).await;
        }
    }
}

pub(crate) async fn propose_meta_via_leader(
    node_id: NodeId,
    groups: &FxHashMap<GroupId, ClusterRaft>,
    route_store: &RouteStore,
    rpc_pool: &RpcClientPool,
    cmd: MetaCommand,
) -> Result<u64> {
    let meta_raft = groups
        .get(&META_GROUP_ID)
        .ok_or_else(|| Error::Cluster("MetaRaft missing".into()))?;
    match meta_raft.client_write(RaftPayload::Meta(cmd.clone())).await {
        Ok(res) => match res.data {
            RaftResponse::TopologyVersion(v) => Ok(v),
            RaftResponse::Ok => Ok(route_store.load().version),
        },
        Err(RaftError::APIError(ClientWriteError::ForwardToLeader(fwd))) => {
            if fwd.reason != ForwardReason::NotLeader {
                return Err(Error::TryAgain(
                    "MetaRaft leadership transfer in progress".into(),
                ));
            }
            let Some(leader_id) = fwd.leader_id.filter(|&id| id != node_id) else {
                return Err(Error::TryAgain(
                    "MetaRaft leader election in progress".into(),
                ));
            };
            match rpc_pool
                .call(
                    leader_id,
                    ChannelKind::Replication,
                    &RpcRequest::ProposeMeta(cmd),
                )
                .await?
            {
                RpcResponse::ProposeMeta(Ok(v)) => Ok(v),
                RpcResponse::ProposeMeta(Err(msg)) => Err(Error::Cluster(msg)),
                RpcResponse::Err(msg) => Err(Error::Cluster(msg)),
                _ => Err(Error::Cluster("unexpected ProposeMeta RPC response".into())),
            }
        }
        Err(err) => Err(Error::Cluster(err.to_string())),
    }
}

pub(crate) fn map_raft_write_err_for_slot(
    route_store: &RouteStore,
    local_node: NodeId,
    slot: u16,
    err: RaftError<ClusterTypeConfig, ClientWriteError<ClusterTypeConfig>>,
) -> Error {
    if let RaftError::APIError(ClientWriteError::ForwardToLeader(fwd)) = err {
        return forward_to_slot_err(route_store, local_node, slot, &fwd);
    }
    Error::Cluster(err.to_string())
}

pub(crate) fn map_raft_read_err_for_slot(
    route_store: &RouteStore,
    local_node: NodeId,
    slot: u16,
    err: RaftError<ClusterTypeConfig, LinearizableReadError<ClusterTypeConfig>>,
) -> Error {
    match err {
        RaftError::APIError(LinearizableReadError::ForwardToLeader(fwd)) => {
            forward_to_slot_err(route_store, local_node, slot, &fwd)
        }
        RaftError::APIError(LinearizableReadError::QuorumNotEnough(e)) => {
            Error::TryAgain(format!("slot {slot} quorum not ready: {e}"))
        }
        other => Error::Cluster(other.to_string()),
    }
}

fn forward_to_slot_err(
    route_store: &RouteStore,
    local_node: NodeId,
    slot: u16,
    fwd: &ForwardToLeader<ClusterTypeConfig>,
) -> Error {
    match fwd.reason {
        ForwardReason::LeadershipTransfer => {
            Error::TryAgain(format!("slot {slot} leadership transfer in progress"))
        }
        ForwardReason::LeaseExpired => Error::TryAgain(format!("slot {slot} leader lease expired")),
        ForwardReason::NotLeader => route_store.load().moved_or_tryagain(
            local_node,
            slot,
            fwd.leader_id,
            "group leader election in progress",
        ),
    }
}

async fn dispatch_append_batch(
    groups: &FxHashMap<GroupId, ClusterRaft>,
    items: Vec<(
        GroupId,
        openraft::raft::AppendEntriesRequest<ClusterTypeConfig>,
    )>,
) -> RpcResponse {
    let futs = items.into_iter().map(|(gid, rpc)| {
        let raft = groups.get(&gid).cloned();
        async move {
            match raft {
                Some(r) => r
                    .append_entries(rpc)
                    .await
                    .map(AppendReply::from)
                    .map_err(|e| e.to_string()),
                None => Err(format!("unknown group {gid}")),
            }
        }
    });
    RpcResponse::AppendBatch(futures_util::future::join_all(futs).await)
}

async fn dispatch_snapshot(
    groups: &FxHashMap<GroupId, ClusterRaft>,
    group_id: GroupId,
    vote: openraft::type_config::alias::VoteOf<ClusterTypeConfig>,
    meta: openraft::type_config::alias::SnapshotMetaOf<ClusterTypeConfig>,
    data: Vec<u8>,
) -> RpcResponse {
    let Some(r) = groups.get(&group_id) else {
        return RpcResponse::Err(format!("unknown group {group_id}"));
    };
    let snap = Snapshot {
        meta,
        snapshot: Cursor::new(data),
    };
    RpcResponse::InstallFullSnapshot(
        r.install_full_snapshot(vote, snap)
            .await
            .map_err(|e| e.to_string()),
    )
}

async fn dispatch_propose_meta(
    groups: &FxHashMap<GroupId, ClusterRaft>,
    route_store: &RouteStore,
    cmd: MetaCommand,
) -> RpcResponse {
    let Some(meta_raft) = groups.get(&META_GROUP_ID) else {
        return RpcResponse::Err("MetaRaft missing".into());
    };
    let out = meta_raft
        .client_write(RaftPayload::Meta(cmd))
        .await
        .map(|res| match res.data {
            RaftResponse::TopologyVersion(v) => v,
            RaftResponse::Ok => route_store.load().version,
        })
        .map_err(|e| e.to_string());
    RpcResponse::ProposeMeta(out)
}

pub(crate) async fn dispatch_rpc(
    groups: &FxHashMap<GroupId, ClusterRaft>,
    pubsub: &PubSubHub,
    route_store: &RouteStore,
    migration: &MigrationManager,
    req: RpcRequest,
) -> RpcResponse {
    match req {
        RpcRequest::AppendEntries { group_id, rpc } => match groups.get(&group_id) {
            Some(r) => RpcResponse::AppendEntries(
                r.append_entries(rpc)
                    .await
                    .map(AppendReply::from)
                    .map_err(|e| e.to_string()),
            ),
            None => RpcResponse::Err(format!("unknown group {group_id}")),
        },
        RpcRequest::AppendBatch { items } => dispatch_append_batch(groups, items).await,
        RpcRequest::Vote { group_id, rpc } => match groups.get(&group_id) {
            Some(r) => RpcResponse::Vote(r.vote(rpc).await.map_err(|e| e.to_string())),
            None => RpcResponse::Err(format!("unknown group {group_id}")),
        },
        RpcRequest::PreVote { group_id, rpc } => match groups.get(&group_id) {
            Some(r) => RpcResponse::Vote(r.pre_vote(rpc).await.map_err(|e| e.to_string())),
            None => RpcResponse::Err(format!("unknown group {group_id}")),
        },
        RpcRequest::InstallFullSnapshot {
            group_id,
            vote,
            meta,
            data,
        } => dispatch_snapshot(groups, group_id, vote, meta, data).await,
        RpcRequest::TransferLeader { group_id, req } => match groups.get(&group_id) {
            Some(r) => RpcResponse::TransferLeader(
                r.handle_transfer_leader(req)
                    .await
                    .map_err(|e| e.to_string()),
            ),
            None => RpcResponse::Err(format!("unknown group {group_id}")),
        },
        RpcRequest::PubSubBroadcast { channel, payload } => {
            RpcResponse::PubSubAck(pubsub.publish(&channel, &payload))
        }
        RpcRequest::ProposeMeta(cmd) => dispatch_propose_meta(groups, route_store, cmd).await,
        other => dispatch_migration_rpc(migration, other).await,
    }
}

async fn dispatch_migration_rpc(migration: &MigrationManager, req: RpcRequest) -> RpcResponse {
    match req {
        RpcRequest::ExportSlotRange {
            group_id,
            slot_start,
            slot_end,
            min_route_version,
        } => RpcResponse::ExportSlotRange(
            migration
                .handle_export_slot_range(group_id, slot_start, slot_end, min_route_version)
                .await
                .map_err(|e| e.to_string()),
        ),
        RpcRequest::InstallMigratedSlot {
            group_id,
            migration_version,
            sst,
        } => RpcResponse::InstallMigratedSlot(
            migration
                .handle_install_migrated_slot(group_id, migration_version, sst)
                .await
                .map_err(|e| e.to_string()),
        ),
        RpcRequest::CleanupMigratedSlot {
            group_id,
            slot_start,
            slot_end,
            target_group,
            migration_version,
        } => RpcResponse::CleanupMigratedSlot(
            migration
                .handle_cleanup_migrated_slot(
                    group_id,
                    slot_start,
                    slot_end,
                    target_group,
                    migration_version,
                )
                .await
                .map_err(|e| e.to_string()),
        ),
        _ => RpcResponse::Err("unexpected non-migration RPC".into()),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use openraft::errors::QuorumNotEnough;

    use super::*;

    #[test]
    fn map_raft_read_err_maps_quorum_not_enough_to_try_again() {
        let store = RouteStore::new(RouteSnapshot::new_empty());
        let err = RaftError::APIError(LinearizableReadError::QuorumNotEnough(QuorumNotEnough {
            cluster: "[{1, 2, 3}]".into(),
            got: BTreeSet::from([2]),
        }));
        let mapped = map_raft_read_err_for_slot(&store, 2, 42, err);
        assert!(matches!(mapped, Error::TryAgain(_)));
    }

    #[test]
    fn map_raft_forward_reason_distinguishes_transfer_and_not_leader() {
        let mut nodes = BTreeMap::new();
        for id in 1..=2 {
            nodes.insert(
                id,
                NodeEndpoint {
                    node_id: id,
                    client_addr: format!("127.0.0.1:{}", 7000 + id),
                    raft_addr: format!("127.0.0.1:{}", 17000 + id),
                },
            );
        }
        let store = RouteStore::new(RouteSnapshot::new_uniform(nodes, 1));

        let transfer_fwd = ForwardToLeader {
            leader_id: Some(2),
            leader_node: None,
            reason: ForwardReason::LeadershipTransfer,
        };
        assert!(matches!(
            map_raft_write_err_for_slot(
                &store,
                1,
                42,
                RaftError::APIError(ClientWriteError::ForwardToLeader(transfer_fwd.clone())),
            ),
            Error::TryAgain(_)
        ));
        assert!(matches!(
            map_raft_read_err_for_slot(
                &store,
                1,
                42,
                RaftError::APIError(LinearizableReadError::ForwardToLeader(transfer_fwd)),
            ),
            Error::TryAgain(_)
        ));

        let lease_fwd = ForwardToLeader {
            leader_id: Some(2),
            leader_node: None,
            reason: ForwardReason::LeaseExpired,
        };
        assert!(matches!(
            map_raft_read_err_for_slot(
                &store,
                1,
                42,
                RaftError::APIError(LinearizableReadError::ForwardToLeader(lease_fwd)),
            ),
            Error::TryAgain(_)
        ));

        let not_leader_fwd = ForwardToLeader {
            leader_id: Some(2),
            leader_node: None,
            reason: ForwardReason::NotLeader,
        };
        assert!(matches!(
            map_raft_write_err_for_slot(
                &store,
                1,
                42,
                RaftError::APIError(ClientWriteError::ForwardToLeader(not_leader_fwd)),
            ),
            Error::Moved { slot: 42, ref addr } if addr == "127.0.0.1:7002"
        ));
    }
}
