//! `MetaRaft` 节点扩缩容与成员封顶 (`ADDNODE` / `DELNODE`).

use std::collections::BTreeSet;
use std::time::Duration;

use crate::cluster::consensus::GroupHandle;
use crate::cluster::control::ClusterControl;
use crate::cluster::route::{MetaCommand, RouteStore};
use crate::cluster::rpc::{ChannelKind, RpcClientPool, RpcRequest, RpcResponse};
use crate::cluster::types::{META_GROUP_ID, NodeEndpoint, NodeId};
use crate::common::{Error, Result};

pub(crate) async fn add_cluster_node(
    control: &ClusterControl,
    meta_voter_cap: u16,
    ep: NodeEndpoint,
) -> Result<()> {
    if ep.node_id == 0 || ep.client_addr.trim().is_empty() || ep.raft_addr.trim().is_empty() {
        return Err(Error::Command("invalid node endpoint".into()));
    }
    let meta_raft = control
        .registry()
        .get(META_GROUP_ID)
        .ok_or_else(|| Error::Cluster("MetaRaft missing".into()))?;
    let leader_id = require_meta_leader(&meta_raft)?;
    if leader_id != control.node_id() {
        return forward_add_node(control.rpc_pool(), leader_id, ep).await;
    }
    if is_node_already_member(control.route_store(), &meta_raft, ep.node_id) {
        return Ok(());
    }
    control
        .propose_meta(MetaCommand::RegisterNode(ep.clone()))
        .await?;
    if let Err(err) = meta_raft.add_learner(&ep, true).await {
        let _ = control
            .propose_meta(MetaCommand::RemoveNode(ep.node_id))
            .await;
        return Err(err);
    }
    let m = meta_raft.metrics_snapshot();
    if !m.is_voter(ep.node_id) && m.voters.len() < usize::from(meta_voter_cap) {
        meta_raft
            .add_voters(BTreeSet::from([ep.node_id]), true)
            .await?;
    }
    Ok(())
}

pub(crate) async fn remove_cluster_node(control: &ClusterControl, target_id: NodeId) -> Result<()> {
    let snap = control.route_store().load();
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
    let meta_raft = control
        .registry()
        .get(META_GROUP_ID)
        .ok_or_else(|| Error::Cluster("MetaRaft missing".into()))?;
    let leader_id = require_meta_leader(&meta_raft)?;
    if leader_id != control.node_id() {
        return forward_remove_node(control.rpc_pool(), leader_id, target_id).await;
    }
    remove_from_meta_membership(control, &meta_raft, target_id).await?;
    control
        .propose_meta(MetaCommand::RemoveNode(target_id))
        .await?;
    control.rpc_pool().evict_peer(target_id);
    Ok(())
}

async fn remove_from_meta_membership(
    control: &ClusterControl,
    meta_raft: &GroupHandle,
    target_id: NodeId,
) -> Result<()> {
    let m = meta_raft.metrics_snapshot();
    let is_voter = m.is_voter(target_id);
    let is_learner = m.is_learner(target_id);
    let replacement = m.learners.iter().copied().find(|&id| id != target_id);
    let other_voter = m.voters.iter().copied().find(|&id| id != target_id);
    if is_voter {
        if let Some(repl) = replacement {
            meta_raft.add_voters(BTreeSet::from([repl]), true).await?;
        }
        if target_id == control.node_id() {
            let new_leader = replacement
                .or(other_voter)
                .ok_or_else(|| Error::Cluster("no remaining voter for MetaRaft".into()))?;
            meta_raft.transfer_leader(new_leader).await?;
            meta_raft
                .wait_leader_change(target_id, Duration::from_secs(3))
                .await?;
            return forward_remove_node(control.rpc_pool(), new_leader, target_id).await;
        }
        meta_raft
            .remove_voters(BTreeSet::from([target_id]), false)
            .await?;
    } else if is_learner {
        meta_raft
            .remove_nodes(BTreeSet::from([target_id]), false)
            .await?;
    }
    Ok(())
}

fn is_node_already_member(
    route_store: &RouteStore,
    meta_raft: &GroupHandle,
    node_id: NodeId,
) -> bool {
    if !route_store.load().nodes.contains_key(&node_id) {
        return false;
    }
    let m = meta_raft.metrics_snapshot();
    m.is_voter(node_id) || m.is_learner(node_id)
}

fn require_meta_leader(meta_raft: &GroupHandle) -> Result<NodeId> {
    meta_raft
        .current_leader()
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
