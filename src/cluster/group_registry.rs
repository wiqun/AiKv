//! 动态共识组注册表 (`GroupRegistry`): 管理 `MetaRaft` 与 `DataGroup` 实例的按需启停与离组清理.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use arc_swap::{ArcSwap, Guard};
use rustc_hash::FxHashMap;
use tokio::sync::{Mutex as AsyncMutex, watch};

use crate::cluster::append_worker::AppendWorkerPool;
use crate::cluster::batcher::AppendBatcher;
use crate::cluster::data_sm::{
    DataStateMachine, GroupStateMachine, data_membership_key, data_meta_key,
};
use crate::cluster::durable_barrier::DurableApplyBarrier;
use crate::cluster::meta_sm::MetaStateMachine;
use crate::cluster::migration::SlotOwnerFence;
use crate::cluster::network::GroupNetworkFactory;
use crate::cluster::node::ClusterRaft;
use crate::cluster::raft_log_db::RaftLogDB;
use crate::cluster::route::{RouteSnapshot, RouteStore, plan_initial_group_members};
use crate::cluster::rpc::RpcClientPool;
use crate::cluster::snapshot_transfer::SnapshotReceiver;
use crate::cluster::types::{GroupId, META_GROUP_ID, NodeId};
use crate::common::{ClusterConfig, ClusterPeerConfig, Error, Result};
use crate::storage::{
    CfKind, DataDB, StorageBatch, StorageOp, append_slot_range_deletes, unload_slot_ranges_ssts,
};

pub(crate) fn build_raft_config(
    cfg: &ClusterConfig,
    snapshot_logs: u64,
) -> Result<Arc<openraft::Config>> {
    let raw = openraft::Config {
        heartbeat_interval: cfg.heartbeat_interval_ms,
        enable_heartbeat: false,
        election_timeout_min: cfg.election_timeout_min_ms,
        election_timeout_max: cfg.election_timeout_max_ms,
        enable_pre_vote: Some(true),
        enable_local_lease_read: Some(true),
        snapshot_policy: openraft::SnapshotPolicy::LogsSinceLast(snapshot_logs),
        max_in_snapshot_log_to_keep: 64,
        ..Default::default()
    };
    raw.validate()
        .map(Arc::new)
        .map_err(|e| Error::Config(format!("invalid openraft config: {e}")))
}

pub(crate) struct GroupRegistryConfig {
    pub(crate) node_id: NodeId,
    pub(crate) raft_cfg: Arc<openraft::Config>,
    pub(crate) data_db: Arc<DataDB>,
    pub(crate) log_db: Arc<RaftLogDB>,
    pub(crate) route_store: RouteStore,
    pub(crate) slot_fence: Arc<SlotOwnerFence>,
    pub(crate) rpc_pool: Arc<RpcClientPool>,
    pub(crate) batcher: AppendBatcher,
    pub(crate) snap_dir: PathBuf,
    pub(crate) snap_receiver: Arc<SnapshotReceiver>,
    pub(crate) barrier: DurableApplyBarrier,
}

/// 持有运行中全部共识组句柄与 `AppendWorkerPool` 的动态注册表.
pub(crate) struct GroupRegistry {
    cfg: GroupRegistryConfig,
    groups: ArcSwap<FxHashMap<GroupId, ClusterRaft>>,
    append_workers: Arc<AppendWorkerPool>,
    lifecycle_mu: AsyncMutex<()>,
}

impl GroupRegistry {
    pub(crate) async fn start_meta_only(
        cfg: GroupRegistryConfig,
        shutdown_rx: watch::Receiver<bool>,
    ) -> Result<Self> {
        let meta_sm = MetaStateMachine::open(
            Arc::clone(&cfg.data_db),
            cfg.route_store.clone(),
            Arc::clone(&cfg.slot_fence),
        )?;
        let meta_raft =
            spawn_raft_group(&cfg, META_GROUP_ID, GroupStateMachine::Meta(meta_sm)).await?;
        let append_workers = Arc::new(AppendWorkerPool::new(shutdown_rx));
        append_workers
            .add_group(META_GROUP_ID, meta_raft.clone())
            .await;
        let mut map = FxHashMap::default();
        map.insert(META_GROUP_ID, meta_raft);
        Ok(Self {
            cfg,
            groups: ArcSwap::from_pointee(map),
            append_workers,
            lifecycle_mu: AsyncMutex::new(()),
        })
    }

