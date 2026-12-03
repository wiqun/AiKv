//! 集群节点编排器 (`ClusterNode`): 管理 `MetaRaft`, `DataGroup`, 心跳聚合与跨节点 `Pub/Sub`.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use openraft::async_runtime::watch::WatchReceiver;
use openraft::vote::RaftLeaderId;
use openraft::{
    BasicNode, Config, LinearizerOption, ServerState as RaftServerState, SnapshotPolicy,
};
use parking_lot::RwLock as SyncRwLock;
use rustc_hash::FxHashMap;
use tokio::sync::{Mutex as AsyncMutex, watch};
use tokio::task::JoinHandle;

use crate::cluster::append_worker::AppendWorkerPool;
use crate::cluster::batcher::AppendBatcher;
use crate::cluster::data_sm::{DataStateMachine, GroupStateMachine};
use crate::cluster::meta_sm::MetaStateMachine;
use crate::cluster::migration::{
    MigrationManager, MigrationStatus, MigrationSummary, SlotOwnerFence,
};
use crate::cluster::network::GroupNetworkFactory;
use crate::cluster::raft_log_db::RaftLogDB;
use crate::cluster::route::{
    MetaCommand, RouteSnapshot, RouteStore, SlotAccess, SlotState, map_raft_read_err_for_slot,
    map_raft_write_err_for_slot,
};
use crate::cluster::rpc::{ChannelKind, RpcClientPool, RpcRequest, RpcServer};
use crate::cluster::rpc_router::build_rpc_router;
use crate::cluster::snapshot_transfer::SnapshotReceiver;
use crate::cluster::sync::{SyncCtx, leader_sync_loop, propose_meta_via_leader};
use crate::cluster::types::{
    ClusterTypeConfig, GroupId, GroupRole, META_GROUP_ID, NodeEndpoint, NodeId, RaftPayload,
    data_group_id,
};
use crate::common::{ClusterConfig, Error, Result};
use crate::pubsub::PubSubHub;
use crate::storage::{DataDB, StorageBatch};

pub(crate) type ClusterRaft = openraft::Raft<ClusterTypeConfig, GroupStateMachine>;

struct NodeRuntime {
    rpc_server: RpcServer,
    append_workers: Arc<AppendWorkerPool>,
    shutdown_tx: watch::Sender<bool>,
    heartbeat_task: JoinHandle<()>,
    leader_sync_task: JoinHandle<()>,
}

/// 单节点 MultiRaft 集群核心实例 (`MetaRaft` + `N` 个 `DataGroup` + `RaftLogDB` + `RpcTransport`).
pub struct ClusterNode {
    node_id: NodeId,
    data_group_count: u16,
    client_addr: String,
    raft_addr: SocketAddr,
    data_db: Arc<DataDB>,
    log_db: Arc<RaftLogDB>,
    route_store: RouteStore,
    groups: Arc<FxHashMap<GroupId, ClusterRaft>>,
    rpc_pool: Arc<RpcClientPool>,
    batcher: AppendBatcher,
    pubsub: Arc<PubSubHub>,
    migration: Arc<MigrationManager>,
    initial_peers: Arc<SyncRwLock<Vec<NodeEndpoint>>>,
    runtime: AsyncMutex<Option<NodeRuntime>>,
}

impl ClusterNode {
    pub async fn start(
        cfg: &ClusterConfig,
        data_db: Arc<DataDB>,
        pubsub: Arc<PubSubHub>,
        client_addr: String,
        raft_bind_addr: &str,
    ) -> Result<Self> {
        Self::start_with_cfg(
            cfg,
            data_db,
            pubsub,
            client_addr,
            raft_bind_addr,
            cfg.snapshot_logs_threshold,
        )
        .await
    }

    #[allow(dead_code)]
    pub(crate) async fn start_with_snapshot_threshold(
        cfg: &ClusterConfig,
        data_db: Arc<DataDB>,
        pubsub: Arc<PubSubHub>,
        raft_bind_addr: &str,
        snapshot_logs: u64,
    ) -> Result<Self> {
        Self::start_with_cfg(
            cfg,
            data_db,
            pubsub,
            String::new(),
            raft_bind_addr,
            snapshot_logs,
        )
        .await
    }

