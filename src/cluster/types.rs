//! `cluster` 组件核心类型定义 (`ClusterTypeConfig`, `RaftPayload`, `AppendReply`, 二进制编解码).

use std::fmt;
use std::io::Cursor;

use openraft::raft::{AppendError, AppendResult, ConflictHint};
#[cfg(test)]
use openraft::type_config::alias::LeaderIdOf;
use openraft::type_config::alias::{
    EntryOf, LogIdOf, SnapshotMetaOf, SnapshotOf, StoredMembershipOf, VoteOf,
};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::cluster::route::MetaCommand;
use crate::common::{Error, Result};

pub type NodeId = u64;
pub type GroupId = u64;

/// 全局唯一 `MetaRaft` 共识组编号.
pub const META_GROUP_ID: GroupId = 0;

/// 将 `0`-based 数据分片下标映射为 `DataGroup` 共识组编号 (`1..=N`).
pub const fn data_group_id(idx: u16) -> GroupId {
    idx as u64 + 1
}

/// 集群节点网络端点描述.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodeEndpoint {
    pub node_id: NodeId,
    pub client_addr: String,
    pub raft_addr: String,
}

/// `DataGroup` 副本生命周期角色.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GroupRole {
    Initializing,
    Follower,
    Candidate,
    Leader,
    Snapshotting,
    Stopped,
}

/// 共识日志业务载荷.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum RaftPayload {
    Meta(MetaCommand),
    DataBatch(Vec<u8>),
    InstallSlotRange {
        migration_version: u64,
        sst: SlotRangeSstBytes,
    },
    PurgeMigratedSlot {
        slot_start: u16,
        slot_end: u16,
        target_group: GroupId,
        migration_version: u64,
    },
}

impl fmt::Display for RaftPayload {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Meta(_) => write!(f, "Meta"),
            Self::DataBatch(b) => write!(f, "DataBatch({}B)", b.len()),
            Self::InstallSlotRange {
                migration_version,
                sst,
            } => write!(
                f,
                "InstallSlotRange({}..{}@v{migration_version})",
                sst.slot_start, sst.slot_end
            ),
            Self::PurgeMigratedSlot {
                slot_start,
                slot_end,
                target_group,
                migration_version,
            } => write!(
                f,
                "PurgeMigratedSlot({slot_start}..{slot_end}->g{target_group}@v{migration_version})"
            ),
        }
    }
}

/// 共识状态机执行应答.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum RaftResponse {
    #[default]
    Ok,
    TopologyVersion(u64),
}

/// 单个连续 `Slot` 区间的外部 SST 快照载荷.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SlotRangeSstBytes {
    pub slot_start: u16,
    pub slot_end: u16,
    pub meta_sst: Option<Vec<u8>>,
    pub subkey_sst: Option<Vec<u8>>,
}

/// 状态机快照统一载荷 (`MetaRaft` 或 `DataGroup`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum RaftSnapshotPayload {
    Meta(Vec<u8>),
    DataSst(Vec<SlotRangeSstBytes>),
}

openraft::declare_raft_types!(
    /// `AiKv` MultiRaft 类型配置 (`openraft 0.10.2`).
    pub ClusterTypeConfig:
        D = RaftPayload,
        R = RaftResponse,
        Node = openraft::BasicNode,
);

pub type ClusterLogId = LogIdOf<ClusterTypeConfig>;
#[cfg(test)]
pub type ClusterLeaderId = LeaderIdOf<ClusterTypeConfig>;
pub type ClusterVote = VoteOf<ClusterTypeConfig>;
pub type ClusterEntry = EntryOf<ClusterTypeConfig>;
pub type ClusterMembership = StoredMembershipOf<ClusterTypeConfig>;
pub type ClusterSnapshotMeta = SnapshotMetaOf<ClusterTypeConfig>;
pub type ClusterSnapshot = SnapshotOf<ClusterTypeConfig, SnapshotCursor>;
pub type SnapshotCursor = Cursor<Vec<u8>>;

/// 可序列化的 `AppendEntries` 响应线格式 (保留冲突提示).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum AppendReply {
    Accepted(Option<ClusterLogId>),
    Conflict {
        log_id: ClusterLogId,
        hint: Option<Vec<ClusterLogId>>,
    },
    HigherVote(ClusterVote),
}

impl From<AppendResult<ClusterTypeConfig>> for AppendReply {
    fn from(result: AppendResult<ClusterTypeConfig>) -> Self {
        match result {
            Ok(log_id) => Self::Accepted(log_id),
            Err(AppendError::Conflict { log_id, hint }) => Self::Conflict {
                log_id,
                hint: hint.map(|h| h.log_ids),
            },
            Err(AppendError::HigherVote(vote)) => Self::HigherVote(vote),
        }
    }
}

impl From<AppendReply> for AppendResult<ClusterTypeConfig> {
    fn from(reply: AppendReply) -> Self {
        match reply {
            AppendReply::Accepted(log_id) => Ok(log_id),
            AppendReply::Conflict { log_id, hint } => Err(AppendError::Conflict {
                log_id,
                hint: hint.map(ConflictHint::new),
            }),
            AppendReply::HigherVote(vote) => Err(AppendError::HigherVote(vote)),
        }
    }
}

pub(crate) fn encode_bin<T: Serialize>(val: &T) -> Result<Vec<u8>> {
    postcard::to_stdvec(val).map_err(|e| Error::Codec(format!("postcard encode error: {e}")))
}

pub(crate) fn decode_bin<T: DeserializeOwned>(raw: &[u8]) -> Result<T> {
    postcard::from_bytes(raw).map_err(|e| Error::Codec(format!("postcard decode error: {e}")))
}
