//! `DataGroup` 状态机 (`group_id = 1..=N`): 跨列族原子 `apply()` 与安全在线流式 SST `Snapshot`.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use futures_util::{Stream, TryStreamExt};
use openraft::storage::{EntryResponder, RaftSnapshotBuilder, RaftStateMachine};
use openraft::{EntryPayload, OptionalSend, Snapshot, SnapshotMeta, StoredMembership};
use serde::{Deserialize, Serialize};

use crate::cluster::meta_sm::MetaStateMachine;
use crate::cluster::migration::SlotOwnerFence;
use crate::cluster::route::RouteStore;
use crate::cluster::rpc::{ChannelKind, RpcClientPool, RpcRequest, RpcResponse};
use crate::cluster::snapshot_transfer::{
    SnapshotReceiver, StagedRangeFiles, StagedSnapshot, StagedSnapshotDir, file_len_and_crc32c,
};
use crate::cluster::types::{
    ClusterLogId, ClusterMembership, ClusterSnapshot, ClusterSnapshotMeta, ClusterTypeConfig,
    GroupId, NodeId, RaftPayload, RaftResponse, StagedMigrationManifest, decode_bin, encode_bin,
};
use crate::codec::{slot_range_bounds, slot_span_bounds};
use crate::common::{Result, SLOT_COUNT};
use crate::storage::{
    CfKind, DataDB, OwnedDataSnapshot, StorageBatch, StorageOp, StoreView,
    export_slot_range_from_view, install_slot_range_from_ssts,
};

static SNAP_BUILD_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Serialize, Deserialize)]
struct PersistedDataMeta {
    last_applied: Option<ClusterLogId>,
    last_membership: ClusterMembership,
}

pub(crate) fn data_meta_key(group_id: GroupId) -> Vec<u8> {
    format!("data:{group_id}:meta").into_bytes()
}

/// 在 `get_snapshot_builder()` 同步阶段钉死 `OwnedDataSnapshot` 与路由区间的构建器.
pub(crate) struct DataSnapshotBuilder {
    group_id: GroupId,
    snap_dir: PathBuf,
    last_applied: Option<ClusterLogId>,
    last_membership: ClusterMembership,
    db_snap: OwnedDataSnapshot,
    ranges: Vec<(u16, u16)>,
}

impl RaftSnapshotBuilder<ClusterTypeConfig> for DataSnapshotBuilder {
    type SnapshotData = StagedSnapshot;

    async fn build_snapshot(&mut self) -> std::result::Result<ClusterSnapshot, io::Error> {
        let seq = SNAP_BUILD_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = self.snap_dir.join(format!(
            "g{}-build-{}-{seq}",
            self.group_id,
            self.last_applied.map_or(0, |id| id.index())
        ));
        let db_snap = self.db_snap.clone();
        let ranges = self.ranges.clone();
        let staged_ranges =
            tokio::task::spawn_blocking(move || build_staged_sst_dir(&db_snap, &ranges, &dir))
                .await
                .map_err(io_err)??;
        let meta = SnapshotMeta {
            last_log_id: self.last_applied,
            last_membership: self.last_membership.clone(),
        };
        let staged = StagedSnapshot::DataDir(Arc::new(staged_ranges));
        Ok(Snapshot {
            meta,
            snapshot: staged,
        })
    }
}

/// `DataGroup` 状态机: 合并 `StorageBatch` 与 `RaftMetaCF` 单次原子提交, 复用安全流式 SST 快照管线.
pub(crate) struct DataStateMachine {
    node_id: NodeId,
    group_id: GroupId,
    db: Arc<DataDB>,
    route_store: RouteStore,
    slot_fence: Arc<SlotOwnerFence>,
    snap_dir: PathBuf,
    snap_receiver: Arc<SnapshotReceiver>,
    rpc_pool: Arc<RpcClientPool>,
    last_applied: Option<ClusterLogId>,
    last_membership: ClusterMembership,
    current_snap: Option<(ClusterSnapshotMeta, StagedSnapshot)>,
}

