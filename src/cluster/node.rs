//! 集群节点编排器 (`ClusterNode`): 管理 `MetaRaft`, `DataGroup`, 心跳聚合与跨节点 `Pub/Sub`.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use openraft::ServerState as RaftServerState;
use openraft::async_runtime::watch::WatchReceiver;
use openraft::vote::RaftLeaderId;
use parking_lot::RwLock as SyncRwLock;
use tokio::sync::{Mutex as AsyncMutex, watch};

use crate::cluster::batcher::AppendBatcher;
use crate::cluster::control::ClusterControl;
use crate::cluster::data_sm::GroupStateMachine;
use crate::cluster::durable_barrier::DurableApplyBarrier;
use crate::cluster::group_registry::{
    GroupRegistry, GroupRegistryConfig, init_cluster_infra, mount_initial_groups,
};
use crate::cluster::membership::{add_cluster_node, remove_cluster_node};
use crate::cluster::migration::{
    MigrationManager, MigrationStatus, MigrationSummary, SlotOwnerFence,
};
pub(crate) use crate::cluster::node_support::{ClusterInfoSummary, lease_or_read_index_option};
use crate::cluster::node_support::{build_meta_membership, raft_err};
use crate::cluster::raft_log_db::RaftLogDB;
use crate::cluster::reconciler::schedule_rebalance;
use crate::cluster::route::{
    MetaCommand, RouteSnapshot, RouteStore, SlotAccess, SlotState, map_raft_read_err_for_slot,
};
use crate::cluster::rpc::{ChannelKind, RpcClientPool, RpcRequest};
use crate::cluster::snapshot_transfer::SnapshotReceiver;
use crate::cluster::sync::{NodeRuntime, start_node_services};
use crate::cluster::types::{
    ClusterTypeConfig, GroupId, GroupRole, META_GROUP_ID, NodeEndpoint, NodeId, RaftPayload,
};
use crate::common::{ClusterConfig, Error, Result};
use crate::pubsub::PubSubHub;
use crate::storage::{DataDB, StorageBatch};

pub(crate) type ClusterRaft = openraft::Raft<ClusterTypeConfig, GroupStateMachine>;

