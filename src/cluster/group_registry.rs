//! 动态共识组注册表 (`GroupRegistry`): 统一托管 `ReadyDriver` 与 `NodeSharedWal` 生命周期.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use arc_swap::{ArcSwap, Guard};
use rustc_hash::FxHashMap;
use tokio::sync::Mutex as AsyncMutex;

use crate::cluster::consensus::GroupHandle;
use crate::cluster::durable_barrier::DurableApplyBarrier;
use crate::cluster::migration::SlotOwnerFence;
use crate::cluster::ready_driver::{
    META_SM_KEY, ReadyDriver, ReadyDriverDeps, persist_ready_snapshot_to_db, ready_data_meta_key,
};
use crate::cluster::ready_net::ReadyNetDispatcher;
use crate::cluster::route::{RouteStore, plan_initial_group_members};
use crate::cluster::rpc::RpcClientPool;
use crate::cluster::shared_wal::{NodeSharedWal, SharedWalMetrics, WalWriteOp};
use crate::cluster::snapshot_ready::ReadySnapshotMeta;
use crate::cluster::snapshot_transfer::{SnapshotReceiver, StagedSnapshot};
use crate::cluster::types::{GroupId, META_GROUP_ID, NodeId, RaftLogMetrics};
use crate::common::{ClusterConfig, ClusterPeerConfig, Error, Result};
use crate::storage::{
    CfKind, DataDB, StorageBatch, StorageOp, append_slot_range_deletes, unload_slot_ranges_ssts,
};

pub(crate) struct GroupRegistryConfig {
    pub(crate) data_db: Arc<DataDB>,
    pub(crate) route_store: RouteStore,
    pub(crate) slot_fence: Arc<SlotOwnerFence>,
    pub(crate) barrier: DurableApplyBarrier,
    pub(crate) ready_driver: Arc<ReadyDriver>,
    pub(crate) raft_sync_log: bool,
    pub(crate) raft_log_async_sync_interval_ms: u64,
}

/// 持有运行中全部共识组句柄与 `ReadyDriver` 的动态注册表.
pub(crate) struct GroupRegistry {
    cfg: GroupRegistryConfig,
    groups: ArcSwap<FxHashMap<GroupId, GroupHandle>>,
    lifecycle_mu: AsyncMutex<()>,
}

impl GroupRegistry {
    pub(crate) async fn start_meta_only(cfg: GroupRegistryConfig) -> Result<Self> {
        let meta_h = GroupHandle::from_ready(cfg.ready_driver.add_group(META_GROUP_ID).await?);
        let mut map = FxHashMap::default();
        map.insert(META_GROUP_ID, meta_h);
        Ok(Self {
            cfg,
            groups: ArcSwap::from_pointee(map),
            lifecycle_mu: AsyncMutex::new(()),
        })
    }

    pub(crate) fn deliver_ready_msgs(&self, msgs: Vec<crate::cluster::raft_core::RaftWireMsg>) {
        self.cfg.ready_driver.deliver_inbound(msgs);
    }

    /// 供 `rpc_router.rs` 在 `ReadyFullSnapshot` 完成 `DataDB` 安装后同步提交 WAL 并推进 `RaftCore`.
    pub(crate) async fn install_ready_snapshot(
        &self,
        meta: ReadySnapshotMeta,
        staged: StagedSnapshot,
    ) -> Result<()> {
        self.cfg
            .ready_driver
            .snapshot_precheck(meta.group_id, meta.leader_term)?;
        let route = persist_ready_snapshot_to_db(
            &self.cfg.data_db,
            &self.cfg.route_store,
            &self.cfg.slot_fence,
            Some(&self.cfg.barrier),
            &meta,
            staged,
            META_SM_KEY.to_vec(),
            ready_data_meta_key(meta.group_id),
        )
        .await?;
        self.cfg
            .ready_driver
            .install_committed_snapshot(meta, route)
            .await
    }

    pub(crate) fn fill_ready_raft_log_metrics(&self, m: &mut RaftLogMetrics) {
        let wm = self.wal_metrics();
        m.wal_written_bytes = wm.total_bytes_written;
        m.meta_forced_syncs = wm.meta_forced_syncs;
        m.unsynced_append_batches = wm.unsynced_batches;
        m.async_sync_count = wm.async_sync_count;
        m.async_sync_failures = wm.async_sync_failures;
        m.raft_sync_log = self.cfg.raft_sync_log;
        m.raft_log_async_sync_interval_ms = self.cfg.raft_log_async_sync_interval_ms;
        let bs = self.cfg.barrier.stats();
        m.barrier_flush_batches = bs.flush_batches;
        m.barrier_flush_failures = bs.flush_failures;
        m.barrier_pending_purges = bs.pending_purges;
        m.barrier_max_applied_durable_lag = bs.max_applied_durable_lag;
    }

    pub(crate) fn wal_metrics(&self) -> SharedWalMetrics {
        self.cfg.ready_driver.wal().metrics_snapshot()
    }

    pub(crate) fn ready_net_stats(&self) -> (u64, u64) {
        self.cfg.ready_driver.net_stats()
    }

