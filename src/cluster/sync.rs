//! 集群后台 Leader 同步, 初始拓扑收敛与 `MetaRaft` 请求转发.

use std::sync::Arc;
use std::time::{Duration, Instant};

use openraft::async_runtime::watch::WatchReceiver;
use openraft::error::{ClientWriteError, ForwardReason, RaftError};
use parking_lot::RwLock;
use rustc_hash::FxHashMap;
use tokio::sync::watch;

use crate::cluster::group_registry::GroupRegistry;
use crate::cluster::route::{MetaCommand, RouteSnapshot, RouteStore, SlotState};
use crate::cluster::rpc::{ChannelKind, RpcClientPool, RpcRequest, RpcResponse};
use crate::cluster::types::{
    META_GROUP_ID, NodeEndpoint, NodeId, RaftPayload, RaftResponse, data_group_id,
};
use crate::common::{Error, Result};

const BALANCE_CHECK_INTERVAL: Duration = Duration::from_secs(10);
const BALANCE_COOLDOWN: Duration = Duration::from_secs(30);
const INITIAL_BALANCE_INTERVAL: Duration = Duration::from_millis(200);

pub(crate) struct BalanceState {
    last_check: Instant,
    last_transfer: Option<Instant>,
    check_interval: Duration,
    cooldown: Duration,
    initial_converged: bool,
}

impl BalanceState {
    pub(crate) fn new(check_interval: Duration, cooldown: Duration) -> Self {
        Self {
            last_check: Instant::now() - check_interval,
            last_transfer: None,
            check_interval,
            cooldown,
            initial_converged: false,
        }
    }

    #[cfg(test)]
    pub(crate) fn is_initial_converged(&self) -> bool {
        self.initial_converged
    }
}

pub(crate) struct SyncCtx {
    pub(crate) node_id: NodeId,
    pub(crate) data_group_count: u16,
    pub(crate) auto_balance_leaders: bool,
    pub(crate) registry: Arc<GroupRegistry>,
    pub(crate) route_store: RouteStore,
    pub(crate) rpc_pool: Arc<RpcClientPool>,
    pub(crate) initial_peers: Arc<RwLock<Vec<NodeEndpoint>>>,
}

impl SyncCtx {
    pub(crate) fn new(
        node_id: NodeId,
        data_group_count: u16,
        auto_balance_leaders: bool,
        registry: &Arc<GroupRegistry>,
        route_store: &RouteStore,
        rpc_pool: &Arc<RpcClientPool>,
        initial_peers: &Arc<RwLock<Vec<NodeEndpoint>>>,
    ) -> Self {
        Self {
            node_id,
            data_group_count,
            auto_balance_leaders,
            registry: Arc::clone(registry),
            route_store: route_store.clone(),
            rpc_pool: Arc::clone(rpc_pool),
            initial_peers: Arc::clone(initial_peers),
        }
    }
}

pub(crate) async fn leader_sync_loop(ctx: SyncCtx, mut shutdown_rx: watch::Receiver<bool>) {
    let mut ticker = tokio::time::interval(Duration::from_millis(100));
    let mut balance_state = BalanceState::new(BALANCE_CHECK_INTERVAL, BALANCE_COOLDOWN);
    loop {
        tokio::select! {
            _ = shutdown_rx.changed() => break,
            _ = ticker.tick() => {
                tokio::select! {
                    _ = shutdown_rx.changed() => break,
                    _ = sync_once(&ctx, &mut balance_state) => {}
                }
            }
        }
    }
}

async fn sync_once(ctx: &SyncCtx, balance_state: &mut BalanceState) {
    ctx.rpc_pool.evict_stale_peers();
    maybe_init_topology(ctx).await;
    sync_group_leaders(ctx).await;
    if ctx.auto_balance_leaders {
        balance_leaders_step(ctx, balance_state).await;
    }
}

