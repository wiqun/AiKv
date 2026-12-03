//! 在线 `SlotMigration` 编排器 (`MigrationManager`), 写门控排空 (`SlotWriteGate`) 与归属版本围栏 (`SlotOwnerFence`).

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use openraft::async_runtime::watch::WatchReceiver;
use openraft::error::{LinearizableReadError, RaftError};
use parking_lot::RwLock as SyncRwLock;
use tokio::sync::{Mutex as AsyncMutex, RwLockReadGuard};

use crate::cluster::group_registry::GroupRegistry;
use crate::cluster::node::{ClusterRaft, lease_or_read_index_option};
use crate::cluster::route::{MetaCommand, RouteSnapshot, RouteStore, SlotState};
use crate::cluster::rpc::{ChannelKind, RpcClientPool, RpcRequest, RpcResponse};
pub(crate) use crate::cluster::slot_fence::SlotOwnerFence;
use crate::cluster::slot_fence::SlotWriteGate;
use crate::cluster::snapshot_transfer::{
    MigrationPushReq, SnapshotReceiver, StagedRangeFiles, file_len_and_crc32c, push_migration_files,
};
use crate::cluster::sync::propose_meta_via_leader;
use crate::cluster::types::{GroupId, NodeId, RaftPayload, StagedMigrationManifest};
use crate::common::{Error, Result, SLOT_COUNT};
use crate::storage::{DataDB, export_slot_range_to_ssts};

const MIGRATION_CHUNK_SLOTS: u16 = 64;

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

