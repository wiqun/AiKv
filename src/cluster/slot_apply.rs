//! `ReadyDriver` 使用的迁槽 SST 安装, 清理与快照落盘辅助 (`slot_apply`).

use std::io;
use std::sync::Arc;
use std::time::Duration;

use crate::cluster::durable_barrier::DurableApplyBarrier;
use crate::cluster::migration::SlotOwnerFence;
use crate::cluster::route::RouteStore;
use crate::cluster::rpc::{ChannelKind, RpcClientPool, RpcRequest, RpcResponse};
use crate::cluster::snapshot_transfer::{SnapshotReceiver, StagedSnapshotDir};
use crate::cluster::types::{GroupId, NodeId, StagedMigrationManifest};
use crate::common::SLOT_COUNT;
use crate::storage::{
    CacheInvalidation, CfKind, DataDB, StorageBatch, StorageOp, append_slot_range_deletes,
    install_slot_range_from_ssts,
};

pub(crate) fn compute_purge_ranges(
    route_store: &RouteStore,
    node_id: NodeId,
    slot_start: u16,
    slot_end: u16,
    target_group: GroupId,
) -> Vec<(u16, u16)> {
    let route = route_store.load();
    if route
        .groups
        .get(&target_group)
        .is_some_and(|g| g.members.contains(&node_id))
    {
        return Vec::new();
    }
    let end = slot_end.min(SLOT_COUNT);
    let mut cur_start: Option<u16> = None;
    let mut new_ranges = Vec::new();
    for slot in slot_start..end {
        let still_mine = route
            .slot_entry(slot)
            .and_then(|e| route.groups.get(&e.group_id))
            .is_some_and(|g| g.members.contains(&node_id));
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
    new_ranges
}

pub(crate) fn append_purge_deletes_into_batch(
    db: &DataDB,
    wb: &mut aidb::WriteBatch,
    cache_inv: &mut Vec<CacheInvalidation>,
    ranges: &[(u16, u16)],
) {
    if ranges.is_empty() {
        return;
    }
    let mut deletes = StorageBatch::new();
    append_slot_range_deletes(&mut deletes, ranges, false);
    let cache_enabled = db.hot_cache_enabled();
    for op in deletes.into_ops() {
        if cache_enabled {
            cache_inv.push(CacheInvalidation::ClearCf(op_cf(&op)));
        }
        db.push_storage_op(wb, op);
    }
}

pub(crate) async fn flush_durable_group(
    db: &Arc<DataDB>,
    barrier: Option<&DurableApplyBarrier>,
    group_id: GroupId,
) -> io::Result<()> {
    if !db.wal_disabled() {
        return Ok(());
    }
    if let Some(b) = barrier.cloned() {
        tokio::task::spawn_blocking(move || b.flush_group_latest(group_id))
            .await
            .map_err(io_err)?
            .map_err(io_err)
    } else {
        let db_c = Arc::clone(db);
        tokio::task::spawn_blocking(move || db_c.flush_all_cfs())
            .await
            .map_err(io_err)?
            .map_err(io_err)
    }
}

pub(crate) async fn fetch_missing_migration_sst(
    rpc_pool: &RpcClientPool,
    route_store: &RouteStore,
    node_id: NodeId,
    group_id: GroupId,
    manifest: &StagedMigrationManifest,
) -> io::Result<()> {
    let leader = route_store
        .load()
        .groups
        .get(&group_id)
        .and_then(|g| g.leader)
        .unwrap_or(manifest.leader_hint);
    if leader == node_id {
        return Err(io_err("cannot fetch migration sst from self"));
    }
    let req = RpcRequest::FetchMigrationSst {
        group_id,
        transfer_id: manifest.transfer_id,
        slot_start: manifest.slot_start,
        slot_end: manifest.slot_end,
        target_node: node_id,
    };
    for attempt in 0..3 {
        match rpc_pool.call(leader, ChannelKind::Snapshot, &req).await {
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

#[allow(clippy::too_many_arguments)]
pub(crate) async fn install_migration_manifest(
    db: &Arc<DataDB>,
    slot_fence: &SlotOwnerFence,
    snap_receiver: &SnapshotReceiver,
    rpc_pool: &RpcClientPool,
    route_store: &RouteStore,
    node_id: NodeId,
    group_id: GroupId,
    barrier: Option<&DurableApplyBarrier>,
    migration_version: u64,
    manifest: StagedMigrationManifest,
) -> io::Result<()> {
    if !slot_fence.should_install_sst(
        group_id,
        manifest.slot_start,
        manifest.slot_end,
        migration_version,
    ) {
        return Ok(());
    }
    let staged = match snap_receiver.get_migration(manifest.transfer_id) {
        Some(m) => m,
        None => {
            fetch_missing_migration_sst(rpc_pool, route_store, node_id, group_id, &manifest)
                .await?;
            snap_receiver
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
    let db_c = Arc::clone(db);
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
            &db_c,
            s_start,
            s_end,
            meta_path.as_deref(),
            subkey_path.as_deref(),
        )
        .map_err(io_err)
    })
    .await
    .map_err(io_err)??;
    slot_fence.advance_range(s_start, s_end, group_id, migration_version);
    flush_durable_group(db, barrier, group_id).await
}

pub(crate) fn install_staged_dir_with_markers(
    db: &DataDB,
    staged: &StagedSnapshotDir,
    meta_key: Vec<u8>,
    meta_val: Vec<u8>,
    membership_key: Option<(Vec<u8>, Vec<u8>)>,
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
    if let Some((mk, mv)) = membership_key {
        batch.push(StorageOp::Put {
            cf: CfKind::RaftMeta,
            key: mk,
            value: mv,
        });
    }
    db.apply_batch(&batch, true).map_err(io_err)
}

pub(crate) fn op_cf(op: &StorageOp) -> CfKind {
    match op {
        StorageOp::Put { cf, .. }
        | StorageOp::Delete { cf, .. }
        | StorageOp::DeleteRange { cf, .. } => *cf,
    }
}

fn io_err(err: impl std::fmt::Display) -> io::Error {
    io::Error::other(err.to_string())
}
