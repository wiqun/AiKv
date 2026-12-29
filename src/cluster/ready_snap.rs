//! `ReadyLoop` 异步快照构建推送与接收端崩溃安全安装辅助 (`ready_snap`).
//!
//! - 发送端: 同步捕获 `db.owned_snapshot()` 或编码 `RouteSnapshot`, 在后台 `spawn_blocking`
//!   导出暂存 SST 后经 `ChannelKind::Snapshot` `4 MiB` 分块 CRC32C 推送 (`Witness` 走零 SST `WitnessMeta`).
//! - 接收端: `rpc_router.rs` 在 `SnapshotCommit` 时先完成 `DataDB` 安装与无 WAL 刷盘屏障,
//!   再经 `ReadyDriver` 同步持久化 `NodeSharedWal` (`Purge + SaveHardState(force_sync=true)`) 后才 ack.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::cluster::durable_barrier::DurableApplyBarrier;
use crate::cluster::migration::SlotOwnerFence;
use crate::cluster::route::{RouteSnapshot, RouteStore};
use crate::cluster::rpc::RpcClientPool;
use crate::cluster::slot_apply::{flush_durable_group, install_staged_dir_with_markers};
use crate::cluster::snapshot_ready::{
    ReadySnapshotMeta, encode_ready_meta_bytes, send_ready_full_snapshot,
};
use crate::cluster::snapshot_transfer::{StagedSnapshot, StagedSnapshotDir};
use crate::cluster::types::{META_GROUP_ID, NodeId, decode_bin, encode_bin};
use crate::common::{Error, Result};
use crate::storage::{
    CfKind, DataDB, OwnedDataSnapshot, StorageBatch, StorageOp, export_slot_ranges_staged,
};

static READY_SNAP_SEQ: AtomicU64 = AtomicU64::new(1);

/// 发送端异步构建并流式推送一份 `ReadyFullSnapshot`.
#[allow(clippy::too_many_arguments)]
pub(super) async fn build_and_send_snapshot(
    rpc_pool: Arc<RpcClientPool>,
    snap_dir: PathBuf,
    target: NodeId,
    meta: ReadySnapshotMeta,
    meta_route: Option<RouteSnapshot>,
    db_snap: Option<OwnedDataSnapshot>,
    ranges: Vec<(u16, u16)>,
) -> Result<()> {
    let staged = if meta.is_meta {
        let route =
            meta_route.ok_or_else(|| Error::Cluster("missing meta route snapshot".into()))?;
        StagedSnapshot::Meta(encode_ready_meta_bytes(&route)?)
    } else if meta.is_witness {
        StagedSnapshot::WitnessMeta
    } else {
        let snap = db_snap.ok_or_else(|| Error::Cluster("missing data owned snapshot".into()))?;
        let seq = READY_SNAP_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = snap_dir.join(format!("ready-g{}-s{seq}", meta.group_id));
        let staged_dir = tokio::task::spawn_blocking(move || -> Result<StagedSnapshotDir> {
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir)?;
            let files = if ranges.is_empty() {
                Vec::new()
            } else {
                let (exported, _) = export_slot_ranges_staged(&snap, &ranges, &dir)?;
                exported
                    .into_iter()
                    .map(|r| crate::cluster::snapshot_transfer::StagedRangeFiles {
                        slot_start: r.slot_start,
                        slot_end: r.slot_end,
                        meta_file: r.meta_file,
                        subkey_file: r.subkey_file,
                    })
                    .collect()
            };
            Ok(StagedSnapshotDir::new(dir, files))
        })
        .await
        .map_err(|e| Error::Cluster(e.to_string()))??;
        StagedSnapshot::DataDir(Arc::new(staged_dir))
    };
    send_ready_full_snapshot(&rpc_pool, target, meta, staged).await
}

/// 接收端 `SnapshotCommit` 时先持久化 `DataDB` 状态与无 WAL 屏障, 再交给 `ReadyDriver` 落 WAL 并推进状态.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn persist_ready_snapshot_to_db(
    data_db: &Arc<DataDB>,
    route_store: &RouteStore,
    slot_fence: &SlotOwnerFence,
    barrier: Option<&DurableApplyBarrier>,
    meta: &ReadySnapshotMeta,
    staged: StagedSnapshot,
    meta_key: Vec<u8>,
    data_meta_key: Vec<u8>,
) -> Result<Option<RouteSnapshot>> {
    if meta.group_id == META_GROUP_ID || meta.is_meta {
        let StagedSnapshot::Meta(raw) = staged else {
            return Err(Error::Cluster("expected Meta ReadyFullSnapshot".into()));
        };
        let route: RouteSnapshot = decode_bin(&raw)?;
        let st = super::ReadyMetaState {
            last_applied_index: meta.last_index,
            last_applied_term: meta.last_term,
            voters: meta.voters.clone(),
            learners: meta.learners.clone(),
            snapshot: route.clone(),
        };
        let encoded = encode_bin(&st)?;
        let db = Arc::clone(data_db);
        tokio::task::spawn_blocking(move || -> Result<()> {
            let mut batch = StorageBatch::new();
            batch.push(StorageOp::Put {
                cf: CfKind::RaftMeta,
                key: meta_key,
                value: encoded,
            });
            db.apply_batch(&batch, true)?;
            if db.wal_disabled() {
                db.flush_raft_meta_cf()?;
            }
            Ok(())
        })
        .await
        .map_err(|e| Error::Cluster(e.to_string()))??;
        slot_fence.sync_from_route(&route);
        route_store.publish(route.clone());
        return Ok(Some(route));
    }

    let dm = super::ReadyDataMeta {
        last_applied_index: meta.last_index,
        last_applied_term: meta.last_term,
        voters: meta.voters.clone(),
        learners: meta.learners.clone(),
    };
    let meta_val = encode_bin(&dm)?;
    let db = Arc::clone(data_db);
    match staged {
        StagedSnapshot::DataDir(dir_ref) => {
            tokio::task::spawn_blocking(move || {
                install_staged_dir_with_markers(&db, &dir_ref, data_meta_key, meta_val, None)
            })
            .await
            .map_err(|e| Error::Cluster(e.to_string()))?
            .map_err(|e| Error::Cluster(e.to_string()))?;
        }
        StagedSnapshot::WitnessMeta => {
            tokio::task::spawn_blocking(move || -> Result<()> {
                let mut batch = StorageBatch::new();
                batch.push(StorageOp::Put {
                    cf: CfKind::RaftMeta,
                    key: data_meta_key,
                    value: meta_val,
                });
                db.apply_batch(&batch, true)
            })
            .await
            .map_err(|e| Error::Cluster(e.to_string()))??;
        }
        StagedSnapshot::Meta(_) => {
            return Err(Error::Cluster(
                "expected DataDir or WitnessMeta ReadyFullSnapshot".into(),
            ));
        }
    }
    flush_durable_group(data_db, barrier, meta.group_id)
        .await
        .map_err(|e| Error::Cluster(e.to_string()))?;
    Ok(None)
}