impl DataStateMachine {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn open(
        node_id: NodeId,
        group_id: GroupId,
        db: Arc<DataDB>,
        route_store: RouteStore,
        slot_fence: Arc<SlotOwnerFence>,
        snap_dir: PathBuf,
        snap_receiver: Arc<SnapshotReceiver>,
        rpc_pool: Arc<RpcClientPool>,
    ) -> Result<Self> {
        let persisted = match db.get_pinned(CfKind::RaftMeta, &data_meta_key(group_id))? {
            Some(raw) => Some(decode_bin::<PersistedDataMeta>(&raw)?),
            None => None,
        };
        let (last_applied, last_membership) = match persisted {
            Some(st) => (st.last_applied, st.last_membership),
            None => (None, StoredMembership::default()),
        };
        Ok(Self {
            node_id,
            group_id,
            db,
            route_store,
            slot_fence,
            snap_dir,
            snap_receiver,
            rpc_pool,
            last_applied,
            last_membership,
            current_snap: None,
        })
    }

    async fn apply_install_slot_range(
        &self,
        combined: &mut StorageBatch,
        migration_version: u64,
        manifest: StagedMigrationManifest,
    ) -> std::result::Result<(), io::Error> {
        if !combined.is_empty() {
            let pending = std::mem::take(combined);
            let db = Arc::clone(&self.db);
            tokio::task::spawn_blocking(move || db.apply_batch(&pending, false))
                .await
                .map_err(io_err)?
                .map_err(io_err)?;
        }
        if !self.slot_fence.should_install_sst(
            self.group_id,
            manifest.slot_start,
            manifest.slot_end,
            migration_version,
        ) {
            return Ok(());
        }
        let staged = match self.snap_receiver.get_migration(manifest.transfer_id) {
            Some(m) => m,
            None => {
                self.fetch_missing_migration_sst(&manifest).await?;
                self.snap_receiver
                    .get_migration(manifest.transfer_id)
                    .ok_or_else(|| {
                        io_err(format!(
                            "migration staged files missing after fetch for tid={}",
                            manifest.transfer_id
                        ))
                    })?
            }
        };
        let s_start = manifest.slot_start;
        let s_end = manifest.slot_end;
        let db = Arc::clone(&self.db);
        let dir_ref = Arc::clone(&staged.dir);
        tokio::task::spawn_blocking(move || {
            let meta_path = manifest
                .meta_file
                .as_ref()
                .map(|(n, _)| dir_ref.dir().join(n));
            let subkey_path = manifest
                .subkey_file
                .as_ref()
                .map(|(n, _)| dir_ref.dir().join(n));
            install_slot_range_from_ssts(
                &db,
                s_start,
                s_end,
                meta_path.as_deref(),
                subkey_path.as_deref(),
            )
            .map_err(io_err)
        })
        .await
        .map_err(io_err)??;
        self.slot_fence
            .advance_range(s_start, s_end, self.group_id, migration_version);
        Ok(())
    }

