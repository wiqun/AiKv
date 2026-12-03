//! 入站 RPC 路由器: 统一承接 `AppendWorkerPool` 与全部 `RpcRequest` 分发.

use std::sync::Arc;

use openraft::Snapshot;
use rustc_hash::FxHashMap;

use crate::cluster::append_worker::AppendWorkerPool;
use crate::cluster::migration::MigrationManager;
use crate::cluster::node::ClusterRaft;
use crate::cluster::route::{MetaCommand, RouteStore};
use crate::cluster::rpc::{RpcDispatchFn, RpcRequest, RpcResponse};
use crate::cluster::snapshot_transfer::{CommittedTransfer, SnapshotReceiver, StagedSnapshot};
use crate::cluster::types::{
    AppendReply, ClusterTypeConfig, GroupId, META_GROUP_ID, RaftPayload, RaftResponse,
};
use crate::pubsub::PubSubHub;

pub(crate) fn build_rpc_router(
    groups: &Arc<FxHashMap<GroupId, ClusterRaft>>,
    append_workers: &Arc<AppendWorkerPool>,
    pubsub: &Arc<PubSubHub>,
    route_store: &RouteStore,
    migration: &Arc<MigrationManager>,
    snap_receiver: &Arc<SnapshotReceiver>,
) -> RpcDispatchFn {
    let groups = Arc::clone(groups);
    let workers = Arc::clone(append_workers);
    let ps = Arc::clone(pubsub);
    let rs = route_store.clone();
    let mig = Arc::clone(migration);
    let srec = Arc::clone(snap_receiver);
    Arc::new(move |req| {
        if let RpcRequest::AppendEntries { group_id, rpc } = req {
            return workers.enqueue(group_id, rpc);
        }
        let g = Arc::clone(&groups);
        let p = Arc::clone(&ps);
        let r = rs.clone();
        let m = Arc::clone(&mig);
        let sr = Arc::clone(&srec);
        Box::pin(async move { dispatch_rpc(&g, &p, &r, &m, &sr, req).await })
    })
}

async fn dispatch_rpc(
    groups: &FxHashMap<GroupId, ClusterRaft>,
    pubsub: &PubSubHub,
    route_store: &RouteStore,
    migration: &MigrationManager,
    snap_receiver: &SnapshotReceiver,
    req: RpcRequest,
) -> RpcResponse {
    match req {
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
        RpcRequest::SnapshotBegin(header) => {
            RpcResponse::SnapshotAck(snap_receiver.begin(header).map_err(|e| e.to_string()))
        }
        RpcRequest::SnapshotChunk {
            transfer_id,
            file_name,
            offset,
            data,
            crc32c,
        } => RpcResponse::SnapshotAck(
            snap_receiver
                .write_chunk(transfer_id, &file_name, offset, &data, crc32c)
                .map_err(|e| e.to_string()),
        ),
        RpcRequest::SnapshotCommit { transfer_id } => {
            dispatch_snapshot_commit(groups, snap_receiver, transfer_id).await
        }
        RpcRequest::SnapshotAbort { transfer_id } => {
            snap_receiver.abort(transfer_id);
            RpcResponse::SnapshotAck(Ok(()))
        }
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
        other => dispatch_migration_rpc(migration, other).await,
    }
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
        snapshot: StagedSnapshot::Meta(Arc::new(data)),
    };
    RpcResponse::InstallFullSnapshot(
        r.install_full_snapshot(vote, snap)
            .await
            .map_err(|e| e.to_string()),
    )
}

async fn dispatch_snapshot_commit(
    groups: &FxHashMap<GroupId, ClusterRaft>,
    snap_receiver: &SnapshotReceiver,
    transfer_id: u64,
) -> RpcResponse {
    match snap_receiver.commit(transfer_id) {
        Ok(CommittedTransfer::FullSnapshot {
            group_id,
            vote,
            meta,
            staged,
        }) => {
            let Some(r) = groups.get(&group_id) else {
                return RpcResponse::Err(format!("unknown group {group_id}"));
            };
            let snap = Snapshot {
                meta,
                snapshot: staged,
            };
            RpcResponse::InstallFullSnapshot(
                r.install_full_snapshot(vote, snap)
                    .await
                    .map_err(|e| e.to_string()),
            )
        }
        Ok(CommittedTransfer::Migration) => RpcResponse::SnapshotCommitMigration(Ok(())),
        Err(e) => RpcResponse::Err(e.to_string()),
    }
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

async fn dispatch_migration_rpc(migration: &MigrationManager, req: RpcRequest) -> RpcResponse {
    match req {
        RpcRequest::ExportSlotRange {
            group_id,
            target_group,
            target_members,
            slot_start,
            slot_end,
            min_route_version,
        } => RpcResponse::ExportSlotRange(
            migration
                .handle_export_slot_range(
                    group_id,
                    target_group,
                    target_members,
                    slot_start,
                    slot_end,
                    min_route_version,
                )
                .await
                .map_err(|e| e.to_string()),
        ),
        RpcRequest::InstallMigratedSlot {
            group_id,
            migration_version,
            manifest,
        } => RpcResponse::InstallMigratedSlot(
            migration
                .handle_install_migrated_slot(group_id, migration_version, manifest)
                .await
                .map_err(|e| e.to_string()),
        ),
        RpcRequest::FetchMigrationSst {
            group_id,
            transfer_id,
            slot_start,
            slot_end,
            target_node,
        } => RpcResponse::FetchMigrationSst(
            migration
                .handle_fetch_migration_sst(
                    group_id,
                    transfer_id,
                    slot_start,
                    slot_end,
                    target_node,
                )
                .await
                .map_err(|e| e.to_string()),
        ),
        RpcRequest::CleanupMigratedSlot {
            group_id,
            slot_start,
            slot_end,
            target_group,
            migration_version,
        } => RpcResponse::CleanupMigratedSlot(
            migration
                .handle_cleanup_migrated_slot(
                    group_id,
                    slot_start,
                    slot_end,
                    target_group,
                    migration_version,
                )
                .await
                .map_err(|e| e.to_string()),
        ),
        _ => RpcResponse::Err("unexpected non-migration RPC".into()),
    }
}