    async fn start_with_cfg(
        cfg: &ClusterConfig,
        data_db: Arc<DataDB>,
        pubsub: Arc<PubSubHub>,
        client_addr: String,
        raft_bind_addr: &str,
        snapshot_logs: u64,
    ) -> Result<Self> {
        let node_id = u64::from(cfg.node_id);
        let (log_db, route_store, rpc_pool, batcher, snap_dir, raft_cfg) =
            init_cluster_infra(cfg, &data_db, snapshot_logs)?;
        let slot_fence = Arc::new(SlotOwnerFence::new());
        let snap_receiver = Arc::new(SnapshotReceiver::new(snap_dir.join("recv")));
        let gctx = GroupSpawnCtx {
            node_id,
            data_group_count: cfg.data_group_count,
            raft_cfg,
            data_db: &data_db,
            log_db: &log_db,
            route_store: &route_store,
            slot_fence: &slot_fence,
            rpc_pool: &rpc_pool,
            batcher: &batcher,
            snap_dir: &snap_dir,
            snap_receiver: &snap_receiver,
        };
        let groups = Arc::new(spawn_all_groups(gctx).await?);
        let initial_peers = Arc::new(SyncRwLock::new(Vec::new()));
        let (migration, rt) = start_node_services(
            cfg,
            raft_bind_addr,
            &data_db,
            snap_dir,
            &snap_receiver,
            &route_store,
            &groups,
            &rpc_pool,
            &initial_peers,
            &pubsub,
        )
        .await?;
        Ok(Self {
            node_id,
            data_group_count: cfg.data_group_count,
            client_addr,
            raft_addr: rt.rpc_server.local_addr(),
            data_db,
            log_db,
            route_store,
            groups,
            rpc_pool,
            batcher,
            pubsub,
            migration,
            initial_peers,
            runtime: AsyncMutex::new(Some(rt)),
        })
    }

    pub fn register_peers(&self, peers: &[NodeEndpoint]) {
        self.rpc_pool.register_peers(peers);
        *self.initial_peers.write() = peers.to_vec();
    }

    /// 仅注册成员并发起非阻塞 Raft 初始化 (供多进程集群并发启动后由 `leader_sync_loop` 收敛).
    pub async fn bootstrap_members(&self, peers: Vec<NodeEndpoint>) -> Result<()> {
        self.register_peers(&peers);
        let raft_nodes: BTreeMap<NodeId, BasicNode> = peers
            .into_iter()
            .map(|ep| (ep.node_id, BasicNode::new(ep.raft_addr)))
            .collect();
        for raft in self.groups.values() {
            if !raft.is_initialized().await.map_err(raft_err)? {
                let _ = raft.initialize(raft_nodes.clone()).await;
            }
        }
        Ok(())
    }

    /// 引导全部共识组 (`MetaRaft` + `DataGroup`) 成员并由 Leader 发布初始均匀路由快照.
    pub async fn bootstrap(&self, peers: Vec<NodeEndpoint>) -> Result<()> {
        self.register_peers(&peers);
        let mut raft_nodes = BTreeMap::new();
        for ep in &peers {
            raft_nodes.insert(ep.node_id, BasicNode::new(ep.raft_addr.clone()));
        }
        for (&gid, raft) in self.groups.iter() {
            if !raft.is_initialized().await.map_err(raft_err)? {
                raft.initialize(raft_nodes.clone())
                    .await
                    .map_err(raft_err)?;
            }
            let _ = gid;
        }
        let initial_route = RouteSnapshot::from_peers_uniform(&peers, self.data_group_count, false);
        let meta_leader = self
            .wait_group_leader(META_GROUP_ID, Duration::from_secs(5))
            .await
            .ok_or_else(|| Error::Cluster("MetaRaft leader election timeout".into()))?;
        if meta_leader == self.node_id {
            for _ in 0..10 {
                match self
                    .propose_meta(MetaCommand::InitTopology(initial_route.clone()))
                    .await
                {
                    Ok(_) => return Ok(()),
                    Err(Error::TryAgain(_)) => {
                        tokio::time::sleep(Duration::from_millis(30)).await;
                    }
                    Err(Error::Cluster(msg)) if msg.contains("forward") => {
                        tokio::time::sleep(Duration::from_millis(30)).await;
                    }
                    Err(e) => return Err(e),
                }
            }
        }
        Ok(())
    }

