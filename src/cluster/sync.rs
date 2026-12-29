//! 集群后台 Leader 同步, 初始拓扑收敛与 `MetaRaft` 请求转发.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::RwLock;
use rustc_hash::FxHashMap;
use tokio::sync::watch;
use tokio::task::JoinHandle;

use crate::cluster::control::ClusterControl;
use crate::cluster::group_registry::GroupRegistry;
use crate::cluster::migration::MigrationManager;
use crate::cluster::reconciler::reconcile_loop;
use crate::cluster::route::{MetaCommand, RouteSnapshot, SlotState};
use crate::cluster::rpc::RpcServer;
use crate::cluster::rpc_router::{RpcRouterCtx, build_rpc_router};
use crate::cluster::snapshot_transfer::SnapshotReceiver;
use crate::cluster::types::{META_GROUP_ID, NodeEndpoint, NodeId, data_group_id};
use crate::common::{ClusterConfig, Result};
use crate::pubsub::PubSubHub;
use crate::storage::DataDB;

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
    pub(crate) control: ClusterControl,
    pub(crate) data_group_count: u16,
    pub(crate) replication_factor: u16,
    pub(crate) witness_replicas: u16,
    pub(crate) auto_balance_leaders: bool,
    pub(crate) initial_peers: Arc<RwLock<Vec<NodeEndpoint>>>,
}

impl SyncCtx {
    #[cfg(test)]
    pub(crate) fn new(
        control: ClusterControl,
        data_group_count: u16,
        replication_factor: u16,
        auto_balance_leaders: bool,
        initial_peers: &Arc<RwLock<Vec<NodeEndpoint>>>,
    ) -> Self {
        Self::with_witness(
            control,
            data_group_count,
            replication_factor,
            0,
            auto_balance_leaders,
            initial_peers,
        )
    }

    pub(crate) fn with_witness(
        control: ClusterControl,
        data_group_count: u16,
        replication_factor: u16,
        witness_replicas: u16,
        auto_balance_leaders: bool,
        initial_peers: &Arc<RwLock<Vec<NodeEndpoint>>>,
    ) -> Self {
        Self {
            control,
            data_group_count,
            replication_factor,
            witness_replicas,
            auto_balance_leaders,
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
    ctx.control.rpc_pool().evict_stale_peers();
    maybe_init_topology(ctx).await;
    sync_group_leaders(ctx).await;
    if ctx.auto_balance_leaders {
        balance_leaders_step(ctx, balance_state).await;
    }
}

async fn maybe_init_topology(ctx: &SyncCtx) {
    let Some(meta_raft) = ctx.control.registry().get(META_GROUP_ID) else {
        return;
    };
    let meta_leader = meta_raft.current_leader();
    if ctx.control.route_store().load().version != 0 || meta_leader != Some(ctx.control.node_id()) {
        return;
    }
    let peers = ctx.initial_peers.read().clone();
    if peers.is_empty() {
        return;
    }
    let init = RouteSnapshot::from_peers_uniform_with_rf_and_witness(
        &peers,
        ctx.data_group_count,
        ctx.replication_factor,
        ctx.witness_replicas,
        true,
    );
    let _ = ctx
        .control
        .propose_meta(MetaCommand::InitTopology(init))
        .await;
}

async fn sync_group_leaders(ctx: &SyncCtx) {
    let snap = ctx.control.route_store().load();
    if snap.version == 0 {
        return;
    }
    let node_id = ctx.control.node_id();
    for idx in 0..ctx.data_group_count {
        let gid = data_group_id(idx);
        let Some(raft) = ctx.control.registry().get(gid) else {
            continue;
        };
        if !raft.is_leader() {
            continue;
        }
        // Log-Only Witness 不得长期担任 DataGroup Leader: 优先禅让给已追平的存活 DataReplica.
        if let Some(topo) = snap.groups.get(&gid)
            && topo.is_witness(node_id)
        {
            let m = raft.metrics_snapshot();
            let target = topo
                .data_replicas()
                .find(|&peer| {
                    m.replication
                        .as_ref()
                        .and_then(|rep| rep.get(&peer))
                        .is_some_and(|idx| *idx >= m.last_log_index)
                })
                .or_else(|| topo.data_replicas().next());
            if let Some(data_peer) = target {
                let _ = raft.transfer_leader(data_peer).await;
            }
            continue;
        }
        if snap.groups.get(&gid).and_then(|g| g.leader) == Some(node_id) {
            continue;
        }
        let _ = ctx
            .control
            .propose_meta(MetaCommand::UpdateGroupLeader {
                group_id: gid,
                leader: Some(node_id),
            })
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
        let Some(raft) = ctx.control.registry().get(gid) else {
            continue;
        };
        let m = raft.metrics_snapshot();
        if m.role != crate::cluster::types::GroupRole::Leader || m.last_applied_index.is_none() {
            continue;
        }
        if !snap.groups.get(&gid).is_some_and(|g| {
            g.members.contains(&min_node) && !g.is_witness(min_node) && g.pending_change.is_none()
        }) {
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
            .is_some_and(|rep_idx| *rep_idx >= m.last_log_index);
        if !caught_up {
            continue;
        }
        if raft.transfer_leader(min_node).await.is_ok() {
            return true;
        }
    }
    false
}

pub(crate) async fn balance_leaders_step(ctx: &SyncCtx, state: &mut BalanceState) {
    let snap = ctx.control.route_store().load();
    if snap.version == 0
        || snap.nodes.len() <= 1
        || snap.groups.values().any(|g| g.leader.is_none())
    {
        return;
    }
    let now = Instant::now();
    let counts = count_group_leaders(&snap);
    let my_count = counts.get(&ctx.control.node_id()).copied().unwrap_or(0);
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
    if min_node == ctx.control.node_id() || my_count < max_count {
        return;
    }
    if transfer_one_group(ctx, &snap, min_node).await {
        state.last_transfer = Some(now);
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
                            let _ = raft.heartbeat().await;
                        }
                    } => {}
                }
            }
        }
    }
}

