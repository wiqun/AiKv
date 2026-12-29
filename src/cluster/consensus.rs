//! 统一共识句柄 (`GroupHandle`) 与错误处理抽象.
//!
//! 封装同步 `Ready`-Loop MultiRaft 句柄 (`ReadyGroupHandle`), 对上层 `control.rs`、`migration.rs`、
//! `reconciler.rs`、`membership.rs` 与 `sync.rs` 提供统一异步 API.

use std::collections::BTreeSet;
use std::fmt;
use std::time::Duration;

use rustc_hash::FxHashMap;

use crate::cluster::raft_core::ConfChangeCmd;
use crate::cluster::ready_driver::{ReadyGroupHandle, meta_voters_learners};
use crate::cluster::types::{GroupRole, NodeEndpoint, NodeId, RaftPayload, RaftResponse};
use crate::common::{Error, Result};

/// 组级共识指标统一快照.
#[derive(Debug, Clone)]
#[allow(dead_code)]
pub(crate) struct GroupMetrics {
    pub(crate) node_id: NodeId,
    pub(crate) role: GroupRole,
    pub(crate) current_leader: Option<NodeId>,
    pub(crate) current_term: u64,
    pub(crate) vote_committed: bool,
    pub(crate) last_applied_index: Option<u64>,
    pub(crate) last_applied_term: Option<u64>,
    pub(crate) last_log_index: Option<u64>,
    pub(crate) voters: BTreeSet<NodeId>,
    pub(crate) learners: BTreeSet<NodeId>,
    /// 仅 Leader 持有的成员已匹配日志索引 (`None` = 非 Leader 或未知).
    pub(crate) replication: Option<FxHashMap<NodeId, Option<u64>>>,
}

impl GroupMetrics {
    pub(crate) fn is_voter(&self, id: NodeId) -> bool {
        self.voters.contains(&id)
    }

    pub(crate) fn is_learner(&self, id: NodeId) -> bool {
        self.learners.contains(&id)
    }
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct ForwardInfo {
    pub(crate) leader_id: Option<NodeId>,
    pub(crate) is_transfer: bool,
}

#[derive(Debug, Clone)]
pub(crate) enum ProposeError {
    Forward(ForwardInfo),
    Other(String),
}

impl fmt::Display for ProposeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Forward(info) => {
                if info.is_transfer {
                    write!(f, "leadership transfer in progress")
                } else if let Some(lid) = info.leader_id {
                    write!(f, "forward to leader {lid}")
                } else {
                    write!(f, "no leader")
                }
            }
            Self::Other(msg) => f.write_str(msg),
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) enum ReadError {
    Forward(ForwardInfo),
    #[allow(dead_code)]
    QuorumNotEnough(String),
    Other(String),
}

impl fmt::Display for ReadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Forward(info) => {
                if info.is_transfer {
                    write!(f, "leadership transfer in progress")
                } else if let Some(lid) = info.leader_id {
                    write!(f, "forward to leader {lid}")
                } else {
                    write!(f, "no leader")
                }
            }
            Self::QuorumNotEnough(msg) | Self::Other(msg) => f.write_str(msg),
        }
    }
}

/// 单个共识组句柄 (直通同步 `Ready`-Loop MultiRaft).
#[derive(Clone)]
pub(crate) struct GroupHandle(ReadyGroupHandle);

impl GroupHandle {
    pub(crate) fn from_ready(handle: ReadyGroupHandle) -> Self {
        Self(handle)
    }

    pub(crate) fn role(&self) -> GroupRole {
        self.0.role()
    }

    pub(crate) fn is_leader(&self) -> bool {
        self.0.is_leader()
    }

    pub(crate) fn current_leader(&self) -> Option<NodeId> {
        self.0.current_leader()
    }

    pub(crate) fn leader_term_applied(&self) -> (GroupRole, Option<NodeId>, bool) {
        self.0.leader_term_applied()
    }

    pub(crate) fn metrics_snapshot(&self) -> GroupMetrics {
        self.0.metrics_snapshot()
    }

    pub(crate) async fn is_initialized(&self) -> Result<bool> {
        Ok(self.0.is_initialized())
    }

    pub(crate) async fn initialize_meta(
        &self,
        peers: &[NodeEndpoint],
        meta_voter_cap: u16,
    ) -> Result<()> {
        let (v, l) = meta_voters_learners(peers, meta_voter_cap);
        self.0.init_membership(v, l).await
    }

    pub(crate) async fn initialize_group(&self, members: &[NodeEndpoint]) -> Result<()> {
        let voters: BTreeSet<NodeId> = members.iter().map(|m| m.node_id).collect();
        self.0.init_membership(voters, BTreeSet::new()).await
    }

    pub(crate) async fn wait_leader(&self, timeout: Duration) -> Option<NodeId> {
        self.0.wait_leader(timeout).await
    }

    pub(crate) async fn propose(
        &self,
        payload: RaftPayload,
    ) -> std::result::Result<RaftResponse, ProposeError> {
        self.0.propose(payload).await
    }

    pub(crate) async fn read_linearizable(
        &self,
        timeout: Duration,
    ) -> std::result::Result<(), ReadError> {
        self.0.read_linearizable(timeout).await
    }

    pub(crate) async fn transfer_leader(&self, target: NodeId) -> Result<()> {
        self.0.transfer_leader(target).await
    }

    pub(crate) async fn wait_leader_change(
        &self,
        old_leader: NodeId,
        timeout: Duration,
    ) -> Result<()> {
        self.0.wait_leader_change(old_leader, timeout).await
    }

    pub(crate) async fn add_learner(&self, ep: &NodeEndpoint, _blocking: bool) -> Result<()> {
        self.0
            .conf_change(ConfChangeCmd::AddLearner {
                node_id: ep.node_id,
            })
            .await
    }

    pub(crate) async fn add_voters(&self, ids: BTreeSet<NodeId>, _retain: bool) -> Result<()> {
        for node_id in ids {
            self.0
                .conf_change(ConfChangeCmd::AddVoter { node_id })
                .await?;
        }
        Ok(())
    }

    pub(crate) async fn remove_voters(&self, ids: BTreeSet<NodeId>, _retain: bool) -> Result<()> {
        for node_id in ids {
            self.0
                .conf_change(ConfChangeCmd::RemoveVoter { node_id })
                .await?;
        }
        Ok(())
    }

    pub(crate) async fn remove_nodes(&self, ids: BTreeSet<NodeId>, _retain: bool) -> Result<()> {
        for node_id in ids {
            self.0
                .conf_change(ConfChangeCmd::RemoveNode { node_id })
                .await?;
        }
        Ok(())
    }

    pub(crate) async fn trigger_snapshot(&self) -> Result<()> {
        self.0.trigger_snapshot().await
    }

    pub(crate) async fn heartbeat(&self) -> Result<()> {
        self.0.heartbeat();
        Ok(())
    }
}

pub(crate) fn raft_err(err: impl fmt::Display) -> Error {
    Error::Cluster(err.to_string())
}
