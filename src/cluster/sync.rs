//! 集群后台 Leader 同步, `MetaRaft` 请求转发与 `MOVED`/`TRYAGAIN` 重定向映射.

use std::collections::BTreeMap;
use std::io::Cursor;
use std::sync::Arc;
use std::time::Duration;

use openraft::Snapshot;
use openraft::async_runtime::watch::WatchReceiver;
use openraft::error::{ClientWriteError, LinearizableReadError, RaftError};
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
    slot: u16,
    err: RaftError<ClusterTypeConfig, ClientWriteError<ClusterTypeConfig>>,
) -> Error {
    if let RaftError::APIError(ClientWriteError::ForwardToLeader(fwd)) = err {
        return forward_to_slot_err(route_store, slot, fwd.leader_id);
    }
    Error::Cluster(err.to_string())
}

pub(crate) fn map_raft_read_err_for_slot(
    route_store: &RouteStore,
    slot: u16,
    err: RaftError<ClusterTypeConfig, LinearizableReadError<ClusterTypeConfig>>,
) -> Error {
    if let RaftError::APIError(LinearizableReadError::ForwardToLeader(fwd)) = err {
        return forward_to_slot_err(route_store, slot, fwd.leader_id);
    }
    Error::Cluster(err.to_string())
}

fn forward_to_slot_err(route_store: &RouteStore, slot: u16, leader_id: Option<NodeId>) -> Error {
    let snap = route_store.load();
    if let Some(lid) = leader_id
        && let Some(ep) = snap.nodes.get(&lid)
    {
        return Error::Moved {
            slot,
            addr: ep.client_addr.clone(),
        };
    }
    Error::TryAgain("group leader election in progress".into())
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
    let req = match migration.dispatch_rpc(req).await {
        Ok(resp) => return resp,
        Err(remaining) => *remaining,
    };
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
        RpcRequest::ExportSlotRange { .. }
        | RpcRequest::InstallMigratedSlot { .. }
        | RpcRequest::CleanupMigratedSlot { .. } => {
            RpcResponse::Err("unhandled migration RPC".into())
        }
    }
}
