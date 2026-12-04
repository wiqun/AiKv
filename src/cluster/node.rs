//! 集群节点编排器 (`ClusterNode`): 管理 `MetaRaft`, `DataGroup`, 心跳聚合与跨节点 `Pub/Sub`.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use openraft::async_runtime::watch::WatchReceiver;
use openraft::vote::RaftLeaderId;
use openraft::{BasicNode, LinearizerOption, ServerState as RaftServerState};
use parking_lot::RwLock as SyncRwLock;
use tokio::sync::{Mutex as AsyncMutex, watch};
use tokio::task::JoinHandle;

use crate::cluster::batcher::AppendBatcher;
use crate::cluster::data_sm::GroupStateMachine;
use crate::cluster::group_registry::{
    GroupRegistry, GroupRegistryConfig, init_cluster_infra, mount_initial_groups,
};
use crate::cluster::membership::{MetaMembershipCtx, add_cluster_node, remove_cluster_node};
use crate::cluster::migration::{
    MigrationManager, MigrationStatus, MigrationSummary, SlotOwnerFence,
};
use crate::cluster::raft_log_db::{RaftLogDB, RaftLogMetrics};
use crate::cluster::reconciler::{ReconcileCtx, reconcile_loop, schedule_rebalance};
use crate::cluster::route::{
    MetaCommand, RouteSnapshot, RouteStore, SlotAccess, SlotState, map_raft_read_err_for_slot,
    map_raft_write_err_for_slot,
};
use crate::cluster::rpc::{ChannelKind, RpcClientPool, RpcRequest, RpcServer};
use crate::cluster::rpc_router::{RpcRouterCtx, build_rpc_router};
use crate::cluster::snapshot_transfer::SnapshotReceiver;
use crate::cluster::sync::{SyncCtx, heartbeat_loop, leader_sync_loop, propose_meta_via_leader};
use crate::cluster::types::{
    ClusterTypeConfig, GroupId, GroupRole, META_GROUP_ID, NodeEndpoint, NodeId, RaftPayload,
};
use crate::common::{ClusterConfig, Error, Result};
use crate::pubsub::PubSubHub;
use crate::storage::{DataDB, StorageBatch};

pub(crate) type ClusterRaft = openraft::Raft<ClusterTypeConfig, GroupStateMachine>;

struct NodeRuntime {
    rpc_server: RpcServer,
    shutdown_tx: watch::Sender<bool>,
    heartbeat_task: JoinHandle<()>,
    leader_sync_task: JoinHandle<()>,
    reconcile_task: JoinHandle<()>,
}

/// 单节点 MultiRaft 与 `RaftLogDB` 精简只读摘要.
#[derive(Debug, Clone, Default)]
pub struct ClusterInfoSummary {
    pub node_id: u64,
    pub route_version: u64,
    pub meta_raft_role: &'static str,
    pub groups_total: usize,
    pub leader_groups: usize,
    pub follower_groups: usize,
    pub migration_active: bool,
    pub pending_membership_changes: usize,
    pub batcher_flushes: u64,
    pub batcher_entries: u64,
    pub raft_log: RaftLogMetrics,
}

