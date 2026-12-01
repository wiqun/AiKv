//! 在线 `SlotMigration` 编排器 (`MigrationManager`), 写门控排空 (`SlotWriteGate`) 与归属版本围栏 (`SlotOwnerFence`).

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use openraft::async_runtime::watch::WatchReceiver;
use openraft::raft::ReadPolicy;
use parking_lot::RwLock as SyncRwLock;
use rustc_hash::FxHashMap;
use tokio::sync::{Mutex as AsyncMutex, RwLock as AsyncRwLock, RwLockReadGuard};

use crate::cluster::node::ClusterRaft;
use crate::cluster::route::{MetaCommand, RouteSnapshot, RouteStore, SlotState};
use crate::cluster::rpc::{ChannelKind, RpcClientPool, RpcRequest, RpcResponse};
use crate::cluster::sync::propose_meta_via_leader;
use crate::cluster::types::{GroupId, NodeId, RaftPayload, SlotRangeSstBytes};
use crate::common::{Error, Result, SLOT_COUNT};
use crate::storage::{CfKind, DataDB, StorageOp, export_slot_range_to_ssts};

const MIGRATION_CHUNK_SLOTS: u16 = 64;
const WRITE_GATE_STRIPES: usize = 64;

/// 单次 `SlotMigration` 完成摘要.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MigrationSummary {
    pub slot_start: u16,
    pub slot_end: u16,
    pub source_group: GroupId,
    pub target_group: GroupId,
    pub route_version: u64,
}

/// 节点当前与历史 `SlotMigration` 状态快照.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MigrationStatus {
    pub active: bool,
    pub phase: String,
    pub slot_start: Option<u16>,
    pub slot_end: Option<u16>,
    pub source_group: Option<GroupId>,
    pub target_group: Option<GroupId>,
    pub completed_migrations: u64,
    pub failed_migrations: u64,
}

impl Default for MigrationStatus {
    fn default() -> Self {
        Self {
            active: false,
            phase: "idle".into(),
            slot_start: None,
            slot_end: None,
            source_group: None,
            target_group: None,
            completed_migrations: 0,
            failed_migrations: 0,
        }
    }
}

#[derive(Clone, Copy)]
struct SlotFenceEntry {
    owner_group: GroupId,
    version: u64,
}

/// 共享 `DataDB` 场景下的 `Slot` 归属版本围栏, 拦截延迟旧源组日志与乱序旧 SST 安装.
pub(crate) struct SlotOwnerFence {
    entries: SyncRwLock<Vec<SlotFenceEntry>>,
}

impl SlotOwnerFence {
    pub(crate) fn new() -> Self {
        Self {
            entries: SyncRwLock::new(vec![
                SlotFenceEntry {
                    owner_group: 0,
                    version: 0,
                };
                SLOT_COUNT as usize
            ]),
        }
    }

    pub(crate) fn sync_from_route(&self, route: &RouteSnapshot) {
        if route.version == 0 {
            return;
        }
        let mut guard = self.entries.write();
        for (slot, entry) in route.slots.iter().enumerate() {
            if entry.group_id > 0
                && let Some(cur) = guard.get_mut(slot)
                && route.version >= cur.version
            {
                cur.owner_group = entry.group_id;
                cur.version = route.version;
            }
        }
    }

    pub(crate) fn advance_range(
        &self,
        slot_start: u16,
        slot_end: u16,
        owner_group: GroupId,
        version: u64,
    ) {
        let mut guard = self.entries.write();
        let end = slot_end.min(SLOT_COUNT) as usize;
        for cur in guard.iter_mut().take(end).skip(slot_start as usize) {
            if version >= cur.version {
                cur.owner_group = owner_group;
                cur.version = version;
            }
        }
    }

    pub(crate) fn should_apply_op(&self, group_id: GroupId, op: &StorageOp) -> bool {
        let Some(slot) = op_single_slot(op) else {
            return true;
        };
        let guard = self.entries.read();
        !matches!(
            guard.get(slot as usize),
            Some(cur) if cur.owner_group != 0 && cur.owner_group != group_id
        )
    }

    pub(crate) fn should_install_sst(
        &self,
        group_id: GroupId,
        slot_start: u16,
        slot_end: u16,
        version: u64,
    ) -> bool {
        let guard = self.entries.read();
        let end = slot_end.min(SLOT_COUNT) as usize;
        for cur in guard.iter().take(end).skip(slot_start as usize) {
            if cur.owner_group != 0 && cur.owner_group != group_id && cur.version > version {
                return false;
            }
        }
        true
    }
}