    pub async fn propose_meta(&self, cmd: MetaCommand) -> Result<u64> {
        propose_meta_via_leader(
            self.node_id,
            &self.groups,
            &self.route_store,
            &self.rpc_pool,
            cmd,
        )
        .await
    }

    pub async fn wait_route_version(&self, target_ver: u64) -> Result<()> {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while self.route_store.load().version < target_ver {
            if tokio::time::Instant::now() >= deadline {
                return Err(Error::TryAgain("route version sync timeout".into()));
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        Ok(())
    }

    pub async fn propose_data_batch(&self, group_id: GroupId, batch: StorageBatch) -> Result<()> {
        let raft = self
            .groups
            .get(&group_id)
            .ok_or_else(|| Error::Cluster(format!("DataGroup {group_id} missing")))?;
        raft.client_write(RaftPayload::DataBatch(batch.encode()))
            .await
            .map_err(raft_err)?;
        Ok(())
    }

    /// 统一槽位路由裁决: 结合 `RouteSnapshot` 与实时 `DataGroup` Leader 状态返回 `GroupId` 或标准重定向错误.
    pub fn authorize_slot(
        &self,
        slot: u16,
        is_write: bool,
        asking: bool,
        readonly_conn: bool,
    ) -> Result<GroupId> {
        let query = SlotAccess {
            slot,
            is_write,
            asking,
            readonly_conn,
        };
        self.route_store.load().authorize_slot_with(
            self.node_id,
            query,
            |gid| self.group_live_leader(gid),
            |gid| self.group_role(gid) == GroupRole::Leader,
        )
    }

    /// 面向客户端 `Slot` 的共识写提案, 自动映射 `ForwardToLeader` 为 `MOVED`/`TRYAGAIN`.
    pub async fn propose_data_batch_for_slot(
        &self,
        slot: u16,
        group_id: GroupId,
        batch: StorageBatch,
    ) -> Result<()> {
        let _gate = self.migration.enter_slot_write(slot).await;
        let snap = self.route_store.load();
        if let Some(entry) = snap.slot_entry(slot) {
            if let SlotState::CuttingOver { target_group } = entry.state {
                return Err(self.ask_or_tryagain_for_slot(slot, target_group));
            }
            if entry.group_id != group_id {
                let lid = self.resolved_group_leader(&snap, entry.group_id);
                return Err(self.not_leader_err_for_slot(slot, lid));
            }
        }
        let raft = self
            .groups
            .get(&group_id)
            .ok_or_else(|| Error::Cluster(format!("DataGroup {group_id} missing")))?;
        raft.client_write(RaftPayload::DataBatch(batch.encode()))
            .await
            .map_err(|err| {
                map_raft_write_err_for_slot(&self.route_store, self.node_id, slot, err)
            })?;
        Ok(())
    }

    pub async fn migrate_slots(
        &self,
        slot_start: u16,
        slot_end: u16,
        target_group: GroupId,
    ) -> Result<MigrationSummary> {
        self.migration
            .migrate_slot_range(slot_start, slot_end, target_group)
            .await
    }

    pub fn migration_status(&self) -> MigrationStatus {
        self.migration.status()
    }

    fn ask_or_tryagain_for_slot(&self, slot: u16, target_group: GroupId) -> Error {
        let snap = self.route_store.load();
        let lid = self.resolved_group_leader(&snap, target_group);
        snap.ask_or_tryagain(
            self.node_id,
            slot,
            lid,
            &format!("slot {slot} cutting over"),
        )
    }

    /// 写路径零跳转快速校验: 确认本地已作为已提交 Leader 应用本任期日志.
    pub fn ensure_write_leader_ready(&self, slot: u16, group_id: GroupId) -> Result<bool> {
        let raft = self
            .groups
            .get(&group_id)
            .ok_or_else(|| Error::Cluster(format!("DataGroup {group_id} missing")))?;
        let m = raft.metrics().borrow_watched().clone();
        if m.state != RaftServerState::Leader || m.current_leader != Some(self.node_id) {
            return Err(self.not_leader_err_for_slot(slot, m.current_leader));
        }
        let term_applied = m.vote.is_committed()
            && m.last_applied
                .is_some_and(|id| id.leader_id.term() == m.current_term);
        Ok(term_applied)
    }

    fn not_leader_err_for_slot(&self, slot: u16, leader_id: Option<NodeId>) -> Error {
        self.route_store.load().moved_or_tryagain(
            self.node_id,
            slot,
            leader_id,
            "group leader election in progress",
        )
    }

    /// 基于 `OpenRaft 0.10.2` `LeaseRead` 优先并允许在租约缺失/过期时回退 `ReadIndex` 广播心跳.
    pub async fn ensure_linearizable_read(&self, group_id: GroupId) -> Result<()> {
        let raft = self
            .groups
            .get(&group_id)
            .ok_or_else(|| Error::Cluster(format!("DataGroup {group_id} missing")))?;
        let linearizer = raft
            .get_local_read_linearizer(lease_or_read_index_option())
            .await
            .map_err(raft_err)?;
        linearizer
            .try_await_ready(raft, Some(Duration::from_secs(3)))
            .await
            .map_err(raft_err)?
            .map_err(|_| Error::Cluster("linearizable read timeout".into()))?;
        Ok(())
    }

    /// 面向客户端 `Slot` 的线性一致读校验, 自动映射 `ForwardToLeader` 与 `QuorumNotEnough` 为 `MOVED`/`TRYAGAIN`.
    pub async fn ensure_linearizable_read_for_slot(
        &self,
        slot: u16,
        group_id: GroupId,
    ) -> Result<()> {
        let raft = self
            .groups
            .get(&group_id)
            .ok_or_else(|| Error::Cluster(format!("DataGroup {group_id} missing")))?;
        let linearizer = raft
            .get_local_read_linearizer(lease_or_read_index_option())
            .await
            .map_err(|err| {
                map_raft_read_err_for_slot(&self.route_store, self.node_id, slot, err)
            })?;
        linearizer
            .try_await_ready(raft, Some(Duration::from_secs(3)))
            .await
            .map_err(raft_err)?
            .map_err(|_| Error::TryAgain("linearizable read timeout".into()))?;
        Ok(())
    }

    pub async fn trigger_snapshot(&self, group_id: GroupId) -> Result<()> {
        let raft = self
            .groups
            .get(&group_id)
            .ok_or_else(|| Error::Cluster(format!("group {group_id} missing")))?;
        raft.trigger().snapshot().await.map_err(raft_err)
    }

    pub fn publish_cluster_pubsub(&self, channel: &[u8], payload: &[u8]) -> usize {
        let local = self.pubsub.publish(channel, payload);
        let peers = self.rpc_pool.peer_ids_except(self.node_id);
        for peer in peers {
            let pool = Arc::clone(&self.rpc_pool);
            let ch = channel.to_vec();
            let pay = payload.to_vec();
            tokio::spawn(async move {
                let _ = pool
                    .call(
                        peer,
                        ChannelKind::Replication,
                        &RpcRequest::PubSubBroadcast {
                            channel: ch,
                            payload: pay,
                        },
                    )
                    .await;
            });
        }
        local
    }

    pub fn node_id(&self) -> NodeId {
        self.node_id
    }

    pub fn data_group_count(&self) -> u16 {
        self.data_group_count
    }

    pub fn client_addr(&self) -> &str {
        &self.client_addr
    }

    pub fn raft_addr(&self) -> SocketAddr {
        self.raft_addr
    }

    pub fn group_current_leader(&self, group_id: GroupId) -> Option<NodeId> {
        let raft = self.groups.get(&group_id)?;
        raft.metrics().borrow_watched().current_leader
    }

    /// 查询本地是否承载指定共识组及其当前实时 Leader (`None` = 未承载该组).
    pub fn group_live_leader(&self, group_id: GroupId) -> Option<Option<NodeId>> {
        let raft = self.groups.get(&group_id)?;
        Some(raft.metrics().borrow_watched().current_leader)
    }

    /// 优先采用本节点承载组的实时已提交 Leader (`Some(None)` 表示选主中, 不回退过期快照),
    /// 仅当本节点未承载该组时回退 `RouteSnapshot`.
    pub fn resolved_group_leader(&self, snap: &RouteSnapshot, group_id: GroupId) -> Option<NodeId> {
        match self.group_live_leader(group_id) {
            Some(live) => live,
            None => snap.groups.get(&group_id).and_then(|g| g.leader),
        }
    }

    pub fn data_db(&self) -> &Arc<DataDB> {
        &self.data_db
    }

    pub fn pubsub(&self) -> &Arc<PubSubHub> {
        &self.pubsub
    }

    pub fn route_snapshot(&self) -> Arc<RouteSnapshot> {
        Arc::clone(&self.route_store.load())
    }

    pub fn batcher_stats(&self) -> (u64, u64) {
        self.batcher.stats()
    }

    pub fn group_role(&self, group_id: GroupId) -> GroupRole {
        let Some(raft) = self.groups.get(&group_id) else {
            return GroupRole::Stopped;
        };
        let m = raft.metrics().borrow_watched().clone();
        match m.state {
            RaftServerState::Leader => GroupRole::Leader,
            RaftServerState::Candidate => GroupRole::Candidate,
            RaftServerState::Follower | RaftServerState::Learner => GroupRole::Follower,
            RaftServerState::Shutdown => GroupRole::Stopped,
        }
    }

    pub async fn wait_group_leader(&self, group_id: GroupId, timeout: Duration) -> Option<NodeId> {
        let raft = self.groups.get(&group_id)?;
        let res = raft
            .wait(Some(timeout))
            .metrics(|m| m.current_leader.is_some(), "wait leader")
            .await
            .ok()?;
        res.current_leader
    }

    #[cfg(test)]
    pub(crate) async fn transfer_group_leader(
        &self,
        group_id: GroupId,
        target: NodeId,
    ) -> Result<()> {
        let raft = self
            .groups
            .get(&group_id)
            .ok_or_else(|| Error::Cluster(format!("group {group_id} missing")))?;
        raft.trigger()
            .transfer_leader(target)
            .await
            .map_err(raft_err)
    }

    #[cfg(test)]
    pub(crate) async fn run_balance_step_for_test(
        &self,
        state: &mut crate::cluster::sync::BalanceState,
    ) {
        let ctx = SyncCtx::new(
            self.node_id,
            self.data_group_count,
            true,
            &self.groups,
            &self.route_store,
            &self.rpc_pool,
            &self.initial_peers,
        );
        crate::cluster::sync::balance_leaders_step(&ctx, state).await;
    }

    pub async fn stop(&self) -> Result<()> {
        let Some(rt) = self.runtime.lock().await.take() else {
            return Ok(());
        };
        let _ = rt.shutdown_tx.send(true);
        self.rpc_pool.shutdown();
        for raft in self.groups.values() {
            let _ = raft.shutdown().await;
        }
        rt.append_workers.shutdown().await;
        let _ = rt.heartbeat_task.await;
        let _ = rt.leader_sync_task.await;
        rt.rpc_server.shutdown().await;
        let log_db = Arc::clone(&self.log_db);
        tokio::task::spawn_blocking(move || log_db.flush())
            .await
            .map_err(raft_err)??;
        Ok(())
    }

    pub async fn shutdown(self) -> Result<()> {
        self.stop().await
    }
}

pub(crate) fn lease_or_read_index_option() -> LinearizerOption {
    LinearizerOption::new(None, true).with_wait_timeout(Duration::from_secs(2))
}

fn build_raft_config(cfg: &ClusterConfig, snapshot_logs: u64) -> Result<Arc<Config>> {
    let raw = Config {
        heartbeat_interval: cfg.heartbeat_interval_ms,
        enable_heartbeat: false,
        election_timeout_min: cfg.election_timeout_min_ms,
        election_timeout_max: cfg.election_timeout_max_ms,
        enable_pre_vote: Some(true),
        enable_local_lease_read: Some(true),
        snapshot_policy: SnapshotPolicy::LogsSinceLast(snapshot_logs),
        max_in_snapshot_log_to_keep: 64,
        ..Default::default()
    };
    raw.validate()
        .map(Arc::new)
        .map_err(|e| Error::Config(format!("invalid openraft config: {e}")))
}

async fn spawn_raft_group(
    node_id: NodeId,
    group_id: GroupId,
    raft_cfg: Arc<Config>,
    log_db: &Arc<RaftLogDB>,
    rpc_pool: &Arc<RpcClientPool>,
    batcher: &AppendBatcher,
    sm: GroupStateMachine,
) -> Result<ClusterRaft> {
    let log_store = log_db.group_log_store(group_id);
    let network = GroupNetworkFactory::new(group_id, Arc::clone(rpc_pool), batcher.clone());
    openraft::Raft::new(node_id, raft_cfg, network, log_store, sm)
        .await
        .map_err(raft_err)
}

async fn heartbeat_loop(
    groups: Arc<FxHashMap<GroupId, ClusterRaft>>,
    interval: Duration,
    mut shutdown_rx: watch::Receiver<bool>,
) {
    let mut ticker = tokio::time::interval(interval);
    loop {
        tokio::select! {
            _ = shutdown_rx.changed() => break,
            _ = ticker.tick() => {
                tokio::select! {
                    _ = shutdown_rx.changed() => break,
                    _ = async {
                        for raft in groups.values() {
                            let _ = raft.trigger().heartbeat().await;
                        }
                    } => {}
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn start_node_services(
    cfg: &ClusterConfig,
    raft_bind_addr: &str,
    data_db: &Arc<DataDB>,
    snap_dir: PathBuf,
    snap_receiver: &Arc<SnapshotReceiver>,
    route_store: &RouteStore,
    groups: &Arc<FxHashMap<GroupId, ClusterRaft>>,
    rpc_pool: &Arc<RpcClientPool>,
    initial_peers: &Arc<SyncRwLock<Vec<NodeEndpoint>>>,
    pubsub: &Arc<PubSubHub>,
) -> Result<(Arc<MigrationManager>, NodeRuntime)> {
    let migration = Arc::new(MigrationManager::new(
        u64::from(cfg.node_id),
        Arc::clone(data_db),
        snap_dir,
        Arc::clone(snap_receiver),
        route_store.clone(),
        Arc::clone(groups),
        Arc::clone(rpc_pool),
    ));
    let sync_ctx = SyncCtx::new(
        u64::from(cfg.node_id),
        cfg.data_group_count,
        cfg.auto_balance_leaders,
        groups,
        route_store,
        rpc_pool,
        initial_peers,
    );
    let rt = start_runtime(
        raft_bind_addr,
        cfg.heartbeat_interval_ms,
        sync_ctx,
        pubsub,
        &migration,
        snap_receiver,
    )
    .await?;
    Ok((migration, rt))
}

type ClusterInfra = (
    Arc<RaftLogDB>,
    RouteStore,
    Arc<RpcClientPool>,
    AppendBatcher,
    PathBuf,
    Arc<openraft::Config>,
);

fn init_cluster_infra(
    cfg: &ClusterConfig,
    data_db: &DataDB,
    snapshot_logs: u64,
) -> Result<ClusterInfra> {
    let log_db = Arc::new(RaftLogDB::open(
        &cfg.raft_log_dir,
        cfg,
        Some(Arc::clone(data_db.table_cache())),
    )?);
    let route_store = RouteStore::new(RouteSnapshot::new_empty());
    let rpc_pool = Arc::new(RpcClientPool::new(
        Duration::from_millis(cfg.rpc_connect_timeout_ms),
        Duration::from_millis(cfg.rpc_request_timeout_ms),
    ));
    let batcher = AppendBatcher::spawn(Arc::clone(&rpc_pool));
    let snap_dir = PathBuf::from(&cfg.raft_log_dir).join("snapshots");
    let raft_cfg = build_raft_config(cfg, snapshot_logs)?;
    Ok((log_db, route_store, rpc_pool, batcher, snap_dir, raft_cfg))
}

struct GroupSpawnCtx<'a> {
    node_id: NodeId,
    data_group_count: u16,
    raft_cfg: Arc<openraft::Config>,
    data_db: &'a Arc<DataDB>,
    log_db: &'a Arc<RaftLogDB>,
    route_store: &'a RouteStore,
    slot_fence: &'a Arc<SlotOwnerFence>,
    rpc_pool: &'a Arc<RpcClientPool>,
    batcher: &'a AppendBatcher,
    snap_dir: &'a Path,
    snap_receiver: &'a Arc<SnapshotReceiver>,
}

async fn start_runtime(
    raft_bind_addr: &str,
    heartbeat_interval_ms: u64,
    sync_ctx: SyncCtx,
    pubsub: &Arc<PubSubHub>,
    migration: &Arc<MigrationManager>,
    snap_receiver: &Arc<SnapshotReceiver>,
) -> Result<NodeRuntime> {
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let append_workers = Arc::new(AppendWorkerPool::start(&sync_ctx.groups, &shutdown_rx));
    let handler = build_rpc_router(
        &sync_ctx.groups,
        &append_workers,
        pubsub,
        &sync_ctx.route_store,
        migration,
        snap_receiver,
    );
    let rpc_server = RpcServer::start(raft_bind_addr, handler).await?;
    let heartbeat_task = tokio::spawn(heartbeat_loop(
        Arc::clone(&sync_ctx.groups),
        Duration::from_millis(heartbeat_interval_ms),
        shutdown_rx.clone(),
    ));
    let leader_sync_task = tokio::spawn(leader_sync_loop(sync_ctx, shutdown_rx));
    Ok(NodeRuntime {
        rpc_server,
        append_workers,
        shutdown_tx,
        heartbeat_task,
        leader_sync_task,
    })
}

async fn spawn_all_groups(ctx: GroupSpawnCtx<'_>) -> Result<FxHashMap<GroupId, ClusterRaft>> {
    let mut groups_map = FxHashMap::default();
    let meta_sm = MetaStateMachine::open(
        Arc::clone(ctx.data_db),
        ctx.route_store.clone(),
        Arc::clone(ctx.slot_fence),
    )?;
    let meta_raft = spawn_raft_group(
        ctx.node_id,
        META_GROUP_ID,
        Arc::clone(&ctx.raft_cfg),
        ctx.log_db,
        ctx.rpc_pool,
        ctx.batcher,
        GroupStateMachine::Meta(meta_sm),
    )
    .await?;
    groups_map.insert(META_GROUP_ID, meta_raft);

    for idx in 0..ctx.data_group_count {
        let gid = data_group_id(idx);
        let data_sm = DataStateMachine::open(
            ctx.node_id,
            gid,
            Arc::clone(ctx.data_db),
            ctx.route_store.clone(),
            Arc::clone(ctx.slot_fence),
            ctx.snap_dir.to_path_buf(),
            Arc::clone(ctx.snap_receiver),
            Arc::clone(ctx.rpc_pool),
        )?;
        let data_raft = spawn_raft_group(
            ctx.node_id,
            gid,
            Arc::clone(&ctx.raft_cfg),
            ctx.log_db,
            ctx.rpc_pool,
            ctx.batcher,
            GroupStateMachine::Data(data_sm),
        )
        .await?;
        groups_map.insert(gid, data_raft);
    }
    Ok(groups_map)
}

fn raft_err(err: impl std::fmt::Display) -> Error {
    Error::Cluster(err.to_string())
}