    async fn fetch_missing_migration_sst(
        &self,
        manifest: &StagedMigrationManifest,
    ) -> std::result::Result<(), io::Error> {
        let leader = self
            .route_store
            .load()
            .groups
            .get(&self.group_id)
            .and_then(|g| g.leader)
            .unwrap_or(manifest.leader_hint);
        if leader == self.node_id {
            return Err(io_err("cannot fetch migration sst from self"));
        }
        let req = RpcRequest::FetchMigrationSst {
            group_id: self.group_id,
            transfer_id: manifest.transfer_id,
            slot_start: manifest.slot_start,
            slot_end: manifest.slot_end,
            target_node: self.node_id,
        };
        for attempt in 0..3 {
            match self
                .rpc_pool
                .call(leader, ChannelKind::Snapshot, &req)
                .await
            {
                Ok(RpcResponse::FetchMigrationSst(Ok(()))) => return Ok(()),
                Ok(RpcResponse::FetchMigrationSst(Err(msg))) | Ok(RpcResponse::Err(msg)) => {
                    if attempt == 2 {
                        return Err(io_err(msg));
                    }
                }
                Ok(_) => {
                    if attempt == 2 {
                        return Err(io_err("unexpected FetchMigrationSst response"));
                    }
                }
                Err(e) => {
                    if attempt == 2 {
                        return Err(io_err(e));
                    }
                }
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        Err(io_err("fetch migration sst exhausted"))
    }

    async fn apply_payload(
        &mut self,
        log_id: ClusterLogId,
        payload: EntryPayload<RaftPayload, openraft::Membership<NodeId, openraft::BasicNode>>,
        combined: &mut StorageBatch,
        purge_unload_ranges: &mut Vec<(u16, u16)>,
    ) -> std::result::Result<bool, io::Error> {
        match payload {
            EntryPayload::Blank | EntryPayload::Normal(RaftPayload::Meta(_)) => Ok(false),
            EntryPayload::Normal(RaftPayload::DataBatch(raw)) => {
                let sub = StorageBatch::decode(&raw).map_err(io_err)?;
                for op in sub.ops() {
                    if self.slot_fence.should_apply_op(self.group_id, op) {
                        combined.push(op.clone());
                    }
                }
                Ok(false)
            }
            EntryPayload::Normal(RaftPayload::InstallSlotRange {
                migration_version,
                manifest,
            }) => {
                self.apply_install_slot_range(combined, migration_version, manifest)
                    .await?;
                Ok(true)
            }
            EntryPayload::Normal(RaftPayload::PurgeMigratedSlot {
                slot_start,
                slot_end,
                target_group,
                ..
            }) => {
                self.append_purge_ops(
                    combined,
                    slot_start,
                    slot_end,
                    target_group,
                    purge_unload_ranges,
                );
                Ok(false)
            }
            EntryPayload::Membership(mem) => {
                self.last_membership = StoredMembership::new(Some(log_id), mem);
                Ok(false)
            }
        }
    }

    fn append_purge_ops(
        &self,
        combined: &mut StorageBatch,
        slot_start: u16,
        slot_end: u16,
        target_group: GroupId,
        purge_unload_ranges: &mut Vec<(u16, u16)>,
    ) {
        let route = self.route_store.load();
        if route
            .groups
            .get(&target_group)
            .is_some_and(|g| g.members.contains(&self.node_id))
        {
            return;
        }
        let end = slot_end.min(SLOT_COUNT);
        let mut cur_start: Option<u16> = None;
        for slot in slot_start..end {
            let still_mine = route
                .slot_entry(slot)
                .and_then(|e| route.groups.get(&e.group_id))
                .is_some_and(|g| g.members.contains(&self.node_id));
            if !still_mine {
                if cur_start.is_none() {
                    cur_start = Some(slot);
                }
                let (start, Some(end_b)) = slot_range_bounds(slot) else {
                    continue;
                };
                combined.push(StorageOp::DeleteRange {
                    cf: CfKind::Meta,
                    start: start.to_vec(),
                    end: end_b.to_vec(),
                });
            } else if let Some(s) = cur_start.take() {
                purge_unload_ranges.push((s, slot));
            }
        }
        if let Some(s) = cur_start {
            purge_unload_ranges.push((s, end));
        }
    }
}

impl RaftStateMachine<ClusterTypeConfig> for DataStateMachine {
    type SnapshotData = StagedSnapshot;
    type SnapshotBuilder = DataSnapshotBuilder;

    async fn applied_state(
        &mut self,
    ) -> std::result::Result<(Option<ClusterLogId>, ClusterMembership), io::Error> {
        Ok((self.last_applied, self.last_membership.clone()))
    }

    async fn apply<Strm>(&mut self, mut entries: Strm) -> std::result::Result<(), io::Error>
    where
        Strm: Stream<Item = std::result::Result<EntryResponder<ClusterTypeConfig>, io::Error>>
            + Unpin
            + OptionalSend,
    {
        let mut combined = StorageBatch::new();
        let mut responders = Vec::new();
        let mut need_sync = false;
        let mut purge_unload_ranges = Vec::new();
        while let Some((entry, responder)) = entries.try_next().await? {
            self.last_applied = Some(entry.log_id);
            if self
                .apply_payload(
                    entry.log_id,
                    entry.payload,
                    &mut combined,
                    &mut purge_unload_ranges,
                )
                .await?
            {
                need_sync = true;
            }
            if let Some(r) = responder {
                responders.push(r);
            }
        }
        let meta_val = encode_bin(&PersistedDataMeta {
            last_applied: self.last_applied,
            last_membership: self.last_membership.clone(),
        })
        .map_err(io_err)?;
        combined.push(StorageOp::Put {
            cf: CfKind::RaftMeta,
            key: data_meta_key(self.group_id),
            value: meta_val,
        });
        let db = Arc::clone(&self.db);
        tokio::task::spawn_blocking(move || {
            db.apply_batch(&combined, need_sync)?;
            for (s, e) in purge_unload_ranges {
                let (begin_k, end_k) = slot_span_bounds(s, e);
                let _ = db.delete_files_in_range(CfKind::Meta, &begin_k, &end_k);
                let _ = db.delete_files_in_range(CfKind::Subkey, &begin_k, &end_k);
            }
            crate::common::Result::Ok(())
        })
        .await
        .map_err(io_err)?
        .map_err(io_err)?;
        for r in responders {
            r.send(RaftResponse::Ok);
        }
        Ok(())
    }

    async fn get_snapshot_builder(&mut self) -> Self::SnapshotBuilder {
        let ranges = self.route_store.load().group_slot_ranges(self.group_id);
        let db_snap = self.db.owned_snapshot();
        DataSnapshotBuilder {
            group_id: self.group_id,
            snap_dir: self.snap_dir.clone(),
            last_applied: self.last_applied,
            last_membership: self.last_membership.clone(),
            db_snap,
            ranges,
        }
    }

    async fn install_snapshot(
        &mut self,
        meta: &ClusterSnapshotMeta,
        snapshot: StagedSnapshot,
    ) -> std::result::Result<(), io::Error> {
        let StagedSnapshot::DataDir(ref dir_ref) = snapshot else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "expected DataDir StagedSnapshot",
            ));
        };
        let db = Arc::clone(&self.db);
        let dir_clone = Arc::clone(dir_ref);
        let meta_val = encode_bin(&PersistedDataMeta {
            last_applied: meta.last_log_id,
            last_membership: meta.last_membership.clone(),
        })
        .map_err(io_err)?;
        let meta_key = data_meta_key(self.group_id);
        tokio::task::spawn_blocking(move || {
            install_staged_dir(&db, &dir_clone, meta_key, meta_val)
        })
        .await
        .map_err(io_err)??;

