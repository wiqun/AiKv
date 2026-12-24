//! `ClusterNode` 共用的只读摘要与 MetaRaft 辅助构造.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use openraft::{BasicNode, LinearizerOption};

use crate::cluster::raft_log_db::RaftLogMetrics;
use crate::cluster::types::{NodeEndpoint, NodeId};
use crate::common::{Error, Result};

/// 单节点 MultiRaft 与 `RaftLogDB` 精简只读摘要.
#[derive(Debug, Clone, Default)]
pub struct ClusterInfoSummary {
    pub node_id: u64,
    pub route_version: u64,
    pub meta_raft_role: &'static str,
    pub groups_total: usize,
    pub leader_groups: usize,
    pub follower_groups: usize,
    pub migration_active: bool,
    pub pending_membership_changes: usize,
    pub batcher_flushes: u64,
    pub batcher_entries: u64,
    pub raft_log: RaftLogMetrics,
}

pub(crate) fn lease_or_read_index_option() -> LinearizerOption {
    LinearizerOption::new(None, true).with_wait_timeout(Duration::from_secs(2))
}

pub(super) fn build_meta_membership(
    peers: &[NodeEndpoint],
    meta_voter_cap: u16,
) -> Result<openraft::Membership<NodeId, BasicNode>> {
    let all_nodes: BTreeMap<NodeId, BasicNode> = peers
        .iter()
        .map(|ep| (ep.node_id, BasicNode::new(ep.raft_addr.clone())))
        .collect();
    let voter_cap = usize::from(meta_voter_cap).clamp(1, all_nodes.len().max(1));
    let voters: BTreeSet<NodeId> = all_nodes.keys().copied().take(voter_cap).collect();
    openraft::Membership::new(vec![voters], all_nodes).map_err(raft_err)
}

pub(super) fn raft_err(err: impl std::fmt::Display) -> Error {
    Error::Cluster(err.to_string())
}