    pub(crate) fn get(&self, gid: GroupId) -> Option<ClusterRaft> {
        self.groups.load().get(&gid).cloned()
    }

    pub(crate) fn snapshot(&self) -> Guard<Arc<FxHashMap<GroupId, ClusterRaft>>> {
        self.groups.load()
    }

    pub(crate) fn append_workers(&self) -> &Arc<AppendWorkerPool> {
        &self.append_workers
    }

    #[allow(dead_code)]
    pub(crate) fn group_ids(&self) -> Vec<GroupId> {
        self.groups.load().keys().copied().collect()
    }

    pub(crate) async fn ensure_group(&self, gid: GroupId) -> Result<ClusterRaft> {
        if let Some(existing) = self.get(gid) {
            return Ok(existing);
        }
        let _guard = self.lifecycle_mu.lock().await;
        if let Some(existing) = self.get(gid) {
            return Ok(existing);
        }
        if gid == META_GROUP_ID {
            return Err(Error::Cluster("MetaRaft already initialized".into()));
        }
        let data_sm = DataStateMachine::open_with_barrier(
            self.cfg.node_id,
            gid,
            Arc::clone(&self.cfg.data_db),
            self.cfg.route_store.clone(),
            Arc::clone(&self.cfg.slot_fence),
            self.cfg.snap_dir.clone(),
            Arc::clone(&self.cfg.snap_receiver),
            Arc::clone(&self.cfg.rpc_pool),
            Some(self.cfg.barrier.clone()),
        )?;
        let raft = spawn_raft_group(&self.cfg, gid, GroupStateMachine::Data(data_sm)).await?;
        self.append_workers.add_group(gid, raft.clone()).await;
        let mut next = (**self.groups.load()).clone();
        next.insert(gid, raft.clone());
        self.groups.store(Arc::new(next));
        Ok(raft)
    }

    #[allow(dead_code)]
    pub(crate) async fn remove_group(
        &self,
        gid: GroupId,
        purge_slot_ranges: &[(u16, u16)],
    ) -> Result<()> {
        if gid == META_GROUP_ID {
            return Err(Error::Cluster("cannot remove MetaRaft".into()));
        }
        let _guard = self.lifecycle_mu.lock().await;
        let removed = {
            let cur = self.groups.load();
            if let Some(r) = cur.get(&gid).cloned() {
                let mut next = (**cur).clone();
                next.remove(&gid);
                self.groups.store(Arc::new(next));
                Some(r)
            } else {
                None
            }
        };
        if let Some(raft) = removed {
            let _ = raft.shutdown().await;
        }
        self.append_workers.remove_group(gid).await;
        self.cfg.log_db.purge_group_all(gid).await?;
        cleanup_group_data(&self.cfg.data_db, gid, purge_slot_ranges).await
    }

    pub(crate) async fn shutdown_all(&self) -> Result<()> {
        let snap = self.groups.load();
        for raft in snap.values() {
            let _ = raft.shutdown().await;
        }
        self.append_workers.shutdown().await;
        Ok(())
    }
}

async fn spawn_raft_group(
    cfg: &GroupRegistryConfig,
    gid: GroupId,
    sm: GroupStateMachine,
) -> Result<ClusterRaft> {
    let log_store = cfg.log_db.group_log_store(gid);
    let network = GroupNetworkFactory::new(gid, Arc::clone(&cfg.rpc_pool), cfg.batcher.clone());
    openraft::Raft::new(
        cfg.node_id,
        Arc::clone(&cfg.raft_cfg),
        network,
        log_store,
        sm,
    )
    .await
    .map_err(|e| Error::Cluster(e.to_string()))
}

