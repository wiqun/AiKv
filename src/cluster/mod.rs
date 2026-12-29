//! MultiRaft 共识与节点间传输组件 (`cluster`).

mod consensus;
mod control;
mod durable_barrier;
mod group_registry;
mod membership;
mod migration;
mod node;
mod raft_core;
mod ready_driver;
mod ready_net;
mod reconciler;
mod route;
mod rpc;
mod rpc_router;
mod shared_wal;
mod shared_wal_io;
mod slot_apply;
mod slot_fence;
mod snapshot_ready;
mod snapshot_transfer;
mod sync;
mod types;

#[cfg(test)]
mod membership_tests;
#[cfg(test)]
mod ready_fetch_tests;
#[cfg(test)]
mod ready_migration_tests;
#[cfg(test)]
mod ready_tests;
#[cfg(test)]
mod reconciler_tests;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod tests_witness;

pub(crate) use node::{ClusterNode, PreparedSlot};
pub(crate) use route::{MetaCommand, RouteSnapshot, SlotState};
pub(crate) use types::{ClusterInfoSummary, GroupId, NodeEndpoint, NodeId, RaftLogMetrics};

#[cfg(test)]
pub(crate) use types::{GroupRole, META_GROUP_ID, data_group_id};