/// 单节点 MultiRaft 集群核心实例 (`MetaRaft` + `N` 个 `DataGroup` + `RaftLogDB` + `RpcTransport`).
pub struct ClusterNode {
    node_id: NodeId,
    data_group_count: u16,
    replication_factor: u16,
    meta_voter_cap: u16,
    client_addr: String,
    raft_addr: SocketAddr,
    data_db: Arc<DataDB>,
    log_db: Arc<RaftLogDB>,
    route_store: RouteStore,
    registry: Arc<GroupRegistry>,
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
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let reg_cfg = GroupRegistryConfig {
            node_id,
            raft_cfg,
            data_db: Arc::clone(&data_db),
            log_db: Arc::clone(&log_db),
            route_store: route_store.clone(),
            slot_fence,
            rpc_pool: Arc::clone(&rpc_pool),
            batcher: batcher.clone(),
            snap_dir: snap_dir.clone(),
            snap_receiver: Arc::clone(&snap_receiver),
        };
        let registry =
            Arc::new(GroupRegistry::start_meta_only(reg_cfg, shutdown_rx.clone()).await?);
        mount_initial_groups(
            &registry,
            &route_store,
            node_id,
            cfg.data_group_count,
            cfg.join,
        )
        .await?;
        let initial_peers = Arc::new(SyncRwLock::new(Vec::new()));
        let (migration, rt) = start_node_services(
            cfg,
            raft_bind_addr,
            &data_db,
            snap_dir,
            &snap_receiver,
            &route_store,
            &registry,
            &rpc_pool,
            &initial_peers,
            &pubsub,
            shutdown_tx,
            shutdown_rx,
        )
        .await?;
        Ok(Self {
            node_id,
            data_group_count: cfg.data_group_count,
            replication_factor: cfg.replication_factor,
            meta_voter_cap: cfg.meta_voter_cap,
            client_addr,
            raft_addr: rt.rpc_server.local_addr(),
            data_db,
            log_db,
            route_store,
            registry,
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
        for raft in self.registry.snapshot().values() {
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
        for (&gid, raft) in self.registry.snapshot().iter() {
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
            &self.registry,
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
            .registry
            .get(group_id)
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
            .registry
            .get(group_id)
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
            .registry
            .get(group_id)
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
            .registry
            .get(group_id)
            .ok_or_else(|| Error::Cluster(format!("DataGroup {group_id} missing")))?;
        let linearizer = raft
            .get_local_read_linearizer(lease_or_read_index_option())
            .await
            .map_err(raft_err)?;
        linearizer
            .try_await_ready(&raft, Some(Duration::from_secs(3)))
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
            .registry
            .get(group_id)
            .ok_or_else(|| Error::Cluster(format!("DataGroup {group_id} missing")))?;
        let linearizer = raft
            .get_local_read_linearizer(lease_or_read_index_option())
            .await
            .map_err(|err| {
                map_raft_read_err_for_slot(&self.route_store, self.node_id, slot, err)
            })?;
        linearizer
            .try_await_ready(&raft, Some(Duration::from_secs(3)))
            .await
            .map_err(raft_err)?
            .map_err(|_| Error::TryAgain("linearizable read timeout".into()))?;
        Ok(())
    }

    pub async fn trigger_snapshot(&self, group_id: GroupId) -> Result<()> {
        let raft = self
            .registry
            .get(group_id)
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
        let raft = self.registry.get(group_id)?;
        raft.metrics().borrow_watched().current_leader
    }

    /// 查询本地是否承载指定共识组及其当前实时 Leader (`None` = 未承载该组).
    pub fn group_live_leader(&self, group_id: GroupId) -> Option<Option<NodeId>> {
        let raft = self.registry.get(group_id)?;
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

    pub async fn add_node(&self, ep: NodeEndpoint) -> Result<()> {
        let mctx = MetaMembershipCtx {
            node_id: self.node_id,
            meta_voter_cap: self.meta_voter_cap,
            registry: &self.registry,
            route_store: &self.route_store,
            rpc_pool: &self.rpc_pool,
        };
        add_cluster_node(&mctx, ep).await
    }

    pub async fn remove_node(&self, node_id: NodeId) -> Result<()> {
        let mctx = MetaMembershipCtx {
            node_id: self.node_id,
            meta_voter_cap: self.meta_voter_cap,
            registry: &self.registry,
            route_store: &self.route_store,
            rpc_pool: &self.rpc_pool,
        };
        remove_cluster_node(&mctx, node_id).await
    }

    pub fn replication_factor(&self) -> u16 {
        self.replication_factor
    }

    pub fn mounted_group_ids(&self) -> Vec<GroupId> {
        self.registry.group_ids()
    }

    pub fn meta_voter_ids(&self) -> Vec<NodeId> {
        let Some(meta) = self.registry.get(META_GROUP_ID) else {
            return Vec::new();
        };
        let m = meta.metrics().borrow_watched().clone();
        m.membership_config.membership().voter_ids().collect()
    }

    pub fn meta_learner_ids(&self) -> Vec<NodeId> {
        let Some(meta) = self.registry.get(META_GROUP_ID) else {
            return Vec::new();
        };
        let m = meta.metrics().borrow_watched().clone();
        m.membership_config
            .membership()
            .non_write_voter_ids()
            .collect()
    }

    pub async fn rebalance(&self, drain_node: Option<NodeId>) -> Result<usize> {
        schedule_rebalance(
            self.node_id,
            self.replication_factor,
            &self.registry,
            &self.route_store,
            &self.rpc_pool,
            drain_node,
        )
        .await
    }

    pub fn pending_membership_changes(&self) -> usize {
        self.route_store
            .load()
            .groups
            .values()
            .filter(|g| g.pending_change.is_some())
            .count()
    }

    pub fn batcher_stats(&self) -> (u64, u64) {
        self.batcher.stats()
    }

    pub fn group_role(&self, group_id: GroupId) -> GroupRole {
        let Some(raft) = self.registry.get(group_id) else {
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

    pub fn info_summary(&self) -> ClusterInfoSummary {
        let snap = self.route_snapshot();
        let meta_raft_role = match self.group_role(crate::cluster::types::META_GROUP_ID) {
            GroupRole::Leader => "leader",
            GroupRole::Candidate => "candidate",
            GroupRole::Follower | GroupRole::Snapshotting => "follower",
            GroupRole::Initializing => "initializing",
            GroupRole::Stopped => "stopped",
        };
        let mut leader_groups = 0usize;
        let mut follower_groups = 0usize;
        for gid in self.registry.group_ids() {
            if gid == crate::cluster::types::META_GROUP_ID {
                continue;
            }
            match self.group_role(gid) {
                GroupRole::Leader => leader_groups += 1,
                GroupRole::Follower | GroupRole::Candidate | GroupRole::Snapshotting => {
                    follower_groups += 1
                }
                GroupRole::Initializing | GroupRole::Stopped => {}
            }
        }
        let (batcher_flushes, batcher_entries) = self.batcher.stats();
        ClusterInfoSummary {
            node_id: self.node_id,
            route_version: snap.version,
            meta_raft_role,
            groups_total: snap.groups.len(),
            leader_groups,
            follower_groups,
            migration_active: self.migration.status().active,
            pending_membership_changes: self.pending_membership_changes(),
            batcher_flushes,
            batcher_entries,
            raft_log: self.log_db.metrics_snapshot(),
        }
    }

    pub async fn wait_group_leader(&self, group_id: GroupId, timeout: Duration) -> Option<NodeId> {
        let raft = self.registry.get(group_id)?;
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
            .registry
            .get(group_id)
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
            &self.registry,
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
        self.registry.shutdown_all().await?;
        let _ = rt.heartbeat_task.await;
        let _ = rt.leader_sync_task.await;
        let _ = rt.reconcile_task.await;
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

#[allow(clippy::too_many_arguments)]
async fn start_node_services(
    cfg: &ClusterConfig,
    raft_bind_addr: &str,
    data_db: &Arc<DataDB>,
    snap_dir: PathBuf,
    snap_receiver: &Arc<SnapshotReceiver>,
    route_store: &RouteStore,
    registry: &Arc<GroupRegistry>,
    rpc_pool: &Arc<RpcClientPool>,
    initial_peers: &Arc<SyncRwLock<Vec<NodeEndpoint>>>,
    pubsub: &Arc<PubSubHub>,
    shutdown_tx: watch::Sender<bool>,
    shutdown_rx: watch::Receiver<bool>,
) -> Result<(Arc<MigrationManager>, NodeRuntime)> {
    let migration = Arc::new(MigrationManager::new(
        u64::from(cfg.node_id),
        Arc::clone(data_db),
        snap_dir,
        Arc::clone(snap_receiver),
        route_store.clone(),
        Arc::clone(registry),
        Arc::clone(rpc_pool),
    ));
    let sync_ctx = SyncCtx::new(
        u64::from(cfg.node_id),
        cfg.data_group_count,
        cfg.auto_balance_leaders,
        registry,
        route_store,
        rpc_pool,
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
    let handler = build_rpc_router(RpcRouterCtx {
        node_id: sync_ctx.node_id,
        meta_voter_cap,
        registry: Arc::clone(&sync_ctx.registry),
        append_workers: Arc::clone(sync_ctx.registry.append_workers()),
        pubsub: Arc::clone(pubsub),
        route_store: sync_ctx.route_store.clone(),
        rpc_pool: Arc::clone(&sync_ctx.rpc_pool),
        migration: Arc::clone(migration),
        snap_receiver: Arc::clone(snap_receiver),
    });
    let rpc_server = RpcServer::start(raft_bind_addr, handler).await?;
    let heartbeat_task = tokio::spawn(heartbeat_loop(
        Arc::clone(&sync_ctx.registry),
        Duration::from_millis(heartbeat_interval_ms),
        shutdown_rx.clone(),
    ));
    let reconcile_ctx = ReconcileCtx {
        node_id: sync_ctx.node_id,
        registry: Arc::clone(&sync_ctx.registry),
        route_store: sync_ctx.route_store.clone(),
        rpc_pool: Arc::clone(&sync_ctx.rpc_pool),
    };
    let reconcile_task = tokio::spawn(reconcile_loop(reconcile_ctx, shutdown_rx.clone()));
    let leader_sync_task = tokio::spawn(leader_sync_loop(sync_ctx, shutdown_rx));
    Ok(NodeRuntime {
        rpc_server,
        shutdown_tx,
        heartbeat_task,
        leader_sync_task,
        reconcile_task,
    })
}

fn raft_err(err: impl std::fmt::Display) -> Error {
    Error::Cluster(err.to_string())
}
