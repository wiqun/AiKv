//! 入站 RPC 路由器: 统一承接 `MultiRaftBatch`, 流式快照与控制面/迁槽 `RpcRequest` 分发.

use std::sync::Arc;

use crate::cluster::control::ClusterControl;
use crate::cluster::group_registry::GroupRegistry;
use crate::cluster::membership::{add_cluster_node, remove_cluster_node};
use crate::cluster::migration::MigrationManager;
use crate::cluster::route::{MetaCommand, RouteStore};
use crate::cluster::rpc::{RpcDispatchFn, RpcRequest, RpcResponse};
use crate::cluster::snapshot_transfer::{CommittedTransfer, SnapshotReceiver};
use crate::cluster::types::{META_GROUP_ID, RaftPayload, RaftResponse};
use crate::pubsub::PubSubHub;

pub(crate) struct RpcRouterCtx {
    pub(crate) control: ClusterControl,
    pub(crate) meta_voter_cap: u16,
    pub(crate) pubsub: Arc<PubSubHub>,
    pub(crate) migration: Arc<MigrationManager>,
    pub(crate) snap_receiver: Arc<SnapshotReceiver>,
}

pub(crate) fn build_rpc_router(ctx: RpcRouterCtx) -> RpcDispatchFn {
    let ctx = Arc::new(ctx);
    Arc::new(move |req| {
        if let RpcRequest::MultiRaftBatch { msgs } = req {
            ctx.control.registry().deliver_ready_msgs(msgs);
            return Box::pin(std::future::ready(RpcResponse::MultiRaftBatchAck));
        }
        let c = Arc::clone(&ctx);
        Box::pin(async move { dispatch_rpc(&c, req).await })
    })
}

async fn dispatch_rpc(ctx: &RpcRouterCtx, req: RpcRequest) -> RpcResponse {
    let registry = ctx.control.registry().as_ref();
    let pubsub = ctx.pubsub.as_ref();
    let route_store = ctx.control.route_store();
    let migration = ctx.migration.as_ref();
    let snap_receiver = ctx.snap_receiver.as_ref();
    match req {
        RpcRequest::MultiRaftBatch { msgs } => {
            registry.deliver_ready_msgs(msgs);
            RpcResponse::MultiRaftBatchAck
        }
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
            dispatch_snapshot_commit(registry, snap_receiver, transfer_id).await
        }
        RpcRequest::SnapshotAbort { transfer_id } => {
            snap_receiver.abort(transfer_id);
            RpcResponse::SnapshotAck(Ok(()))
        }
        RpcRequest::PubSubBroadcast { channel, payload } => {
            RpcResponse::PubSubAck(pubsub.publish(&channel, &payload))
        }
        RpcRequest::ProposeMeta(cmd) => dispatch_propose_meta(registry, route_store, cmd).await,
        RpcRequest::AddNode(ep) => RpcResponse::AddNode(
            add_cluster_node(&ctx.control, ctx.meta_voter_cap, ep)
                .await
                .map_err(|e| e.to_string()),
        ),
        RpcRequest::RemoveNode(nid) => RpcResponse::RemoveNode(
            remove_cluster_node(&ctx.control, nid)
                .await
                .map_err(|e| e.to_string()),
        ),
        other => dispatch_migration_rpc(migration, other).await,
    }
}

async fn dispatch_snapshot_commit(
    registry: &GroupRegistry,
    snap_receiver: &SnapshotReceiver,
    transfer_id: u64,
) -> RpcResponse {
    match snap_receiver.commit(transfer_id) {
        Ok(CommittedTransfer::ReadyFullSnapshot { meta, staged }) => RpcResponse::SnapshotAck(
            registry
                .install_ready_snapshot(meta, staged)
                .await
                .map_err(|e| e.to_string()),
        ),
        Ok(CommittedTransfer::Migration) => RpcResponse::SnapshotCommitMigration(Ok(())),
        Err(e) => RpcResponse::Err(e.to_string()),
    }
}

async fn dispatch_propose_meta(
    registry: &GroupRegistry,
    route_store: &RouteStore,
    cmd: MetaCommand,
) -> RpcResponse {
    let Some(meta_raft) = registry.get(META_GROUP_ID) else {
        return RpcResponse::Err("MetaRaft missing".into());
    };
    let out = meta_raft
        .propose(RaftPayload::Meta(cmd))
        .await
        .map(|res| match res {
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
        _ => RpcResponse::Err("unexpected RPC request".into()),
    }
}
