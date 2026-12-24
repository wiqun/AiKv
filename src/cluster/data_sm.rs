//! `DataGroup` 状态机 (`group_id = 1..=N`): 跨列族原子 `apply()` 与安全在线流式 SST `Snapshot`.

use std::io;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use bytes::Bytes;
use futures_util::{Stream, TryStreamExt};
use openraft::storage::{EntryResponder, RaftSnapshotBuilder, RaftStateMachine};
use openraft::{EntryPayload, OptionalSend, Snapshot, SnapshotMeta, StoredMembership};
use parking_lot::Mutex as SyncMutex;

use crate::cluster::durable_barrier::DurableApplyBarrier;
use crate::cluster::meta_sm::MetaStateMachine;
use crate::cluster::migration::SlotOwnerFence;
use crate::cluster::route::RouteStore;
use crate::cluster::rpc::{ChannelKind, RpcClientPool, RpcRequest, RpcResponse};
use crate::cluster::snapshot_transfer::{
    SnapshotReceiver, StagedRangeFiles, StagedSnapshot, StagedSnapshotDir,
};
use crate::cluster::types::{
    ClusterLogId, ClusterMembership, ClusterSnapshot, ClusterSnapshotMeta, ClusterTypeConfig,
    GroupId, NodeId, RaftPayload, RaftResponse, StagedMigrationManifest, decode_bin, encode_bin,
};
use crate::common::{Result, SLOT_COUNT};
use crate::storage::{
    CacheInvalidation, CfKind, DataDB, EncodedStorageOp, OwnedDataSnapshot, StorageBatch,
    StorageOp, StoreView, append_slot_range_deletes, export_slot_ranges_staged,
    install_slot_range_from_ssts, unload_slot_ranges_ssts,
};

static SNAP_BUILD_SEQ: AtomicU64 = AtomicU64::new(1);

/// 单次 Raft apply 写入批的操作数与字节数上限, 防止长流场景在内存中累积完整 `WriteBatch`.
const APPLY_BATCH_MAX_OPS: usize = 8192;
const APPLY_BATCH_MAX_BYTES: usize = 8 * 1024 * 1024;

pub(crate) fn data_meta_key(group_id: GroupId) -> Vec<u8> {
    format!("data:{group_id}:meta").into_bytes()
}

pub(crate) fn data_membership_key(group_id: GroupId) -> Vec<u8> {
    format!("data:{group_id}:membership").into_bytes()
}

/// 在 `get_snapshot_builder()` 同步阶段钉死 `OwnedDataSnapshot` 与路由区间的构建器.
pub(crate) struct DataSnapshotBuilder {
    group_id: GroupId,
    snap_dir: PathBuf,
    last_applied: Option<ClusterLogId>,
    last_membership: ClusterMembership,
    db_snap: OwnedDataSnapshot,
    ranges: Vec<(u16, u16)>,
    current_snap: Arc<SyncMutex<Option<(ClusterSnapshotMeta, StagedSnapshot)>>>,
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
        let staged_ranges = tokio::task::spawn_blocking(move || {
            let (files, _) = export_slot_ranges_staged(&db_snap, &ranges, &dir).map_err(io_err)?;
            let mapped = files
                .into_iter()
                .map(|r| StagedRangeFiles {
                    slot_start: r.slot_start,
                    slot_end: r.slot_end,
                    meta_file: r.meta_file,
                    subkey_file: r.subkey_file,
                })
                .collect();
            Ok::<_, io::Error>(StagedSnapshotDir::new(dir, mapped))
        })
        .await
        .map_err(io_err)??;
        let meta = SnapshotMeta {
            last_log_id: self.last_applied,
            last_membership: self.last_membership.clone(),
        };
        let staged = StagedSnapshot::DataDir(Arc::new(staged_ranges));
        *self.current_snap.lock() = Some((meta.clone(), staged.clone()));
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
    meta_key: Bytes,
    membership_key: Bytes,
    last_applied: Option<ClusterLogId>,
    last_membership: ClusterMembership,
    current_snap: Arc<SyncMutex<Option<(ClusterSnapshotMeta, StagedSnapshot)>>>,
    barrier: Option<DurableApplyBarrier>,
}

