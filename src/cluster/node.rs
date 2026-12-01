//! 集群节点编排器 (`ClusterNode`): 管理 `MetaRaft`, `DataGroup`, 心跳聚合与跨节点 `Pub/Sub`.

use std::collections::BTreeMap;
use std::io::Cursor;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use openraft::async_runtime::watch::WatchReceiver;
use openraft::raft::ReadPolicy;
use openraft::vote::RaftLeaderId;
use openraft::{BasicNode, Config, ServerState as RaftServerState, Snapshot, SnapshotPolicy};
use parking_lot::RwLock as SyncRwLock;
use rustc_hash::FxHashMap;
use tokio::sync::{Mutex as AsyncMutex, watch};
use tokio::task::JoinHandle;

use crate::cluster::append_worker::AppendWorkerPool;
use crate::cluster::batcher::AppendBatcher;
use crate::cluster::data_sm::{DataStateMachine, GroupStateMachine};
use crate::cluster::meta_sm::MetaStateMachine;
use crate::cluster::network::GroupNetworkFactory;
use crate::cluster::raft_log_db::RaftLogDB;
use crate::cluster::route::{MetaCommand, RouteSnapshot, RouteStore};
use crate::cluster::rpc::{
    ChannelKind, RpcClientPool, RpcFuture, RpcHandler, RpcRequest, RpcResponse, RpcServer,
};
use crate::cluster::sync::{
    SyncCtx, leader_sync_loop, map_raft_read_err_for_slot, map_raft_write_err_for_slot,
    propose_meta_via_leader,
};
use crate::cluster::types::{
    AppendReply, ClusterTypeConfig, GroupId, GroupRole, META_GROUP_ID, NodeEndpoint, NodeId,
    RaftPayload, RaftResponse, data_group_id,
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
    initial_peers: Arc<SyncRwLock<Vec<NodeEndpoint>>>,
    runtime: AsyncMutex<Option<NodeRuntime>>,
}

struct NodeRpcHandler {
    groups: Arc<FxHashMap<GroupId, ClusterRaft>>,
    append_workers: Arc<AppendWorkerPool>,
    pubsub: Arc<PubSubHub>,
    route_store: RouteStore,
}

