//! `cluster` 组件核心类型定义 (`RaftPayload`, `RaftResponse`, `RaftLogMetrics`, 二进制编解码).

use std::fmt;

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

/// 轻量迁槽 SST 暂存清单 (写入 `RaftPayload`, 不携带大文件字节).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StagedMigrationManifest {
    pub slot_start: u16,
    pub slot_end: u16,
    pub transfer_id: u64,
    pub leader_hint: NodeId,
    pub meta_file: Option<(String, u32)>,
    pub subkey_file: Option<(String, u32)>,
}

/// 共识日志业务载荷.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum RaftPayload {
    Meta(MetaCommand),
    DataBatch(bytes::Bytes),
    InstallSlotRange {
        migration_version: u64,
        manifest: StagedMigrationManifest,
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
                manifest,
            } => write!(
                f,
                "InstallSlotRange({}..{}@v{migration_version},tid={})",
                manifest.slot_start, manifest.slot_end, manifest.transfer_id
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

/// 共识日志与持久化屏障精简观测快照 (保留 `INFO aidb` / `/metrics` 兼容字段名).
#[derive(Debug, Clone, Default)]
pub struct RaftLogMetrics {
    pub storage: aidb::StorageMetrics,
    pub block_cache_usage_bytes: usize,
    pub write_buffer_manager_used_bytes: usize,
    pub wal_written_bytes: u64,
    pub write_stall_count: u64,
    pub group_cache_entries: usize,
    pub group_cache_bytes: usize,
    pub barrier_flush_batches: u64,
    pub barrier_flush_failures: u64,
    pub barrier_pending_purges: usize,
    pub barrier_max_applied_durable_lag: u64,
    pub raft_sync_log: bool,
    pub raft_log_async_sync_interval_ms: u64,
    pub meta_forced_syncs: u64,
    pub unsynced_append_batches: u64,
    pub async_sync_count: u64,
    pub async_sync_failures: u64,
}

/// 单节点 MultiRaft 与 `NodeSharedWal` 精简只读摘要.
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
    pub witness_groups: usize,
    pub batcher_flushes: u64,
    pub batcher_entries: u64,
    pub raft_log: RaftLogMetrics,
}

/// 持久化屏障使用的轻量日志位点 (`term`, `node_id`, `index`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct BarrierLogId {
    pub(crate) term: u64,
    pub(crate) node_id: NodeId,
    pub(crate) index: u64,
}

impl BarrierLogId {
    pub(crate) const fn new(term: u64, node_id: NodeId, index: u64) -> Self {
        Self {
            term,
            node_id,
            index,
        }
    }

    #[inline]
    pub(crate) const fn index(&self) -> u64 {
        self.index
    }
}

pub(crate) fn encode_bin<T: Serialize>(val: &T) -> Result<Vec<u8>> {
    postcard::to_stdvec(val).map_err(|e| Error::Codec(format!("postcard encode error: {e}")))
}

pub(crate) fn decode_bin<T: DeserializeOwned>(raw: &[u8]) -> Result<T> {
    postcard::from_bytes(raw).map_err(|e| Error::Codec(format!("postcard decode error: {e}")))
}