fn op_single_slot(op: &StorageOp) -> Option<u16> {
    match op {
        StorageOp::Put { cf, key, .. } | StorageOp::Delete { cf, key }
            if *cf != CfKind::RaftMeta && key.len() >= 2 =>
        {
            Some(u16::from_be_bytes([key[0], key[1]]))
        }
        StorageOp::DeleteRange { cf, start, end }
            if *cf != CfKind::RaftMeta && start.len() >= 2 && end.len() >= 2 =>
        {
            let s = u16::from_be_bytes([start[0], start[1]]);
            let e = u16::from_be_bytes([end[0], end[1]]);
            (e == s.saturating_add(1)).then_some(s)
        }
        _ => None,
    }
}

/// 64 条带 `Slot` 写门控: 写提案持条带读锁, 迁槽切主导出前按升序写锁排空在途写入.
pub(crate) struct SlotWriteGate {
    stripes: [AsyncRwLock<()>; WRITE_GATE_STRIPES],
}

impl SlotWriteGate {
    pub(crate) fn new() -> Self {
        Self {
            stripes: std::array::from_fn(|_| AsyncRwLock::new(())),
        }
    }

    pub(crate) async fn enter_write(&self, slot: u16) -> RwLockReadGuard<'_, ()> {
        self.stripes[(slot as usize) % WRITE_GATE_STRIPES]
            .read()
            .await
    }

    pub(crate) async fn drain_range(&self, slot_start: u16, slot_end: u16) {
        let mut indices: Vec<usize> = (slot_start..slot_end.min(SLOT_COUNT))
            .map(|s| (s as usize) % WRITE_GATE_STRIPES)
            .collect();
        indices.sort_unstable();
        indices.dedup();
        for idx in indices {
            let _guard = self.stripes[idx].write().await;
        }
    }
}

/// 在线 `SlotMigration` 编排器.
pub(crate) struct MigrationManager {
    node_id: NodeId,
    data_db: Arc<DataDB>,
    snap_dir: PathBuf,
    route_store: RouteStore,
    groups: Arc<FxHashMap<GroupId, ClusterRaft>>,
    rpc_pool: Arc<RpcClientPool>,
    write_gate: SlotWriteGate,
    op_lock: AsyncMutex<()>,
    status: SyncRwLock<MigrationStatus>,
}

impl MigrationManager {
    pub(crate) fn new(
        node_id: NodeId,
        data_db: Arc<DataDB>,
        snap_dir: PathBuf,
        route_store: RouteStore,
        groups: Arc<FxHashMap<GroupId, ClusterRaft>>,
        rpc_pool: Arc<RpcClientPool>,
    ) -> Self {
        Self {
            node_id,
            data_db,
            snap_dir,
            route_store,
            groups,
            rpc_pool,
            write_gate: SlotWriteGate::new(),
            op_lock: AsyncMutex::new(()),
            status: SyncRwLock::new(MigrationStatus::default()),
        }
    }

    pub(crate) fn status(&self) -> MigrationStatus {
        self.status.read().clone()
    }