async fn maybe_init_topology(ctx: &SyncCtx) {
    let Some(meta_raft) = ctx.registry.get(META_GROUP_ID) else {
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
        &ctx.registry,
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
        let Some(raft) = ctx.registry.get(gid) else {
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
            &ctx.registry,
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

fn count_group_leaders(snap: &RouteSnapshot) -> FxHashMap<NodeId, usize> {
    let mut counts: FxHashMap<NodeId, usize> = snap.nodes.keys().map(|&id| (id, 0usize)).collect();
    for g in snap.groups.values() {
        if let Some(lid) = g.leader
            && let Some(c) = counts.get_mut(&lid)
        {
            *c += 1;
        }
    }
    counts
}

async fn transfer_one_group(ctx: &SyncCtx, snap: &RouteSnapshot, min_node: NodeId) -> bool {
    for idx in 0..ctx.data_group_count {
        let gid = data_group_id(idx);
        let Some(raft) = ctx.registry.get(gid) else {
            continue;
        };
        let m = raft.metrics().borrow_watched().clone();
        if m.state != openraft::ServerState::Leader || m.last_applied.is_none() {
            continue;
        }
        if !snap
            .groups
            .get(&gid)
            .is_some_and(|g| g.members.contains(&min_node) && g.pending_change.is_none())
        {
            continue;
        }
        if snap
            .slots
            .iter()
            .any(|s| s.group_id == gid && s.state != SlotState::Stable)
        {
            continue;
        }
        let caught_up = m
            .replication
            .as_ref()
            .and_then(|rep| rep.get(&min_node))
            .is_some_and(|rep_id| rep_id.map(|id| id.index()) >= m.last_log_index);
        if !caught_up {
            continue;
        }
        if raft.trigger().transfer_leader(min_node).await.is_ok() {
            return true;
        }
    }
    false
}

pub(crate) async fn balance_leaders_step(ctx: &SyncCtx, state: &mut BalanceState) {
    let snap = ctx.route_store.load();
    if snap.version == 0
        || snap.nodes.len() <= 1
        || snap.groups.values().any(|g| g.leader.is_none())
    {
        return;
    }
    let now = Instant::now();
    let counts = count_group_leaders(&snap);
    let my_count = counts.get(&ctx.node_id).copied().unwrap_or(0);
    let max_count = counts.values().copied().max().unwrap_or(0);
    let Some((&min_node, &min_count)) = counts.iter().min_by_key(|&(&nid, &c)| (c, nid)) else {
        return;
    };
    if max_count.saturating_sub(min_count) < 2 {
        if !state.initial_converged {
            state.initial_converged = true;
            state.last_check = now;
        }
        return;
    }
    let (interval, cooldown) = if state.initial_converged {
        (state.check_interval, state.cooldown)
    } else {
        (
            state.check_interval.min(INITIAL_BALANCE_INTERVAL),
            state.cooldown.min(INITIAL_BALANCE_INTERVAL),
        )
    };
    if now.duration_since(state.last_check) < interval {
        return;
    }
    state.last_check = now;
    if let Some(last_t) = state.last_transfer
        && now.duration_since(last_t) < cooldown
    {
        return;
    }
    if min_node == ctx.node_id || my_count < max_count {
        return;
    }
    if transfer_one_group(ctx, &snap, min_node).await {
        state.last_transfer = Some(now);
    }
}

pub(crate) async fn propose_meta_via_leader(
    node_id: NodeId,
    registry: &GroupRegistry,
    route_store: &RouteStore,
    rpc_pool: &RpcClientPool,
    cmd: MetaCommand,
) -> Result<u64> {
    let meta_raft = registry
        .get(META_GROUP_ID)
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

pub(crate) async fn heartbeat_loop(
    registry: Arc<GroupRegistry>,
    interval: Duration,
    mut shutdown_rx: watch::Receiver<bool>,
) {
    let mut ticker = tokio::time::interval(interval);
    loop {
        tokio::select! {
            _ = shutdown_rx.changed() => break,
            _ = ticker.tick() => {
                let rafts: Vec<_> = registry.snapshot().values().cloned().collect();
                tokio::select! {
                    _ = shutdown_rx.changed() => break,
                    _ = async {
                        for raft in &rafts {
                            let _ = raft.trigger().heartbeat().await;
                        }
                    } => {}
                }
            }
        }
    }
}