/// 在线 `SlotMigration` 编排器.
pub(crate) struct MigrationManager {
    node_id: NodeId,
    data_db: Arc<DataDB>,
    snap_dir: PathBuf,
    snap_receiver: Arc<SnapshotReceiver>,
    route_store: RouteStore,
    registry: Arc<GroupRegistry>,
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
        snap_receiver: Arc<SnapshotReceiver>,
        route_store: RouteStore,
        registry: Arc<GroupRegistry>,
        rpc_pool: Arc<RpcClientPool>,
    ) -> Self {
        Self {
            node_id,
            data_db,
            snap_dir,
            snap_receiver,
            route_store,
            registry,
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
        if target_topo.pending_change.is_some() {
            return Err(Error::TryAgain(format!(
                "target group {target_group} membership change in progress"
            )));
        }
        let source_group = validate_source_slots(&route, slot_start, slot_end, target_group)?;
        let src_topo = route
            .groups
            .get(&source_group)
            .ok_or_else(|| Error::ClusterDown("source group missing".into()))?;
        if src_topo.pending_change.is_some() {
            return Err(Error::TryAgain(format!(
                "source group {source_group} membership change in progress"
            )));
        }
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

        self.export_and_install_chunk(c_start, c_end, source_group, target_group, cutover_ver)
            .await?;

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

    async fn export_and_install_chunk(
        &self,
        c_start: u16,
        c_end: u16,
        source_group: GroupId,
        target_group: GroupId,
        cutover_ver: u64,
    ) -> Result<()> {
        let target_members: Vec<NodeId> = self
            .route_store
            .load()
            .groups
            .get(&target_group)
            .map(|g| g.members.iter().copied().collect())
            .unwrap_or_default();
        self.set_phase("exporting");
        let manifest = match self
            .export_from_source(
                source_group,
                target_group,
                target_members,
                c_start,
                c_end,
                cutover_ver,
            )
            .await
        {
            Ok(m) => m,
            Err(err) => {
                self.rollback_stable(c_start, c_end).await;
                return Err(err);
            }
        };
        self.set_phase("installing");
        if let Err(err) = self
            .install_to_target(target_group, cutover_ver, manifest)
            .await
        {
            self.rollback_stable(c_start, c_end).await;
            return Err(err);
        }
        Ok(())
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
                &self.registry,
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
        target_group: GroupId,
        target_members: Vec<NodeId>,
        slot_start: u16,
        slot_end: u16,
        min_route_version: u64,
    ) -> Result<StagedMigrationManifest> {
        let leader = self.group_leader(source_group)?;
        if leader == self.node_id {
            return self
                .handle_export_slot_range(
                    source_group,
                    target_group,
                    target_members,
                    slot_start,
                    slot_end,
                    min_route_version,
                )
                .await;
        }
        match self
            .rpc_pool
            .call(
                leader,
                ChannelKind::Snapshot,
                &RpcRequest::ExportSlotRange {
                    group_id: source_group,
                    target_group,
                    target_members,
                    slot_start,
                    slot_end,
                    min_route_version,
                },
            )
            .await?
        {
            RpcResponse::ExportSlotRange(Ok(m)) => Ok(m),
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
        manifest: StagedMigrationManifest,
    ) -> Result<()> {
        let leader = self.group_leader(target_group)?;
        if leader == self.node_id {
            return self
                .handle_install_migrated_slot(target_group, migration_version, manifest)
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
                    manifest,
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
        if let Some(raft) = self.registry.get(group_id)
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
        target_group: GroupId,
        target_members: Vec<NodeId>,
        slot_start: u16,
        slot_end: u16,
        min_route_version: u64,
    ) -> Result<StagedMigrationManifest> {
        self.wait_route_version(min_route_version).await?;
        let raft = self
            .registry
            .get(group_id)
            .ok_or_else(|| Error::Cluster(format!("group {group_id} missing")))?;
        ensure_linearizable_read_raft(&raft).await?;
        self.write_gate.drain_range(slot_start, slot_end).await;
        ensure_linearizable_read_raft(&raft).await?;

        let transfer_id = self.snap_receiver.alloc_transfer_id(self.node_id);
        let dir = self.snap_dir.join(format!("mig-export-{transfer_id}"));
        let db = Arc::clone(&self.data_db);
        let dir_c = dir.clone();
        let (ranges, total_bytes) = tokio::task::spawn_blocking(move || {
            export_flat_migration_dir(&db, slot_start, slot_end, &dir_c)
        })
        .await
        .map_err(|e| Error::Cluster(e.to_string()))??;

        for &member in &target_members {
            if member != self.node_id {
                let _ = push_migration_files(
                    &self.rpc_pool,
                    MigrationPushReq {
                        target: member,
                        group_id: target_group,
                        migration_version: min_route_version,
                        slot_start,
                        slot_end,
                        transfer_id,
                        dir: &dir,
                        ranges: &ranges,
                    },
                )
                .await;
            }
        }

        let target_leader = self.group_leader(target_group).unwrap_or(self.node_id);
        let r0 = ranges.first();
        let manifest = StagedMigrationManifest {
            slot_start,
            slot_end,
            transfer_id,
            leader_hint: target_leader,
            meta_file: r0.and_then(|r| r.meta_file.clone()),
            subkey_file: r0.and_then(|r| r.subkey_file.clone()),
        };
        if target_members.contains(&self.node_id) {
            self.snap_receiver.stage_local_migration(
                transfer_id,
                target_group,
                min_route_version,
                dir,
                ranges,
                total_bytes,
            );
        } else {
            let _ = std::fs::remove_dir_all(&dir);
        }
        Ok(manifest)
    }

    pub(crate) async fn handle_install_migrated_slot(
        &self,
        group_id: GroupId,
        migration_version: u64,
        manifest: StagedMigrationManifest,
    ) -> Result<()> {
        let raft = self
            .registry
            .get(group_id)
            .ok_or_else(|| Error::Cluster(format!("group {group_id} missing")))?;
        raft.client_write(RaftPayload::InstallSlotRange {
            migration_version,
            manifest,
        })
        .await
        .map_err(|e| Error::Cluster(e.to_string()))?;
        let _ = raft.trigger().snapshot().await;
        self.snap_receiver
            .prune_migrations(group_id, migration_version);
        Ok(())
    }

    pub(crate) async fn handle_fetch_migration_sst(
        &self,
        group_id: GroupId,
        transfer_id: u64,
        slot_start: u16,
        slot_end: u16,
        target_node: NodeId,
    ) -> Result<()> {
        if let Some(retained) = self.snap_receiver.get_migration(transfer_id) {
            return push_migration_files(
                &self.rpc_pool,
                MigrationPushReq {
                    target: target_node,
                    group_id,
                    migration_version: retained.migration_version,
                    slot_start,
                    slot_end,
                    transfer_id,
                    dir: retained.dir.dir(),
                    ranges: retained.dir.ranges(),
                },
            )
            .await;
        }
        let dir = self
            .snap_dir
            .join(format!("mig-fallback-{transfer_id}-{target_node}"));
        let db = Arc::clone(&self.data_db);
        let dir_c = dir.clone();
        let (ranges, _) = tokio::task::spawn_blocking(move || {
            export_flat_migration_dir(&db, slot_start, slot_end, &dir_c)
        })
        .await
        .map_err(|e| Error::Cluster(e.to_string()))??;
        let res = push_migration_files(
            &self.rpc_pool,
            MigrationPushReq {
                target: target_node,
                group_id,
                migration_version: 0,
                slot_start,
                slot_end,
                transfer_id,
                dir: &dir,
                ranges: &ranges,
            },
        )
        .await;
        let _ = std::fs::remove_dir_all(&dir);
        if let Some(raft) = self.registry.get(group_id) {
            let _ = raft.trigger().snapshot().await;
        }
        res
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
            .registry
            .get(group_id)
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
        .get_local_read_linearizer(lease_or_read_index_option())
        .await
        .map_err(|err| match err {
            RaftError::APIError(LinearizableReadError::QuorumNotEnough(e)) => {
                Error::TryAgain(format!("migration quorum not ready: {e}"))
            }
            other => Error::Cluster(other.to_string()),
        })?;
    linearizer
        .try_await_ready(raft, Some(Duration::from_secs(3)))
        .await
        .map_err(|e| Error::Cluster(e.to_string()))?
        .map(|_| ())
        .map_err(|_| Error::TryAgain("linearizable read timeout".into()))
}

fn export_flat_migration_dir(
    db: &DataDB,
    slot_start: u16,
    slot_end: u16,
    dir: &Path,
) -> Result<(Vec<StagedRangeFiles>, usize)> {
    let _ = std::fs::remove_dir_all(dir);
    std::fs::create_dir_all(dir)?;
    let tmp = dir.join("raw");
    let exported = export_slot_range_to_ssts(db, slot_start, slot_end, &tmp)?;
    let mut total_bytes = 0usize;
    let meta_file = move_flat_sst(
        &exported.meta_sst,
        dir,
        &format!("r_{slot_start}_{slot_end}_meta.sst"),
        &mut total_bytes,
    )?;
    let subkey_file = move_flat_sst(
        &exported.subkey_sst,
        dir,
        &format!("r_{slot_start}_{slot_end}_subkey.sst"),
        &mut total_bytes,
    )?;
    let _ = std::fs::remove_dir_all(&tmp);
    Ok((
        vec![StagedRangeFiles {
            slot_start,
            slot_end,
            meta_file,
            subkey_file,
        }],
        total_bytes,
    ))
}

fn move_flat_sst(
    src: &Option<PathBuf>,
    dst_dir: &Path,
    name: &str,
    total_bytes: &mut usize,
) -> Result<Option<(String, u32)>> {
    let Some(p) = src else {
        return Ok(None);
    };
    let dst = dst_dir.join(name);
    std::fs::rename(p, &dst)?;
    let (len, crc) = file_len_and_crc32c(&dst)?;
    *total_bytes = total_bytes.saturating_add(len as usize);
    Ok(Some((name.to_string(), crc)))
}

#[cfg(test)]
#[path = "migration_tests.rs"]
mod tests;
