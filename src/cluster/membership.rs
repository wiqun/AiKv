//! `MetaRaft` 节点扩缩容与成员封顶 (`ADDNODE` / `DELNODE`).

use std::collections::BTreeSet;
use std::time::Duration;

use openraft::async_runtime::watch::WatchReceiver;
use openraft::{BasicNode, ChangeMembers};

use crate::cluster::group_registry::GroupRegistry;
use crate::cluster::node::ClusterRaft;
use crate::cluster::route::{MetaCommand, RouteStore};
use crate::cluster::rpc::{ChannelKind, RpcClientPool, RpcRequest, RpcResponse};
use crate::cluster::sync::propose_meta_via_leader;
use crate::cluster::types::{META_GROUP_ID, NodeEndpoint, NodeId};
use crate::common::{Error, Result};

pub(crate) struct MetaMembershipCtx<'a> {
    pub(crate) node_id: NodeId,
    pub(crate) meta_voter_cap: u16,
    pub(crate) registry: &'a GroupRegistry,
    pub(crate) route_store: &'a RouteStore,
    pub(crate) rpc_pool: &'a RpcClientPool,
}

pub(crate) async fn add_cluster_node(ctx: &MetaMembershipCtx<'_>, ep: NodeEndpoint) -> Result<()> {
    if ep.node_id == 0 || ep.client_addr.trim().is_empty() || ep.raft_addr.trim().is_empty() {
        return Err(Error::Command("invalid node endpoint".into()));
    }
    let meta_raft = ctx
        .registry
        .get(META_GROUP_ID)
        .ok_or_else(|| Error::Cluster("MetaRaft missing".into()))?;
    let leader_id = require_meta_leader(&meta_raft)?;
    if leader_id != ctx.node_id {
        return forward_add_node(ctx.rpc_pool, leader_id, ep).await;
    }
    if is_node_already_member(ctx.route_store, &meta_raft, ep.node_id) {
        return Ok(());
    }
    propose_meta_via_leader(
        ctx.node_id,
        ctx.registry,
        ctx.route_store,
        ctx.rpc_pool,
        MetaCommand::RegisterNode(ep.clone()),
    )
    .await?;
    let bnode = BasicNode::new(ep.raft_addr.clone());
    if let Err(err) = meta_raft.add_learner(ep.node_id, bnode, true).await {
        let _ = propose_meta_via_leader(
            ctx.node_id,
            ctx.registry,
            ctx.route_store,
            ctx.rpc_pool,
            MetaCommand::RemoveNode(ep.node_id),
        )
        .await;
        return Err(Error::Cluster(err.to_string()));
    }
    let voter_count = meta_raft
        .metrics()
        .borrow_watched()
        .membership_config
        .membership()
        .voter_ids()
        .count();
    let already_voter = meta_raft
        .metrics()
        .borrow_watched()
        .membership_config
        .membership()
        .voter_ids()
        .any(|id| id == ep.node_id);
    if !already_voter && voter_count < usize::from(ctx.meta_voter_cap) {
        meta_raft
            .change_membership(
                ChangeMembers::AddVoterIds(BTreeSet::from([ep.node_id])),
                true,
            )
            .await
            .map_err(|e| Error::Cluster(e.to_string()))?;
    }
    Ok(())
}

pub(crate) async fn remove_cluster_node(
    ctx: &MetaMembershipCtx<'_>,
    target_id: NodeId,
) -> Result<()> {
    let snap = ctx.route_store.load();
    if !snap.nodes.contains_key(&target_id) {
        return Err(Error::Command(format!("node {target_id} not found")));
    }
    if snap.nodes.len() <= 1 {
        return Err(Error::Command(
            "cannot remove last node from cluster".into(),
        ));
    }
    for (gid, topo) in &snap.groups {
        let in_pending = topo
            .pending_change
            .as_ref()
            .is_some_and(|c| c.add_node == Some(target_id) || c.remove_node == Some(target_id));
        if topo.members.contains(&target_id) || in_pending {
            return Err(Error::Command(format!(
                "node {target_id} still holds DataGroup {gid} replicas; drain first"
            )));
        }
    }
    let meta_raft = ctx
        .registry
        .get(META_GROUP_ID)
        .ok_or_else(|| Error::Cluster("MetaRaft missing".into()))?;
    let leader_id = require_meta_leader(&meta_raft)?;
    if leader_id != ctx.node_id {
        return forward_remove_node(ctx.rpc_pool, leader_id, target_id).await;
    }
    remove_from_meta_membership(ctx, &meta_raft, target_id).await?;
    propose_meta_via_leader(
        ctx.node_id,
        ctx.registry,
        ctx.route_store,
        ctx.rpc_pool,
        MetaCommand::RemoveNode(target_id),
    )
    .await?;
    ctx.rpc_pool.evict_peer(target_id);
    Ok(())
}

