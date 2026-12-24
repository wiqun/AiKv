//! MultiRaft 共识与节点间传输组件 (`cluster`).

mod append_worker;
mod batcher;
mod control;
mod data_sm;
mod durable_barrier;
mod group_registry;
mod membership;
mod meta_sm;
mod migration;
mod network;
mod node;
mod node_support;
mod raft_log_db;
mod reconciler;
mod route;
mod rpc;
mod rpc_router;
mod slot_fence;
mod snapshot_transfer;
mod sync;
mod types;

#[cfg(test)]
mod membership_tests;
#[cfg(test)]
mod reconciler_tests;
#[cfg(test)]
mod tests;

pub(crate) use node::{ClusterInfoSummary, ClusterNode, PreparedSlot};
pub(crate) use raft_log_db::RaftLogMetrics;
pub(crate) use route::{MetaCommand, RouteSnapshot, SlotState};
pub(crate) use types::{GroupId, NodeEndpoint, NodeId};

#[cfg(test)]
pub(crate) use types::{GroupRole, META_GROUP_ID, data_group_id};