#[allow(dead_code)]
async fn cleanup_group_data(
    db: &Arc<DataDB>,
    gid: GroupId,
    purge_slot_ranges: &[(u16, u16)],
) -> Result<()> {
    let db_c = Arc::clone(db);
    let ranges = purge_slot_ranges.to_vec();
    tokio::task::spawn_blocking(move || {
        let mut batch = StorageBatch::new();
        batch.push(StorageOp::Delete {
            cf: CfKind::RaftMeta,
            key: data_meta_key(gid),
        });
        batch.push(StorageOp::Delete {
            cf: CfKind::RaftMeta,
            key: data_membership_key(gid),
        });
        append_slot_range_deletes(&mut batch, &ranges, true);
        db_c.apply_batch(&batch, true)?;
        if db_c.wal_disabled() {
            db_c.flush_all_cfs()?;
        }
        unload_slot_ranges_ssts(&db_c, &ranges);
        Ok(())
    })
    .await
    .map_err(|e| Error::Cluster(e.to_string()))?
}

pub(crate) async fn mount_initial_groups(
    registry: &GroupRegistry,
    route_store: &RouteStore,
    node_id: NodeId,
    data_group_count: u16,
    replication_factor: u16,
    peers: &[ClusterPeerConfig],
    join: bool,
) -> Result<()> {
    let snap = route_store.load();
    if snap.version == 0 {
        if join || peers.is_empty() {
            return Ok(());
        }
        let mut sorted_ids: Vec<NodeId> = peers.iter().map(|p| u64::from(p.node_id)).collect();
        sorted_ids.sort_unstable();
        sorted_ids.dedup();
        let placement =
            plan_initial_group_members(&sorted_ids, data_group_count, replication_factor);
        for (gid, members) in placement {
            if members.contains(&node_id) {
                registry.ensure_group(gid).await?;
            }
        }
        return Ok(());
    }
    for (&gid, topo) in &snap.groups {
        let should_mount = topo.members.contains(&node_id)
            || topo
                .pending_change
                .as_ref()
                .is_some_and(|c| c.add_node == Some(node_id));
        if should_mount {
            registry.ensure_group(gid).await?;
        }
    }
    Ok(())
}

pub(crate) type ClusterInfra = (
    Arc<RaftLogDB>,
    RouteStore,
    Arc<RpcClientPool>,
    AppendBatcher,
    PathBuf,
    Arc<openraft::Config>,
);