impl DataStateMachine {
    #[cfg(test)]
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
        Self::open_with_barrier(
            node_id,
            group_id,
            db,
            route_store,
            slot_fence,
            snap_dir,
            snap_receiver,
            rpc_pool,
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn open_with_barrier(
        node_id: NodeId,
        group_id: GroupId,
        db: Arc<DataDB>,
        route_store: RouteStore,
        slot_fence: Arc<SlotOwnerFence>,
        snap_dir: PathBuf,
        snap_receiver: Arc<SnapshotReceiver>,
        rpc_pool: Arc<RpcClientPool>,
        barrier: Option<DurableApplyBarrier>,
    ) -> Result<Self> {
        let meta_key = data_meta_key(group_id);
        let membership_key = data_membership_key(group_id);
        let last_applied: Option<ClusterLogId> = match db.get_pinned(CfKind::RaftMeta, &meta_key)? {
            Some(raw) => decode_bin(&raw)?,
            None => None,
        };
        let last_membership: ClusterMembership =
            match db.get_pinned(CfKind::RaftMeta, &membership_key)? {
                Some(raw) => decode_bin(&raw)?,
                None => StoredMembership::default(),
            };
        if let Some(barrier) = &barrier {
            barrier.note_group_applied(group_id, last_applied, Some(last_membership.clone()));
        }
        Ok(Self {
            node_id,
            group_id,
            db,
            route_store,
            slot_fence,
            snap_dir,
            snap_receiver,
            rpc_pool,
            meta_key: Bytes::from(meta_key),
            membership_key: Bytes::from(membership_key),
            last_applied,
            last_membership,
            current_snap: Arc::new(SyncMutex::new(None)),
            barrier,
        })
    }

    async fn apply_install_slot_range(
        &self,
        wb: &mut aidb::WriteBatch,
        cache_inv: &mut Vec<CacheInvalidation>,
        migration_version: u64,
        manifest: StagedMigrationManifest,
    ) -> std::result::Result<(), io::Error> {
        if !wb.is_empty() {
            let pending = std::mem::replace(wb, self.db.new_write_batch(16));
            let pending_inv = std::mem::take(cache_inv);
            let db = Arc::clone(&self.db);
            tokio::task::spawn_blocking(move || {
                db.write_raw_batch_with_invalidation(pending, false, &pending_inv)
            })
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

    async fn flush_durable_group(&self) -> std::result::Result<(), io::Error> {
        if !self.db.wal_disabled() {
            return Ok(());
        }
        if let Some(barrier) = self.barrier.clone() {
            let group_id = self.group_id;
            tokio::task::spawn_blocking(move || barrier.flush_group_latest(group_id))
                .await
                .map_err(io_err)?
                .map_err(io_err)
        } else {
            let db = Arc::clone(&self.db);
            tokio::task::spawn_blocking(move || db.flush_all_cfs())
                .await
                .map_err(io_err)?
                .map_err(io_err)
        }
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
        wb: &mut aidb::WriteBatch,
        cache_inv: &mut Vec<CacheInvalidation>,
        purge_unload_ranges: &mut Vec<(u16, u16)>,
        membership_changed: &mut bool,
    ) -> std::result::Result<bool, io::Error> {
        match payload {
            EntryPayload::Blank | EntryPayload::Normal(RaftPayload::Meta(_)) => Ok(false),
            EntryPayload::Normal(RaftPayload::DataBatch(raw)) => {
                let cache_enabled = self.db.hot_cache_enabled();
                StorageBatch::visit_encoded_bytes(&raw, |op| {
                    if self
                        .slot_fence
                        .should_apply_slot(self.group_id, op.single_slot())
                    {
                        if cache_enabled {
                            record_encoded_invalidation(cache_inv, &op);
                        }
                        self.db.push_encoded_op(wb, op);
                    }
                })
                .map_err(io_err)?;
                Ok(false)
            }
            EntryPayload::Normal(RaftPayload::InstallSlotRange {
                migration_version,
                manifest,
            }) => {
                self.apply_install_slot_range(wb, cache_inv, migration_version, manifest)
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
                    wb,
                    cache_inv,
                    slot_start,
                    slot_end,
                    target_group,
                    purge_unload_ranges,
                );
                Ok(false)
            }
            EntryPayload::Membership(mem) => {
                self.last_membership = StoredMembership::new(Some(log_id), mem);
                *membership_changed = true;
                Ok(false)
            }
        }
    }

    fn append_purge_ops(
        &self,
        wb: &mut aidb::WriteBatch,
        cache_inv: &mut Vec<CacheInvalidation>,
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
        let mut new_ranges = Vec::new();
        for slot in slot_start..end {
            let still_mine = route
                .slot_entry(slot)
                .and_then(|e| route.groups.get(&e.group_id))
                .is_some_and(|g| g.members.contains(&self.node_id));
            if !still_mine {
                if cur_start.is_none() {
                    cur_start = Some(slot);
                }
            } else if let Some(s) = cur_start.take() {
                new_ranges.push((s, slot));
            }
        }
        if let Some(s) = cur_start {
            new_ranges.push((s, end));
        }
        let mut deletes = StorageBatch::new();
        append_slot_range_deletes(&mut deletes, &new_ranges, false);
        let cache_enabled = self.db.hot_cache_enabled();
        for op in deletes.into_ops() {
            if cache_enabled {
                cache_inv.push(CacheInvalidation::ClearCf(op_cf(&op)));
            }
            self.db.push_storage_op(wb, op);
        }
        purge_unload_ranges.extend(new_ranges);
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
        let mut wb = self.db.new_write_batch(4);
        let mut cache_inv: Vec<CacheInvalidation> = Vec::new();
        let mut responders = Vec::new();
        let mut need_sync = false;
        let mut membership_changed = false;
        let mut purge_unload_ranges = Vec::new();
        let deferred_meta = self.db.wal_disabled() && self.barrier.is_some();
        while let Some((entry, responder)) = entries.try_next().await? {
            self.last_applied = Some(entry.log_id);
            if self
                .apply_payload(
                    entry.log_id,
                    entry.payload,
                    &mut wb,
                    &mut cache_inv,
                    &mut purge_unload_ranges,
                    &mut membership_changed,
                )
                .await?
            {
                need_sync = true;
            }
            if !need_sync
                && purge_unload_ranges.is_empty()
                && (wb.len() >= APPLY_BATCH_MAX_OPS || wb.approx_bytes() >= APPLY_BATCH_MAX_BYTES)
            {
                let pending = std::mem::replace(&mut wb, self.db.new_write_batch(16));
                let pending_inv = std::mem::take(&mut cache_inv);
                self.db
                    .write_raw_batch_with_invalidation(pending, false, &pending_inv)
                    .map_err(io_err)?;
            }
            if let Some(r) = responder {
                responders.push(r);
            }
        }
        if !deferred_meta {
            let mut marker_buf = [0u8; 64];
            let applied_bytes = postcard::to_slice(&self.last_applied, &mut marker_buf)
                .map_err(|e| io_err(format!("postcard encode error: {e}")))?;
            wb.put_cf(
                self.db.cf_handle(CfKind::RaftMeta),
                self.meta_key.as_ref(),
                applied_bytes,
            );
            if membership_changed {
                let membership_val = encode_bin(&self.last_membership).map_err(io_err)?;
                self.db.push_encoded_op(
                    &mut wb,
                    EncodedStorageOp::Put {
                        cf: CfKind::RaftMeta,
                        key: self.membership_key.clone(),
                        value: Bytes::from(membership_val),
                    },
                );
            }
        }
        if !need_sync && purge_unload_ranges.is_empty() {
            self.db
                .write_raw_batch_with_invalidation(wb, false, &cache_inv)
                .map_err(io_err)?;
        } else {
            let db = Arc::clone(&self.db);
            let pending_inv = std::mem::take(&mut cache_inv);
            tokio::task::spawn_blocking(move || {
                db.write_raw_batch_with_invalidation(wb, need_sync, &pending_inv)?;
                unload_slot_ranges_ssts(&db, &purge_unload_ranges);
                crate::common::Result::Ok(())
            })
            .await
            .map_err(io_err)?
            .map_err(io_err)?;
        }
        if self.db.wal_disabled() {
            if let Some(barrier) = &self.barrier {
                barrier.note_group_applied(
                    self.group_id,
                    self.last_applied,
                    membership_changed.then(|| self.last_membership.clone()),
                );
            }
            if need_sync {
                self.flush_durable_group().await?;
            }
        }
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
            current_snap: Arc::clone(&self.current_snap),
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
        let meta_val = encode_bin(&meta.last_log_id).map_err(io_err)?;
        let membership_val = encode_bin(&meta.last_membership).map_err(io_err)?;
        let meta_key = self.meta_key.to_vec();
        let membership_key = self.membership_key.to_vec();
        tokio::task::spawn_blocking(move || {
            install_staged_dir(
                &db,
                &dir_clone,
                meta_key,
                meta_val,
                membership_key,
                membership_val,
            )
        })
        .await
        .map_err(io_err)??;

        self.last_applied = meta.last_log_id;
        self.last_membership = meta.last_membership.clone();
        *self.current_snap.lock() = Some((meta.clone(), snapshot));
        if self.db.wal_disabled() {
            if let Some(barrier) = &self.barrier {
                barrier.note_group_applied(
                    self.group_id,
                    self.last_applied,
                    Some(self.last_membership.clone()),
                );
            }
            self.flush_durable_group().await?;
        }
        Ok(())
    }

    async fn get_current_snapshot(
        &mut self,
    ) -> std::result::Result<Option<ClusterSnapshot>, io::Error> {
        if let Some((m, s)) = self.current_snap.lock().clone() {
            return Ok(Some(Snapshot {
                meta: m,
                snapshot: s,
            }));
        }
        if self.last_applied.is_some() && self.route_store.load().version > 0 {
            let mut builder = self.get_snapshot_builder().await;
            let snap = builder.build_snapshot().await?;
            return Ok(Some(snap));
        }
        Ok(None)
    }
}

fn install_staged_dir(
    db: &DataDB,
    staged: &StagedSnapshotDir,
    meta_key: Vec<u8>,
    meta_val: Vec<u8>,
    membership_key: Vec<u8>,
    membership_val: Vec<u8>,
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
    batch.push(StorageOp::Put {
        cf: CfKind::RaftMeta,
        key: membership_key,
        value: membership_val,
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

fn record_encoded_invalidation(out: &mut Vec<CacheInvalidation>, op: &EncodedStorageOp) {
    match op {
        EncodedStorageOp::Put { cf, key, .. } | EncodedStorageOp::Delete { cf, key } => {
            out.push(CacheInvalidation::Key(*cf, key.clone()));
        }
        EncodedStorageOp::DeleteRange { cf, .. } => out.push(CacheInvalidation::ClearCf(*cf)),
    }
}

fn op_cf(op: &StorageOp) -> CfKind {
    match op {
        StorageOp::Put { cf, .. }
        | StorageOp::Delete { cf, .. }
        | StorageOp::DeleteRange { cf, .. } => *cf,
    }
}

#[cfg(test)]
#[path = "data_sm_tests.rs"]
mod tests;