        self.last_applied = meta.last_log_id;
        self.last_membership = meta.last_membership.clone();
        self.current_snap = Some((meta.clone(), snapshot));
        Ok(())
    }

    async fn get_current_snapshot(
        &mut self,
    ) -> std::result::Result<Option<ClusterSnapshot>, io::Error> {
        if let Some((m, s)) = &self.current_snap {
            return Ok(Some(Snapshot {
                meta: m.clone(),
                snapshot: s.clone(),
            }));
        }
        if self.last_applied.is_some() && self.route_store.load().version > 0 {
            let mut builder = self.get_snapshot_builder().await;
            let snap = builder.build_snapshot().await?;
            self.current_snap = Some((snap.meta.clone(), snap.snapshot.clone()));
            return Ok(Some(snap));
        }
        Ok(None)
    }
}

fn build_staged_sst_dir(
    view: &dyn StoreView,
    ranges: &[(u16, u16)],
    dir: &Path,
) -> io::Result<StagedSnapshotDir> {
    let _ = std::fs::remove_dir_all(dir);
    std::fs::create_dir_all(dir)?;
    let mut out = Vec::with_capacity(ranges.len());
    for &(slot_start, slot_end) in ranges {
        let sub_dir = dir.join(format!("tmp_{slot_start}_{slot_end}"));
        let exported =
            export_slot_range_from_view(view, slot_start, slot_end, &sub_dir).map_err(io_err)?;
        let meta_file = move_and_crc(
            &exported.meta_sst,
            dir,
            &format!("r_{slot_start}_{slot_end}_meta.sst"),
        )?;
        let subkey_file = move_and_crc(
            &exported.subkey_sst,
            dir,
            &format!("r_{slot_start}_{slot_end}_subkey.sst"),
        )?;
        let _ = std::fs::remove_dir_all(&sub_dir);
        out.push(StagedRangeFiles {
            slot_start,
            slot_end,
            meta_file,
            subkey_file,
        });
    }
    Ok(StagedSnapshotDir::new(dir.to_path_buf(), out))
}