pub(crate) struct NodeRuntime {
    pub(crate) rpc_server: RpcServer,
    pub(crate) shutdown_tx: watch::Sender<bool>,
    pub(crate) heartbeat_task: JoinHandle<()>,
    pub(crate) leader_sync_task: JoinHandle<()>,
    pub(crate) reconcile_task: JoinHandle<()>,
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn start_node_services(
    cfg: &ClusterConfig,
    raft_bind_addr: &str,
    data_db: &Arc<DataDB>,
    snap_dir: PathBuf,
    snap_receiver: &Arc<SnapshotReceiver>,
    control: &ClusterControl,
    initial_peers: &Arc<RwLock<Vec<NodeEndpoint>>>,
    pubsub: &Arc<PubSubHub>,
    shutdown_tx: watch::Sender<bool>,
    shutdown_rx: watch::Receiver<bool>,
) -> Result<(Arc<MigrationManager>, NodeRuntime)> {
    let migration = Arc::new(MigrationManager::new(
        control.clone(),
        Arc::clone(data_db),
        snap_dir,
        Arc::clone(snap_receiver),
    ));
    let sync_ctx = SyncCtx::with_witness(
        control.clone(),
        cfg.data_group_count,
        cfg.replication_factor,
        cfg.witness_replicas,
        cfg.auto_balance_leaders,
        initial_peers,
    );
    let rt = start_runtime(
        raft_bind_addr,
        cfg.heartbeat_interval_ms,
        cfg.meta_voter_cap,
        sync_ctx,
        pubsub,
        &migration,
        snap_receiver,
        shutdown_tx,
        shutdown_rx,
    )
    .await?;
    Ok((migration, rt))
}

#[allow(clippy::too_many_arguments)]
async fn start_runtime(
    raft_bind_addr: &str,
    heartbeat_interval_ms: u64,
    meta_voter_cap: u16,
    sync_ctx: SyncCtx,
    pubsub: &Arc<PubSubHub>,
    migration: &Arc<MigrationManager>,
    snap_receiver: &Arc<SnapshotReceiver>,
    shutdown_tx: watch::Sender<bool>,
    shutdown_rx: watch::Receiver<bool>,
) -> Result<NodeRuntime> {
    let control = sync_ctx.control.clone();
    let handler = build_rpc_router(RpcRouterCtx {
        control: control.clone(),
        meta_voter_cap,
        pubsub: Arc::clone(pubsub),
        migration: Arc::clone(migration),
        snap_receiver: Arc::clone(snap_receiver),
    });
    let rpc_server = RpcServer::start(raft_bind_addr, handler).await?;
    let heartbeat_task = tokio::spawn(heartbeat_loop(
        Arc::clone(control.registry()),
        Duration::from_millis(heartbeat_interval_ms),
        shutdown_rx.clone(),
    ));
    let reconcile_task = tokio::spawn(reconcile_loop(control, shutdown_rx.clone()));
    let leader_sync_task = tokio::spawn(leader_sync_loop(sync_ctx, shutdown_rx));
    Ok(NodeRuntime {
        rpc_server,
        shutdown_tx,
        heartbeat_task,
        leader_sync_task,
        reconcile_task,
    })
}