/// 经过路由裁决与一致性就绪校验后的闭合 `Slot` 执行凭证.
#[derive(Debug, Clone, Copy)]
pub(crate) struct PreparedSlot {
    pub(crate) slot: u16,
    pub(crate) group_id: GroupId,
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
    control: ClusterControl,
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
        let barrier = DurableApplyBarrier::new(
            Arc::clone(&data_db),
            cfg.disable_data_wal && data_db.wal_disabled(),
        );
        let (log_db, route_store, rpc_pool, batcher, snap_dir, raft_cfg) =
            init_cluster_infra(cfg, &data_db, snapshot_logs, barrier.clone())?;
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
            barrier,
        };
        let registry =
            Arc::new(GroupRegistry::start_meta_only(reg_cfg, shutdown_rx.clone()).await?);
        mount_initial_groups(
            &registry,
            &route_store,
            node_id,
            cfg.data_group_count,
            cfg.replication_factor,
            &cfg.peers,
            cfg.join,
        )
        .await?;
        let initial_peers = Arc::new(SyncRwLock::new(Vec::new()));
        let control = ClusterControl::new(
            node_id,
            Arc::clone(&registry),
            route_store.clone(),
            Arc::clone(&rpc_pool),
        );
        let (migration, rt) = start_node_services(
            cfg,
            raft_bind_addr,
            &data_db,
            snap_dir,
            &snap_receiver,
            &control,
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
            control,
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

    /// 仅注册成员并发起 `MetaRaft` 非阻塞初始化 (`DataGroup` 由 `InitTopology` 后按 `RF` 挂载并初始化).
    pub async fn bootstrap_members(&self, peers: Vec<NodeEndpoint>) -> Result<()> {
        self.register_peers(&peers);
        if let Some(meta_raft) = self.registry.get(META_GROUP_ID)
            && !meta_raft.is_initialized().await.map_err(raft_err)?
        {
            let membership = build_meta_membership(&peers, self.meta_voter_cap)?;
            let _ = meta_raft.initialize(membership).await;
        }
        Ok(())
    }

    /// 引导 `MetaRaft` (`meta_voter_cap`), 发布初始 `RF` 均匀路由快照并挂载本地所属 `DataGroup`.
    pub async fn bootstrap(&self, peers: Vec<NodeEndpoint>) -> Result<()> {
        self.register_peers(&peers);
        if let Some(meta_raft) = self.registry.get(META_GROUP_ID)
            && !meta_raft.is_initialized().await.map_err(raft_err)?
        {
            let membership = build_meta_membership(&peers, self.meta_voter_cap)?;
            meta_raft.initialize(membership).await.map_err(raft_err)?;
        }
        let initial_route = RouteSnapshot::from_peers_uniform_with_rf(
            &peers,
            self.data_group_count,
            self.replication_factor,
            true,
        );
        let meta_leader = self
            .wait_group_leader(META_GROUP_ID, Duration::from_secs(5))
            .await
            .ok_or_else(|| Error::Cluster("MetaRaft leader election timeout".into()))?;
        if meta_leader == self.node_id {
            self.control
                .propose_meta_retry(MetaCommand::InitTopology(initial_route))
                .await?;
        }
        self.wait_route_version(1).await?;
        crate::cluster::reconciler::reconcile_local_groups(&self.control, &self.route_snapshot())
            .await;
        Ok(())
    }

    pub async fn propose_meta(&self, cmd: MetaCommand) -> Result<u64> {
        self.control.propose_meta(cmd).await
    }

    pub async fn wait_route_version(&self, target_ver: u64) -> Result<()> {
        self.control
            .wait_route_version(target_ver, Duration::from_secs(5))
            .await
    }

    pub async fn propose_data_batch(&self, group_id: GroupId, batch: StorageBatch) -> Result<()> {
        let raft = self
            .registry
            .get(group_id)
            .ok_or_else(|| Error::Cluster(format!("DataGroup {group_id} missing")))?;
        raft.client_write(RaftPayload::DataBatch(batch.encode_bytes()))
            .await
            .map_err(raft_err)?;
        Ok(())
    }

    /// 稳定槽且本节点为实时 Leader 时的单次路由+raft句柄快路径; 其它场景返回 None 走完整路由裁决.
    fn local_leader_for_slot(&self, slot: u16) -> Option<(GroupId, ClusterRaft)> {
        let snap = self.route_store.load();
        if snap.version == 0 {
            return None;
        }
        let entry = snap.slot_entry(slot)?;
        if entry.group_id == 0 || !matches!(entry.state, SlotState::Stable) {
            return None;
        }
        let raft = self.registry.get(entry.group_id)?;
        let is_leader = matches!(
            raft.metrics().borrow_watched().state,
            RaftServerState::Leader
        );
        is_leader.then_some((entry.group_id, raft))
    }

    /// 统一槽位路由裁决: 结合 `RouteSnapshot` 与实时 `DataGroup` Leader 状态返回 `GroupId` 或标准重定向错误.
    pub fn authorize_slot(
        &self,
        slot: u16,
        is_write: bool,
        asking: bool,
        readonly_conn: bool,
    ) -> Result<GroupId> {
        if let Some((group_id, _)) = self.local_leader_for_slot(slot) {
            return Ok(group_id);
        }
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

    /// 已通过 `authorize_slot` 校验后的写路径快速就绪检查, 避免获锁后二次路由校验.
    pub(crate) async fn prepare_authorized_write(
        &self,
        slot: u16,
        group_id: GroupId,
    ) -> Result<PreparedSlot> {
        if !self.ensure_write_leader_ready(slot, group_id)? {
            self.ensure_linearizable_read_for_slot(slot, group_id)
                .await?;
        }
        Ok(PreparedSlot { slot, group_id })
    }

    /// 统一槽位准入与一致性就绪校验: 收口 `authorize_slot`, 写 Leader 快速就绪检查与 `LeaseRead` 线性读.
    pub(crate) async fn prepare_slot_access(
        &self,
        slot: Option<u16>,
        is_write: bool,
        asking: bool,
        readonly_conn: bool,
    ) -> Result<Option<PreparedSlot>> {
        let Some(s) = slot else {
            return Ok(None);
        };
        if let Some((group_id, raft)) = self.local_leader_for_slot(s) {
            if is_write {
                if !self.ensure_write_leader_ready(s, group_id)? {
                    self.ensure_linearizable_read_with_raft(s, group_id, &raft)
                        .await?;
                }
            } else if !readonly_conn {
                self.ensure_linearizable_read_with_raft(s, group_id, &raft)
                    .await?;
            }
            return Ok(Some(PreparedSlot { slot: s, group_id }));
        }
        let group_id = self.authorize_slot(s, is_write, asking, readonly_conn)?;
        if is_write {
            if !self.ensure_write_leader_ready(s, group_id)? {
                self.ensure_linearizable_read_for_slot(s, group_id).await?;
            }
        } else if !readonly_conn {
            self.ensure_linearizable_read_for_slot(s, group_id).await?;
        }
        Ok(Some(PreparedSlot { slot: s, group_id }))
    }

    /// 统一批次提交入口: 依据 `PreparedSlot` 走单槽提案, 无槽批则按 `RouteSnapshot` 拆组提交.
    pub(crate) async fn commit_slot_batch(
        &self,
        prepared: Option<PreparedSlot>,
        asking: bool,
        batch: StorageBatch,
    ) -> Result<()> {
        if batch.is_empty() {
            return Ok(());
        }
        if let Some(p) = prepared {
            return self
                .propose_data_batch_for_slot(p.slot, p.group_id, batch)
                .await;
        }
        if let Some(s) = batch.ops().iter().find_map(|op| op.single_slot()) {
            let gid = self.authorize_slot(s, true, asking, false)?;
            return self.propose_data_batch_for_slot(s, gid, batch).await;
        }
        self.commit_unslotted_batch(batch).await
    }

    async fn commit_unslotted_batch(&self, batch: StorageBatch) -> Result<()> {
        let snap = self.route_store.load();
        let mut per_group: BTreeMap<GroupId, StorageBatch> = BTreeMap::new();
        for op in batch.ops().iter().cloned() {
            if let Some(slot) = op.single_slot() {
                let gid = snap
                    .slot_entry(slot)
                    .map(|e| e.group_id)
                    .filter(|&g| g > 0)
                    .unwrap_or_else(|| crate::cluster::types::data_group_id(0));
                per_group.entry(gid).or_default().push(op);
            } else {
                for idx in 0..self.data_group_count {
                    let gid = crate::cluster::types::data_group_id(idx);
                    per_group.entry(gid).or_default().push(op.clone());
                }
            }
        }
        for (gid, sub) in per_group {
            self.propose_data_batch(gid, sub).await?;
        }
        Ok(())
    }

    /// 面向客户端 `Slot` 的共识写提案, 自动映射 `ForwardToLeader` 为 `MOVED`/`TRYAGAIN`.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(super) async fn propose_data_batch_for_slot(
        &self,
        slot: u16,
        group_id: GroupId,
        batch: StorageBatch,
    ) -> Result<()> {
        self.commit_group_batch(group_id, &[slot], batch).await
    }

    /// 面向同 `DataGroup` 多槽写合批的共识提交: 统一加迁槽门禁, 校验全部 `Slot` 归属并原子落盘.
    pub(crate) async fn commit_group_batch(
        &self,
        group_id: GroupId,
        slots: &[u16],
        batch: StorageBatch,
    ) -> Result<()> {
        if batch.is_empty() {
            return Ok(());
        }
        let _gates = self.migration.enter_slots_write(slots).await;
        {
            let snap = self.route_store.load();
            for &slot in slots {
                if let Some(entry) = snap.slot_entry(slot) {
                    if let SlotState::CuttingOver { target_group } = entry.state {
                        return Err(self.ask_or_tryagain_for_slot(slot, target_group));
                    }
                    if entry.group_id != group_id {
                        let lid = self.resolved_group_leader(&snap, entry.group_id);
                        return Err(self.not_leader_err_for_slot(slot, lid));
                    }
                }
            }
        }
        let raft = self
            .registry
            .get(group_id)
            .ok_or_else(|| Error::Cluster(format!("DataGroup {group_id} missing")))?;
        let first_slot = slots.first().copied().unwrap_or(0);
        raft.client_write(RaftPayload::DataBatch(batch.encode_bytes()))
            .await
            .map_err(|err| {
                crate::cluster::route::map_raft_write_err_for_slot(
                    &self.route_store,
                    self.node_id,
                    first_slot,
                    err,
                )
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
    fn ensure_write_leader_ready(&self, slot: u16, group_id: GroupId) -> Result<bool> {
        let raft = self
            .registry
            .get(group_id)
            .ok_or_else(|| Error::Cluster(format!("DataGroup {group_id} missing")))?;
        let (state, current_leader, term_applied) = {
            let metrics_rx = raft.metrics();
            let m = metrics_rx.borrow_watched();
            let applied = m.vote.is_committed()
                && m.last_applied
                    .is_some_and(|id| id.leader_id.term() == m.current_term);
            (m.state, m.current_leader, applied)
        };
        if state != RaftServerState::Leader || current_leader != Some(self.node_id) {
            return Err(self.not_leader_err_for_slot(slot, current_leader));
        }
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
    async fn ensure_linearizable_read_with_raft(
        &self,
        slot: u16,
        _group_id: GroupId,
        raft: &ClusterRaft,
    ) -> Result<()> {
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

    pub(crate) async fn ensure_linearizable_read_for_slot(
        &self,
        slot: u16,
        group_id: GroupId,
    ) -> Result<()> {
        let raft = self
            .registry
            .get(group_id)
            .ok_or_else(|| Error::Cluster(format!("DataGroup {group_id} missing")))?;
        self.ensure_linearizable_read_with_raft(slot, group_id, &raft)
            .await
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
        self.control.group_live_leader(group_id)
    }

    /// 优先采用本节点承载组的实时已提交 Leader (`Some(None)` 表示选主中, 不回退过期快照),
    /// 仅当本节点未承载该组时回退 `RouteSnapshot`.
    pub fn resolved_group_leader(&self, snap: &RouteSnapshot, group_id: GroupId) -> Option<NodeId> {
        self.control.resolve_group_leader(snap, group_id)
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
        add_cluster_node(&self.control, self.meta_voter_cap, ep).await
    }

    pub async fn remove_node(&self, node_id: NodeId) -> Result<()> {
        remove_cluster_node(&self.control, node_id).await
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
        schedule_rebalance(&self.control, self.replication_factor, drain_node).await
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
        match raft.metrics().borrow_watched().state {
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
        let ctx = crate::cluster::sync::SyncCtx::new(
            self.control.clone(),
            self.data_group_count,
            self.replication_factor,
            true,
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