fn move_and_crc(
    src: &Option<PathBuf>,
    dst_dir: &Path,
    name: &str,
) -> io::Result<Option<(String, u32)>> {
    let Some(p) = src else {
        return Ok(None);
    };
    let dst = dst_dir.join(name);
    std::fs::rename(p, &dst)?;
    let (_, crc) = file_len_and_crc32c(&dst).map_err(io_err)?;
    Ok(Some((name.to_string(), crc)))
}

fn install_staged_dir(
    db: &DataDB,
    staged: &StagedSnapshotDir,
    meta_key: Vec<u8>,
    meta_val: Vec<u8>,
) -> io::Result<()> {
    for r in staged.ranges() {
        let meta_path = r.meta_file.as_ref().map(|(n, _)| staged.dir().join(n));
        let subkey_path = r.subkey_file.as_ref().map(|(n, _)| staged.dir().join(n));
        install_slot_range_from_ssts(
            db,
            r.slot_start,
            r.slot_end,
            meta_path.as_deref(),
            subkey_path.as_deref(),
        )
        .map_err(io_err)?;
    }
    let mut batch = StorageBatch::new();
    batch.push(StorageOp::Put {
        cf: CfKind::RaftMeta,
        key: meta_key,
        value: meta_val,
    });
    db.apply_batch(&batch, true).map_err(io_err)
}

/// 统一 `MetaRaft` 与 `DataGroup` 状态机包装枚举, 供 `ClusterRaft` 共享使用.
pub(crate) enum GroupStateMachine {
    Meta(MetaStateMachine),
    Data(DataStateMachine),
}

/// 统一快照构建器枚举.
pub(crate) enum GroupSnapshotBuilder {
    Meta(MetaStateMachine),
    Data(DataSnapshotBuilder),
}

impl RaftSnapshotBuilder<ClusterTypeConfig> for GroupSnapshotBuilder {
    type SnapshotData = StagedSnapshot;

    async fn build_snapshot(&mut self) -> std::result::Result<ClusterSnapshot, io::Error> {
        match self {
            Self::Meta(m) => m.build_snapshot().await,
            Self::Data(d) => d.build_snapshot().await,
        }
    }
}

impl RaftStateMachine<ClusterTypeConfig> for GroupStateMachine {
    type SnapshotData = StagedSnapshot;
    type SnapshotBuilder = GroupSnapshotBuilder;

    async fn applied_state(
        &mut self,
    ) -> std::result::Result<(Option<ClusterLogId>, ClusterMembership), io::Error> {
        match self {
            Self::Meta(m) => m.applied_state().await,
            Self::Data(d) => d.applied_state().await,
        }
    }

    async fn apply<Strm>(&mut self, entries: Strm) -> std::result::Result<(), io::Error>
    where
        Strm: Stream<Item = std::result::Result<EntryResponder<ClusterTypeConfig>, io::Error>>
            + Unpin
            + OptionalSend,
    {
        match self {
            Self::Meta(m) => m.apply(entries).await,
            Self::Data(d) => d.apply(entries).await,
        }
    }

    async fn get_snapshot_builder(&mut self) -> Self::SnapshotBuilder {
        match self {
            Self::Meta(m) => GroupSnapshotBuilder::Meta(m.get_snapshot_builder().await),
            Self::Data(d) => GroupSnapshotBuilder::Data(d.get_snapshot_builder().await),
        }
    }

    async fn install_snapshot(
        &mut self,
        meta: &ClusterSnapshotMeta,
        snapshot: StagedSnapshot,
    ) -> std::result::Result<(), io::Error> {
        match self {
            Self::Meta(m) => m.install_snapshot(meta, snapshot).await,
            Self::Data(d) => d.install_snapshot(meta, snapshot).await,
        }
    }

    async fn get_current_snapshot(
        &mut self,
    ) -> std::result::Result<Option<ClusterSnapshot>, io::Error> {
        match self {
            Self::Meta(m) => m.get_current_snapshot().await,
            Self::Data(d) => d.get_current_snapshot().await,
        }
    }
}

fn io_err(err: impl std::fmt::Display) -> io::Error {
    io::Error::other(err.to_string())
}

#[cfg(test)]
#[path = "data_sm_tests.rs"]
mod tests;