    pub(crate) async fn enter_slot_write(&self, slot: u16) -> RwLockReadGuard<'_, ()> {
        self.write_gate.enter_write(slot).await
    }

    pub(crate) async fn migrate_slot_range(
        &self,
        slot_start: u16,
        slot_end: u16,
        target_group: GroupId,
    ) -> Result<MigrationSummary> {
        let Ok(_op_guard) = self.op_lock.try_lock() else {
            return Err(Error::TryAgain(
                "another slot migration is in progress".into(),
            ));
        };
        let source_group = self.validate_migration_request(slot_start, slot_end, target_group)?;
        self.begin_status(slot_start, slot_end, source_group, target_group);

        let res = self
            .run_chunked_migration(slot_start, slot_end, source_group, target_group)
            .await;
        self.finish_status(res.is_ok());
        res
    }

    fn validate_migration_request(
        &self,
        slot_start: u16,
        slot_end: u16,
        target_group: GroupId,
    ) -> Result<GroupId> {
        if slot_start >= slot_end || slot_end > SLOT_COUNT {
            return Err(Error::Command("Invalid slot range for migration".into()));
        }
        let route = self.route_store.load();
        if route.version == 0 {
            return Err(Error::ClusterDown("cluster is initializing".into()));
        }
        let target_topo = route
            .groups
            .get(&target_group)
            .ok_or_else(|| Error::Command(format!("target group {target_group} not found")))?;
        if target_topo.leader.is_none() {
            return Err(Error::TryAgain(format!(
                "target group {target_group} has no leader"
            )));
        }
        let source_group = validate_source_slots(&route, slot_start, slot_end, target_group)?;
        let src_topo = route
            .groups
            .get(&source_group)
            .ok_or_else(|| Error::ClusterDown("source group missing".into()))?;
        if src_topo.leader.is_none() {
            return Err(Error::TryAgain(format!(
                "source group {source_group} has no leader"
            )));
        }
        Ok(source_group)
    }

    async fn run_chunked_migration(
        &self,
        slot_start: u16,
        slot_end: u16,
        source_group: GroupId,
        target_group: GroupId,
    ) -> Result<MigrationSummary> {
        let mut cursor = slot_start;
        let mut last_ver = self.route_store.load().version;
        while cursor < slot_end {
            let chunk_end = cursor.saturating_add(MIGRATION_CHUNK_SLOTS).min(slot_end);
            last_ver = self
                .migrate_single_chunk(cursor, chunk_end, source_group, target_group)
                .await?;
            cursor = chunk_end;
        }
        Ok(MigrationSummary {
            slot_start,
            slot_end,
            source_group,
            target_group,
            route_version: last_ver,
        })
    }

    async fn migrate_single_chunk(
        &self,
        c_start: u16,
        c_end: u16,
        source_group: GroupId,
        target_group: GroupId,
    ) -> Result<u64> {
        self.set_phase("migrating");
        let mig_ver = self
            .propose_meta_retry(MetaCommand::SetSlotRangeState {
                slot_start: c_start,
                slot_end: c_end,
                state: SlotState::Migrating { target_group },
            })
            .await?;
        self.wait_route_version(mig_ver).await?;

        self.set_phase("cutting_over");
        let cutover_ver = self
            .propose_meta_retry(MetaCommand::SetSlotRangeState {
                slot_start: c_start,
                slot_end: c_end,
                state: SlotState::CuttingOver { target_group },
            })
            .await?;

        self.set_phase("exporting");
        let sst = match self
            .export_from_source(source_group, c_start, c_end, cutover_ver)
            .await
        {
            Ok(sst) => sst,
            Err(err) => {
                self.rollback_stable(c_start, c_end).await;
                return Err(err);
            }
        };

        self.set_phase("installing");
        if let Err(err) = self.install_to_target(target_group, cutover_ver, sst).await {
            self.rollback_stable(c_start, c_end).await;
            return Err(err);
        }

        self.set_phase("committing");
        let commit_ver = self
            .propose_meta_retry(MetaCommand::CommitSlotRangeOwner {
                slot_start: c_start,
                slot_end: c_end,
                new_group: target_group,
            })
            .await?;
        self.wait_route_version(commit_ver).await?;

        self.set_phase("cleaning_up");
        self.cleanup_source_best_effort(source_group, c_start, c_end, target_group, commit_ver)
            .await;
        Ok(commit_ver)
    }

    async fn rollback_stable(&self, slot_start: u16, slot_end: u16) {
        let _ = self
            .propose_meta_retry(MetaCommand::SetSlotRangeState {
                slot_start,
                slot_end,
                state: SlotState::Stable,
            })
            .await;
    }

    async fn propose_meta_retry(&self, cmd: MetaCommand) -> Result<u64> {
        let mut last_err = Error::Cluster("propose_meta retry exhausted".into());
        for _ in 0..10 {
            match propose_meta_via_leader(
                self.node_id,
                &self.groups,
                &self.route_store,
                &self.rpc_pool,
                cmd.clone(),
            )
            .await
            {
                Ok(v) => return Ok(v),
                Err(Error::TryAgain(msg)) => last_err = Error::TryAgain(msg),
                Err(Error::Cluster(msg)) if msg.contains("forward") || msg.contains("leader") => {
                    last_err = Error::Cluster(msg);
                }
                Err(err) => return Err(err),
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        Err(last_err)
    }

    async fn wait_route_version(&self, target_ver: u64) -> Result<()> {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while self.route_store.load().version < target_ver {
            if tokio::time::Instant::now() >= deadline {
                return Err(Error::TryAgain("route version sync timeout".into()));
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        Ok(())
    }

    async fn export_from_source(
        &self,
        source_group: GroupId,
        slot_start: u16,
        slot_end: u16,
        min_route_version: u64,
    ) -> Result<SlotRangeSstBytes> {
        let leader = self.group_leader(source_group)?;
        if leader == self.node_id {
            return self
                .handle_export_slot_range(source_group, slot_start, slot_end, min_route_version)
                .await;
        }
        match self
            .rpc_pool
            .call(
                leader,
                ChannelKind::Snapshot,
                &RpcRequest::ExportSlotRange {
                    group_id: source_group,
                    slot_start,
                    slot_end,
                    min_route_version,
                },
            )
            .await?
        {
            RpcResponse::ExportSlotRange(Ok(sst)) => Ok(sst),
            RpcResponse::ExportSlotRange(Err(msg)) | RpcResponse::Err(msg) => {
                Err(Error::Cluster(msg))
            }
            _ => Err(Error::Cluster("unexpected ExportSlotRange response".into())),
        }
    }

    async fn install_to_target(
        &self,
        target_group: GroupId,
        migration_version: u64,
        sst: SlotRangeSstBytes,
    ) -> Result<()> {
        let leader = self.group_leader(target_group)?;
        if leader == self.node_id {
            return self
                .handle_install_migrated_slot(target_group, migration_version, sst)
                .await;
        }
        match self
            .rpc_pool
            .call(
                leader,
                ChannelKind::Snapshot,
                &RpcRequest::InstallMigratedSlot {
                    group_id: target_group,
                    migration_version,
                    sst,
                },
            )
            .await?
        {
            RpcResponse::InstallMigratedSlot(Ok(())) => Ok(()),
            RpcResponse::InstallMigratedSlot(Err(msg)) | RpcResponse::Err(msg) => {
                Err(Error::Cluster(msg))
            }
            _ => Err(Error::Cluster(
                "unexpected InstallMigratedSlot response".into(),
            )),
        }
    }

    async fn cleanup_source_best_effort(
        &self,
        source_group: GroupId,
        slot_start: u16,
        slot_end: u16,
        target_group: GroupId,
        migration_version: u64,
    ) {
        let Ok(leader) = self.group_leader(source_group) else {
            return;
        };
        if leader == self.node_id {
            let _ = self
                .handle_cleanup_migrated_slot(
                    source_group,
                    slot_start,
                    slot_end,
                    target_group,
                    migration_version,
                )
                .await;
            return;
        }
        let _ = self
            .rpc_pool
            .call(
                leader,
                ChannelKind::Snapshot,
                &RpcRequest::CleanupMigratedSlot {
                    group_id: source_group,
                    slot_start,
                    slot_end,
                    target_group,
                    migration_version,
                },
            )
            .await;
    }

    fn group_leader(&self, group_id: GroupId) -> Result<NodeId> {
        let route = self.route_store.load();
        if let Some(raft) = self.groups.get(&group_id)
            && let Some(lid) = raft.metrics().borrow_watched().current_leader
        {
            return Ok(lid);
        }
        route
            .groups
            .get(&group_id)
            .and_then(|g| g.leader)
            .ok_or_else(|| Error::TryAgain(format!("group {group_id} has no leader")))
    }

    pub(crate) async fn handle_export_slot_range(
        &self,
        group_id: GroupId,
        slot_start: u16,
        slot_end: u16,
        min_route_version: u64,
    ) -> Result<SlotRangeSstBytes> {
        self.wait_route_version(min_route_version).await?;
        let raft = self
            .groups
            .get(&group_id)
            .ok_or_else(|| Error::Cluster(format!("group {group_id} missing")))?;
        ensure_linearizable_read_raft(raft).await?;
        self.write_gate.drain_range(slot_start, slot_end).await;
        ensure_linearizable_read_raft(raft).await?;

        let db = Arc::clone(&self.data_db);
        let dir = self.snap_dir.join(format!(
            "mig-export-{group_id}-{slot_start}-{slot_end}-{min_route_version}"
        ));
        tokio::task::spawn_blocking(move || export_sst_bytes(&db, slot_start, slot_end, &dir))
            .await
            .map_err(|e| Error::Cluster(e.to_string()))?
    }

    pub(crate) async fn handle_install_migrated_slot(
        &self,
        group_id: GroupId,
        migration_version: u64,
        sst: SlotRangeSstBytes,
    ) -> Result<()> {
        let raft = self
            .groups
            .get(&group_id)
            .ok_or_else(|| Error::Cluster(format!("group {group_id} missing")))?;
        raft.client_write(RaftPayload::InstallSlotRange {
            migration_version,
            sst,
        })
        .await
        .map_err(|e| Error::Cluster(e.to_string()))?;
        Ok(())
    }

    pub(crate) async fn handle_cleanup_migrated_slot(
        &self,
        group_id: GroupId,
        slot_start: u16,
        slot_end: u16,
        target_group: GroupId,
        migration_version: u64,
    ) -> Result<()> {
        let raft = self
            .groups
            .get(&group_id)
            .ok_or_else(|| Error::Cluster(format!("group {group_id} missing")))?;
        raft.client_write(RaftPayload::PurgeMigratedSlot {
            slot_start,
            slot_end,
            target_group,
            migration_version,
        })
        .await
        .map_err(|e| Error::Cluster(e.to_string()))?;
        Ok(())
    }

    pub(crate) async fn dispatch_rpc(
        &self,
        req: RpcRequest,
    ) -> std::result::Result<RpcResponse, Box<RpcRequest>> {
        match req {
            RpcRequest::ExportSlotRange {
                group_id,
                slot_start,
                slot_end,
                min_route_version,
            } => Ok(RpcResponse::ExportSlotRange(
                self.handle_export_slot_range(group_id, slot_start, slot_end, min_route_version)
                    .await
                    .map_err(|e| e.to_string()),
            )),
            RpcRequest::InstallMigratedSlot {
                group_id,
                migration_version,
                sst,
            } => Ok(RpcResponse::InstallMigratedSlot(
                self.handle_install_migrated_slot(group_id, migration_version, sst)
                    .await
                    .map_err(|e| e.to_string()),
            )),
            RpcRequest::CleanupMigratedSlot {
                group_id,
                slot_start,
                slot_end,
                target_group,
                migration_version,
            } => Ok(RpcResponse::CleanupMigratedSlot(
                self.handle_cleanup_migrated_slot(
                    group_id,
                    slot_start,
                    slot_end,
                    target_group,
                    migration_version,
                )
                .await
                .map_err(|e| e.to_string()),
            )),
            other => Err(Box::new(other)),
        }
    }

    fn begin_status(&self, s: u16, e: u16, src: GroupId, dst: GroupId) {
        let mut st = self.status.write();
        st.active = true;
        st.phase = "migrating".into();
        st.slot_start = Some(s);
        st.slot_end = Some(e);
        st.source_group = Some(src);
        st.target_group = Some(dst);
    }

    fn set_phase(&self, phase: &str) {
        self.status.write().phase = phase.into();
    }

    fn finish_status(&self, ok: bool) {
        let mut st = self.status.write();
        st.active = false;
        st.phase = "idle".into();
        if ok {
            st.completed_migrations = st.completed_migrations.saturating_add(1);
        } else {
            st.failed_migrations = st.failed_migrations.saturating_add(1);
        }
    }
}

fn validate_source_slots(
    route: &RouteSnapshot,
    slot_start: u16,
    slot_end: u16,
    target_group: GroupId,
) -> Result<GroupId> {
    let mut source_group: Option<GroupId> = None;
    for slot in slot_start..slot_end {
        let entry = route
            .slot_entry(slot)
            .ok_or_else(|| Error::ClusterDown("slot out of range".into()))?;
        if entry.group_id == 0 {
            return Err(Error::ClusterDown("slot not assigned".into()));
        }
        if entry.state != SlotState::Stable {
            return Err(Error::TryAgain(format!("slot {slot} is not stable")));
        }
        if entry.group_id == target_group {
            return Err(Error::Command(format!(
                "slot {slot} already belongs to group {target_group}"
            )));
        }
        match source_group {
            None => source_group = Some(entry.group_id),
            Some(prev) if prev != entry.group_id => {
                return Err(Error::Command(
                    "all slots in range must belong to same source group".into(),
                ));
            }
            Some(_) => {}
        }
    }
    source_group.ok_or_else(|| Error::Command("empty slot range".into()))
}

async fn ensure_linearizable_read_raft(raft: &ClusterRaft) -> Result<()> {
    let linearizer = raft
        .get_local_read_linearizer(ReadPolicy::LeaseRead)
        .await
        .map_err(|e| Error::Cluster(e.to_string()))?;
    linearizer
        .try_await_ready(raft, Some(Duration::from_secs(3)))
        .await
        .map_err(|e| Error::Cluster(e.to_string()))?
        .map(|_| ())
        .map_err(|_| Error::TryAgain("linearizable read timeout".into()))
}

fn export_sst_bytes(
    db: &DataDB,
    slot_start: u16,
    slot_end: u16,
    dir: &std::path::Path,
) -> Result<SlotRangeSstBytes> {
    let _ = std::fs::remove_dir_all(dir);
    let exported = export_slot_range_to_ssts(db, slot_start, slot_end, dir)?;
    let meta_sst = match exported.meta_sst {
        Some(p) => Some(std::fs::read(p)?),
        None => None,
    };
    let subkey_sst = match exported.subkey_sst {
        Some(p) => Some(std::fs::read(p)?),
        None => None,
    };
    let _ = std::fs::remove_dir_all(dir);
    Ok(SlotRangeSstBytes {
        slot_start,
        slot_end,
        meta_sst,
        subkey_sst,
    })
}

#[cfg(test)]
#[path = "migration_tests.rs"]
mod tests;