pub(crate) fn init_cluster_infra(
    cfg: &ClusterConfig,
    data_db: &DataDB,
    snapshot_logs: u64,
    barrier: DurableApplyBarrier,
) -> Result<ClusterInfra> {
    let log_db = Arc::new(RaftLogDB::open_with_barrier_and_fs(
        &cfg.raft_log_dir,
        cfg,
        Some(Arc::clone(data_db.table_cache())),
        Some(barrier),
        Some(data_db.file_system()),
    )?);
    let route_store = RouteStore::new(RouteSnapshot::new_empty());
    let rpc_pool = Arc::new(RpcClientPool::with_route_store(
        route_store.clone(),
        Duration::from_millis(cfg.rpc_connect_timeout_ms),
        Duration::from_millis(cfg.rpc_request_timeout_ms),
    ));
    let batcher = AppendBatcher::spawn(Arc::clone(&rpc_pool));
    let snap_dir = PathBuf::from(&cfg.raft_log_dir).join("snapshots");
    let raft_cfg = build_raft_config(cfg, snapshot_logs)?;
    Ok((log_db, route_store, rpc_pool, batcher, snap_dir, raft_cfg))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::time::Duration;

    use openraft::BasicNode;
    use openraft::async_runtime::watch::WatchReceiver;
    use openraft::raft::AppendEntriesRequest;
    use openraft::storage::RaftLogStorage;
    use tempfile::TempDir;

    use super::*;
    use crate::cluster::route::RouteSnapshot;
    use crate::cluster::rpc::RpcResponse;
    use crate::cluster::types::{ClusterTypeConfig, RaftPayload, data_group_id};
    use crate::common::{AiKvConfig, ClusterConfig};
    use crate::storage::StoreView;

    #[tokio::test]
    async fn group_registry_dynamic_ensure_remove_and_cleanup() {
        let data_dir = TempDir::new().expect("data tmp");
        let log_dir = TempDir::new().expect("log tmp");
        let mut cfg = AiKvConfig::for_testing();
        cfg.storage.data_dir = data_dir.path().to_string_lossy().into_owned();
        cfg.cluster = ClusterConfig {
            enabled: true,
            node_id: 1,
            raft_log_dir: log_dir.path().to_string_lossy().into_owned(),
            ..ClusterConfig::default()
        };
        let data_db = Arc::new(DataDB::open(data_dir.path(), &cfg.storage).expect("open db"));
        let log_db = Arc::new(
            RaftLogDB::open(&cfg.cluster.raft_log_dir, &cfg.cluster, None).expect("open log_db"),
        );
        let route_store = RouteStore::new(RouteSnapshot::new_empty());
        let rpc_pool = Arc::new(RpcClientPool::with_route_store(
            route_store.clone(),
            Duration::from_secs(1),
            Duration::from_secs(1),
        ));
        let batcher = AppendBatcher::spawn(Arc::clone(&rpc_pool));
        let snap_dir = log_dir.path().join("snapshots");
        let snap_receiver = Arc::new(SnapshotReceiver::new(snap_dir.join("recv")));
        let raft_cfg = Arc::new(openraft::Config::default().validate().expect("raft cfg"));
        let (_stx, srx) = watch::channel(false);

        let reg = GroupRegistry::start_meta_only(
            GroupRegistryConfig {
                node_id: 1,
                raft_cfg,
                data_db: Arc::clone(&data_db),
                log_db: Arc::clone(&log_db),
                route_store,
                slot_fence: Arc::new(SlotOwnerFence::new()),
                rpc_pool: Arc::clone(&rpc_pool),
                batcher,
                snap_dir,
                snap_receiver,
                barrier: DurableApplyBarrier::new(Arc::clone(&data_db), false),
            },
            srx,
        )
        .await
        .expect("start meta only");

        let gid = data_group_id(0);
        assert!(reg.get(META_GROUP_ID).is_some());
        assert!(reg.get(gid).is_none());

        let r1 = reg.ensure_group(gid).await.expect("ensure gid");
        let r2 = reg.ensure_group(gid).await.expect("idempotent ensure");
        assert_eq!(
            r1.metrics().borrow_watched().id,
            r2.metrics().borrow_watched().id
        );

        let mut nodes = BTreeMap::new();
        nodes.insert(1, BasicNode::new("127.0.0.1:0"));
        r1.initialize(nodes).await.expect("init single group");

        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while r1.metrics().borrow_watched().current_leader != Some(1) {
            assert!(tokio::time::Instant::now() < deadline, "leader timeout");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        let key = vec![0u8, 0, b'k'];
        let mut batch = StorageBatch::new();
        batch.push(StorageOp::Put {
            cf: CfKind::Meta,
            key: key.clone(),
            value: b"v1".to_vec(),
        });
        r1.client_write(RaftPayload::DataBatch(batch.encode_bytes()))
            .await
            .expect("write slot 0");

        assert!(
            data_db
                .snapshot()
                .get_pinned(CfKind::Meta, &key)
                .expect("get")
                .is_some()
        );
        assert!(
            data_db
                .snapshot()
                .get_pinned(CfKind::RaftMeta, &data_meta_key(gid))
                .expect("meta")
                .is_some()
        );

        reg.remove_group(gid, &[(0, 1024)])
            .await
            .expect("remove group");

        assert!(reg.get(gid).is_none());
        let resp = reg
            .append_workers()
            .enqueue(
                gid,
                AppendEntriesRequest::<ClusterTypeConfig> {
                    vote: openraft::Vote::new(1, 1),
                    prev_log_id: None,
                    entries: Vec::new(),
                    leader_commit: None,
                },
            )
            .await;
        assert!(matches!(resp, RpcResponse::Err(ref m) if m.contains("unknown group")));
        assert!(
            data_db
                .snapshot()
                .get_pinned(CfKind::Meta, &key)
                .expect("get after")
                .is_none()
        );
        assert!(
            data_db
                .snapshot()
                .get_pinned(CfKind::RaftMeta, &data_meta_key(gid))
                .expect("meta after")
                .is_none()
        );
        assert!(
            data_db
                .snapshot()
                .get_pinned(CfKind::RaftMeta, &data_membership_key(gid))
                .expect("membership after")
                .is_none()
        );
        let mut store = log_db.group_log_store(gid);
        let state = store.get_log_state().await.expect("log state");
        assert!(state.last_log_id.is_none());

        reg.shutdown_all().await.expect("shutdown all");
        rpc_pool.shutdown();
    }
}
