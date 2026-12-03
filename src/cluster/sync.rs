//! 集群后台 Leader 同步, 初始拓扑收敛与 `MetaRaft` 请求转发.

use std::sync::Arc;
use std::time::Duration;

use openraft::async_runtime::watch::WatchReceiver;
use openraft::error::{ClientWriteError, ForwardReason, RaftError};
use parking_lot::RwLock;
use rustc_hash::{FxHashMap, FxHashSet};
use tokio::sync::watch;

use crate::cluster::node::ClusterRaft;
use crate::cluster::route::{MetaCommand, RouteSnapshot, RouteStore};
use crate::cluster::rpc::{ChannelKind, RpcClientPool, RpcRequest, RpcResponse};
use crate::cluster::types::{
    GroupId, META_GROUP_ID, NodeEndpoint, NodeId, RaftPayload, RaftResponse, data_group_id,
};
use crate::common::{Error, Result};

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
    let init = RouteSnapshot::from_peers_uniform(&peers, ctx.data_group_count, true);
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