impl RpcHandler for NodeRpcHandler {
    fn handle(self: Arc<Self>, req: RpcRequest) -> RpcFuture {
        if let RpcRequest::AppendEntries { group_id, rpc } = req {
            return self.append_workers.enqueue(group_id, rpc);
        }
        Box::pin(
            async move { dispatch_rpc(&self.groups, &self.pubsub, &self.route_store, req).await },
        )
    }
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
        let ctx = GroupSpawnCtx {
            node_id,
            data_group_count: cfg.data_group_count,
            raft_cfg,
            data_db: &data_db,
            log_db: &log_db,
            route_store: &route_store,
            rpc_pool: &rpc_pool,
            batcher: &batcher,
            snap_dir: &snap_dir,
        };
        let groups = Arc::new(spawn_all_groups(ctx).await?);
        let initial_peers = Arc::new(SyncRwLock::new(Vec::new()));
        let sync_ctx = SyncCtx {
            node_id,
            data_group_count: cfg.data_group_count,
            auto_balance_leaders: cfg.auto_balance_leaders,
            groups: Arc::clone(&groups),
            route_store: route_store.clone(),
            rpc_pool: Arc::clone(&rpc_pool),
            initial_peers: Arc::clone(&initial_peers),
        };
        let rt =
            start_runtime(raft_bind_addr, cfg.heartbeat_interval_ms, sync_ctx, &pubsub).await?;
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
        let mut nodes_map = BTreeMap::new();
        let mut raft_nodes = BTreeMap::new();
        for ep in &peers {
            nodes_map.insert(ep.node_id, ep.clone());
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
        let initial_route = RouteSnapshot::new_uniform(nodes_map, self.data_group_count);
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

    /// 面向客户端 `Slot` 的共识写提案, 自动映射 `ForwardToLeader` 为 `MOVED`/`TRYAGAIN`.
    pub async fn propose_data_batch_for_slot(
        &self,
        slot: u16,
        group_id: GroupId,
        batch: StorageBatch,
    ) -> Result<()> {
        let raft = self
            .groups
            .get(&group_id)
            .ok_or_else(|| Error::Cluster(format!("DataGroup {group_id} missing")))?;
        raft.client_write(RaftPayload::DataBatch(batch.encode()))
            .await
            .map_err(|err| map_raft_write_err_for_slot(&self.route_store, slot, err))?;
        Ok(())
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
        let snap = self.route_store.load();
        if let Some(lid) = leader_id
            && lid != self.node_id
            && let Some(ep) = snap.nodes.get(&lid)
        {
            return Error::Moved {
                slot,
                addr: ep.client_addr.clone(),
            };
        }
        Error::TryAgain("group leader election in progress".into())
    }

    /// 基于 `OpenRaft 0.10.2` `LeaseRead` 确保本地线性一致读.
    pub async fn ensure_linearizable_read(&self, group_id: GroupId) -> Result<()> {
        let raft = self
            .groups
            .get(&group_id)
            .ok_or_else(|| Error::Cluster(format!("DataGroup {group_id} missing")))?;
        let linearizer = raft
            .get_local_read_linearizer(ReadPolicy::LeaseRead)
            .await
            .map_err(raft_err)?;
        linearizer
            .try_await_ready(raft, Some(Duration::from_secs(3)))
            .await
            .map_err(raft_err)?
            .map_err(|_| Error::Cluster("linearizable read timeout".into()))?;
        Ok(())
    }

    /// 面向客户端 `Slot` 的线性一致读校验, 自动映射 `ForwardToLeader` 为 `MOVED`/`TRYAGAIN`.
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
            .get_local_read_linearizer(ReadPolicy::LeaseRead)
            .await
            .map_err(|err| map_raft_read_err_for_slot(&self.route_store, slot, err))?;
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

    pub async fn stop(&self) -> Result<()> {
        let Some(rt) = self.runtime.lock().await.take() else {
            return Ok(());
        };
        let _ = rt.shutdown_tx.send(true);
        self.rpc_pool.shutdown();
        rt.append_workers.shutdown().await;
        let _ = rt.heartbeat_task.await;
        let _ = rt.leader_sync_task.await;
        for raft in self.groups.values() {
            let _ = raft.shutdown().await;
        }
        rt.rpc_server.shutdown().await;
        self.log_db.flush()?;
        Ok(())
    }

    pub async fn shutdown(self) -> Result<()> {
        self.stop().await
    }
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
                for raft in groups.values() {
                    let _ = raft.trigger().heartbeat().await;
                }
            }
        }
    }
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
    rpc_pool: &'a Arc<RpcClientPool>,
    batcher: &'a AppendBatcher,
    snap_dir: &'a Path,
}

async fn start_runtime(
    raft_bind_addr: &str,
    heartbeat_interval_ms: u64,
    sync_ctx: SyncCtx,
    pubsub: &Arc<PubSubHub>,
) -> Result<NodeRuntime> {
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let append_workers = Arc::new(AppendWorkerPool::start(&sync_ctx.groups, &shutdown_rx));
    let handler: Arc<dyn RpcHandler> = Arc::new(NodeRpcHandler {
        groups: Arc::clone(&sync_ctx.groups),
        append_workers: Arc::clone(&append_workers),
        pubsub: Arc::clone(pubsub),
        route_store: sync_ctx.route_store.clone(),
    });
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
    let meta_sm = MetaStateMachine::open(Arc::clone(ctx.data_db), ctx.route_store.clone())?;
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
            gid,
            Arc::clone(ctx.data_db),
            ctx.route_store.clone(),
            ctx.snap_dir.to_path_buf(),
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

async fn dispatch_rpc(
    groups: &FxHashMap<GroupId, ClusterRaft>,
    pubsub: &PubSubHub,
    route_store: &RouteStore,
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
    }
}

fn raft_err(err: impl std::fmt::Display) -> Error {
    Error::Cluster(err.to_string())
}
