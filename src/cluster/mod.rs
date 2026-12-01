//! MultiRaft 共识与节点间传输组件 (`cluster`).

pub(crate) mod append_worker;
pub mod batcher;
pub mod data_sm;
pub mod meta_sm;
pub mod migration;
pub mod network;
pub mod node;
pub mod raft_log_db;
pub mod route;
pub mod rpc;
pub mod sync;
pub mod types;

#[cfg(test)]
mod tests;

pub use batcher::AppendBatcher;
pub use migration::{MigrationStatus, MigrationSummary};
pub use node::ClusterNode;
pub use raft_log_db::RaftLogDB;
pub use route::{GroupTopology, MetaCommand, RouteSnapshot, RouteStore, SlotEntry, SlotState};
pub use types::{GroupId, GroupRole, META_GROUP_ID, NodeEndpoint, NodeId, data_group_id};