async fn remove_from_meta_membership(
    ctx: &MetaMembershipCtx<'_>,
    meta_raft: &ClusterRaft,
    target_id: NodeId,
) -> Result<()> {
    let (is_voter, is_learner, replacement, other_voter) = {
        let m = meta_raft.metrics().borrow_watched().clone();
        let mem = m.membership_config.membership();
        let is_voter = mem.voter_ids().any(|id| id == target_id);
        let is_learner = mem.non_write_voter_ids().any(|id| id == target_id);
        let replacement = mem.non_write_voter_ids().find(|&id| id != target_id);
        let other_voter = mem.voter_ids().find(|&id| id != target_id);
        (is_voter, is_learner, replacement, other_voter)
    };
    if is_voter {
        if let Some(repl) = replacement {
            meta_raft
                .change_membership(ChangeMembers::AddVoterIds(BTreeSet::from([repl])), true)
                .await
                .map_err(|e| Error::Cluster(e.to_string()))?;
        }
        if target_id == ctx.node_id {
            let new_leader = replacement
                .or(other_voter)
                .ok_or_else(|| Error::Cluster("no remaining voter for MetaRaft".into()))?;
            meta_raft
                .trigger()
                .transfer_leader(new_leader)
                .await
                .map_err(|e| Error::Cluster(e.to_string()))?;
            wait_leader_change(meta_raft, target_id).await?;
            return forward_remove_node(ctx.rpc_pool, new_leader, target_id).await;
        }
        meta_raft
            .change_membership(
                ChangeMembers::RemoveVoters(BTreeSet::from([target_id])),
                false,
            )
            .await
            .map_err(|e| Error::Cluster(e.to_string()))?;
    } else if is_learner {
        meta_raft
            .change_membership(
                ChangeMembers::RemoveNodes(BTreeSet::from([target_id])),
                false,
            )
            .await
            .map_err(|e| Error::Cluster(e.to_string()))?;
    }
    Ok(())
}

async fn wait_leader_change(meta_raft: &ClusterRaft, old_leader: NodeId) -> Result<()> {
    let res = meta_raft
        .wait(Some(Duration::from_secs(3)))
        .metrics(
            |m| m.current_leader.is_some_and(|l| l != old_leader),
            "transfer meta leader",
        )
        .await;
    match res {
        Ok(_) => Ok(()),
        Err(_) => Err(Error::TryAgain("MetaRaft leader transfer timeout".into())),
    }
}

fn is_node_already_member(
    route_store: &RouteStore,
    meta_raft: &ClusterRaft,
    node_id: NodeId,
) -> bool {
    if !route_store.load().nodes.contains_key(&node_id) {
        return false;
    }
    let m = meta_raft.metrics().borrow_watched().clone();
    let mem = m.membership_config.membership();
    mem.voter_ids().any(|id| id == node_id) || mem.non_write_voter_ids().any(|id| id == node_id)
}

fn require_meta_leader(meta_raft: &ClusterRaft) -> Result<NodeId> {
    meta_raft
        .metrics()
        .borrow_watched()
        .current_leader
        .ok_or_else(|| Error::TryAgain("MetaRaft leader election in progress".into()))
}

async fn forward_add_node(
    rpc_pool: &RpcClientPool,
    leader_id: NodeId,
    ep: NodeEndpoint,
) -> Result<()> {
    match rpc_pool
        .call(
            leader_id,
            ChannelKind::Replication,
            &RpcRequest::AddNode(ep),
        )
        .await?
    {
        RpcResponse::AddNode(Ok(())) => Ok(()),
        RpcResponse::AddNode(Err(msg)) | RpcResponse::Err(msg) => Err(Error::Cluster(msg)),
        _ => Err(Error::Cluster("unexpected AddNode RPC response".into())),
    }
}

async fn forward_remove_node(
    rpc_pool: &RpcClientPool,
    leader_id: NodeId,
    target_id: NodeId,
) -> Result<()> {
    match rpc_pool
        .call(
            leader_id,
            ChannelKind::Replication,
            &RpcRequest::RemoveNode(target_id),
        )
        .await?
    {
        RpcResponse::RemoveNode(Ok(())) => Ok(()),
        RpcResponse::RemoveNode(Err(msg)) | RpcResponse::Err(msg) => Err(Error::Cluster(msg)),
        _ => Err(Error::Cluster("unexpected RemoveNode RPC response".into())),
    }
}