    pub(crate) fn get(&self, gid: GroupId) -> Option<GroupHandle> {
        self.groups.load().get(&gid).cloned()
    }

    pub(crate) fn snapshot(&self) -> Guard<Arc<FxHashMap<GroupId, GroupHandle>>> {
        self.groups.load()
    }

    pub(crate) fn group_ids(&self) -> Vec<GroupId> {
        let mut ids: Vec<GroupId> = self.groups.load().keys().copied().collect();
        ids.sort_unstable();
        ids
    }

    pub(crate) async fn ensure_group(&self, gid: GroupId) -> Result<GroupHandle> {
        if let Some(existing) = self.get(gid) {
            return Ok(existing);
        }
        let _guard = self.lifecycle_mu.lock().await;
        if let Some(existing) = self.get(gid) {
            return Ok(existing);
        }
        let handle = GroupHandle::from_ready(self.cfg.ready_driver.add_group(gid).await?);
        let cur = self.groups.load();
        let mut next = (**cur).clone();
        next.insert(gid, handle.clone());
        self.groups.store(Arc::new(next));
        Ok(handle)
    }

    pub(crate) async fn remove_group(
        &self,
        gid: GroupId,
        purge_slot_ranges: &[(u16, u16)],
    ) -> Result<()> {
        if gid == META_GROUP_ID {
            return Err(Error::Cluster("cannot remove MetaRaft".into()));
        }
        let _guard = self.lifecycle_mu.lock().await;
        {
            let cur = self.groups.load();
            if cur.contains_key(&gid) {
                let mut next = (**cur).clone();
                next.remove(&gid);
                self.groups.store(Arc::new(next));
            }
        }
        self.cfg.ready_driver.remove_group(gid).await;
        if self.cfg.data_db.wal_disabled() {
            let _ = self.cfg.barrier.flush_group_latest(gid);
        }
        let _ = self
            .cfg
            .ready_driver
            .wal()
            .append_batch(&[WalWriteOp::PurgeGroupAll { group_id: gid }], true);
        cleanup_group_data(&self.cfg.data_db, gid, purge_slot_ranges).await
    }

    pub(crate) async fn shutdown_all(&self) -> Result<()> {
        self.cfg.ready_driver.shutdown();
        Ok(())
    }
}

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
            key: ready_data_meta_key(gid),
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

pub(crate) struct ClusterInfra {
    pub(crate) route_store: RouteStore,
    pub(crate) rpc_pool: Arc<RpcClientPool>,
    pub(crate) slot_fence: Arc<SlotOwnerFence>,
    pub(crate) snap_dir: PathBuf,
    pub(crate) snap_receiver: Arc<SnapshotReceiver>,
    pub(crate) ready_driver: Arc<ReadyDriver>,
}

pub(crate) fn init_cluster_infra(
    cfg: &ClusterConfig,
    data_db: &Arc<DataDB>,
    snapshot_logs: u64,
    barrier: DurableApplyBarrier,
) -> Result<ClusterInfra> {
    let route_store = RouteStore::new(crate::cluster::route::RouteSnapshot::new_empty());
    let slot_fence = Arc::new(SlotOwnerFence::new());
    let rpc_pool = Arc::new(RpcClientPool::with_route_store(
        route_store.clone(),
        Duration::from_millis(cfg.rpc_connect_timeout_ms),
        Duration::from_millis(cfg.rpc_request_timeout_ms),
    ));
    let snap_dir = PathBuf::from(&cfg.raft_log_dir).join("snapshots");
    std::fs::create_dir_all(&snap_dir)?;
    let snap_receiver = Arc::new(SnapshotReceiver::new(snap_dir.join("recv")));
    let wal_dir = PathBuf::from(&cfg.raft_log_dir).join("shared_wal");
    let seg_bytes = if cfg.raft_wal_preallocate_bytes == 0 {
        8 * 1024 * 1024
    } else {
        cfg.raft_wal_preallocate_bytes.min(8 * 1024 * 1024)
    };
    let wal = Arc::new(NodeSharedWal::open(
        wal_dir,
        cfg.raft_sync_log,
        cfg.raft_log_async_sync_interval_ms,
        seg_bytes,
        Some(barrier.clone()),
    )?);
    let rt_handle = tokio::runtime::Handle::current();
    let net = ReadyNetDispatcher::new(Arc::clone(&rpc_pool), rt_handle.clone());
    let mut driver_cfg = cfg.clone();
    driver_cfg.snapshot_logs_threshold = snapshot_logs;
    let driver = ReadyDriver::start(
        &driver_cfg,
        ReadyDriverDeps {
            data_db: Arc::clone(data_db),
            wal,
            route_store: route_store.clone(),
            slot_fence: Arc::clone(&slot_fence),
            rpc_pool: Arc::clone(&rpc_pool),
            snap_dir: snap_dir.clone(),
            snap_receiver: Arc::clone(&snap_receiver),
            net,
            barrier: Some(barrier),
            runtime_handle: rt_handle,
        },
    )?;
    Ok(ClusterInfra {
        route_store,
        rpc_pool,
        slot_fence,
        snap_dir,
        snap_receiver,
        ready_driver: Arc::new(driver),
    })
}
