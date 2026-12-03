//! 入站 RPC 路由器: 统一承接 `AppendWorkerPool` 与全部 `RpcRequest` 分发.

use std::sync::Arc;

use openraft::Snapshot;

use crate::cluster::append_worker::AppendWorkerPool;
use crate::cluster::group_registry::GroupRegistry;
use crate::cluster::membership::{MetaMembershipCtx, add_cluster_node, remove_cluster_node};
use crate::cluster::migration::MigrationManager;
use crate::cluster::route::{MetaCommand, RouteStore};
use crate::cluster::rpc::{RpcClientPool, RpcDispatchFn, RpcRequest, RpcResponse};
use crate::cluster::snapshot_transfer::{CommittedTransfer, SnapshotReceiver, StagedSnapshot};
use crate::cluster::types::{
    AppendReply, ClusterTypeConfig, GroupId, META_GROUP_ID, NodeId, RaftPayload, RaftResponse,
};
use crate::pubsub::PubSubHub;

pub(crate) struct RpcRouterCtx {
    pub(crate) node_id: NodeId,
    pub(crate) meta_voter_cap: u16,
    pub(crate) registry: Arc<GroupRegistry>,
    pub(crate) append_workers: Arc<AppendWorkerPool>,
    pub(crate) pubsub: Arc<PubSubHub>,
    pub(crate) route_store: RouteStore,
    pub(crate) rpc_pool: Arc<RpcClientPool>,
    pub(crate) migration: Arc<MigrationManager>,
    pub(crate) snap_receiver: Arc<SnapshotReceiver>,
}

pub(crate) fn build_rpc_router(ctx: RpcRouterCtx) -> RpcDispatchFn {
    let ctx = Arc::new(ctx);
    Arc::new(move |req| {
        if let RpcRequest::AppendEntries { group_id, rpc } = req {
            return ctx.append_workers.enqueue(group_id, rpc);
        }
        let c = Arc::clone(&ctx);
        Box::pin(async move { dispatch_rpc(&c, req).await })
    })
}

async fn dispatch_rpc(ctx: &RpcRouterCtx, req: RpcRequest) -> RpcResponse {
    let registry = ctx.registry.as_ref();
    let pubsub = ctx.pubsub.as_ref();
    let route_store = &ctx.route_store;
    let migration = ctx.migration.as_ref();
    let snap_receiver = ctx.snap_receiver.as_ref();
    match req {
        RpcRequest::AppendBatch { items } => dispatch_append_batch(registry, items).await,
        RpcRequest::Vote { group_id, rpc } => match registry.get(group_id) {
            Some(r) => RpcResponse::Vote(r.vote(rpc).await.map_err(|e| e.to_string())),
            None => RpcResponse::Err(format!("unknown group {group_id}")),
        },
        RpcRequest::PreVote { group_id, rpc } => match registry.get(group_id) {
            Some(r) => RpcResponse::Vote(r.pre_vote(rpc).await.map_err(|e| e.to_string())),
            None => RpcResponse::Err(format!("unknown group {group_id}")),
        },
        RpcRequest::InstallFullSnapshot {
            group_id,
            vote,
            meta,
            data,
        } => dispatch_snapshot(registry, group_id, vote, meta, data).await,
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
        RpcRequest::TransferLeader { group_id, req } => match registry.get(group_id) {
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
        RpcRequest::ProposeMeta(cmd) => dispatch_propose_meta(registry, route_store, cmd).await,
        RpcRequest::AddNode(ep) => {
            let mctx = MetaMembershipCtx {
                node_id: ctx.node_id,
                meta_voter_cap: ctx.meta_voter_cap,
                registry,
                route_store,
                rpc_pool: ctx.rpc_pool.as_ref(),
            };
            RpcResponse::AddNode(add_cluster_node(&mctx, ep).await.map_err(|e| e.to_string()))
        }
        RpcRequest::RemoveNode(nid) => {
            let mctx = MetaMembershipCtx {
                node_id: ctx.node_id,
                meta_voter_cap: ctx.meta_voter_cap,
                registry,
                route_store,
                rpc_pool: ctx.rpc_pool.as_ref(),
            };
            RpcResponse::RemoveNode(
                remove_cluster_node(&mctx, nid)
                    .await
                    .map_err(|e| e.to_string()),
            )
        }
        other => dispatch_migration_rpc(migration, other).await,
    }
}

async fn dispatch_append_batch(
    registry: &GroupRegistry,
    items: Vec<(
        GroupId,
        openraft::raft::AppendEntriesRequest<ClusterTypeConfig>,
    )>,
) -> RpcResponse {
    let futs = items.into_iter().map(|(gid, rpc)| {
        let raft = registry.get(gid);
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
    registry: &GroupRegistry,
    group_id: GroupId,
    vote: openraft::type_config::alias::VoteOf<ClusterTypeConfig>,
    meta: openraft::type_config::alias::SnapshotMetaOf<ClusterTypeConfig>,
    data: Vec<u8>,
) -> RpcResponse {
    let Some(r) = registry.get(group_id) else {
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
    registry: &GroupRegistry,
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
            let Some(r) = registry.get(group_id) else {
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
    registry: &GroupRegistry,
    route_store: &RouteStore,
    cmd: MetaCommand,
) -> RpcResponse {
    let Some(meta_raft) = registry.get(META_GROUP_ID) else {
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
