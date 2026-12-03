//! 单一权威路由快照 (`RouteSnapshot`), `RouteStore` (`ArcSwap`) 与 `Slot` 状态机转移.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use arc_swap::ArcSwap;
use serde::{Deserialize, Serialize};

use crate::cluster::types::{GroupId, NodeEndpoint, NodeId, data_group_id};
use crate::common::{Error, Result, SLOT_COUNT};

/// `Slot` 归属与迁移生命周期状态.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SlotState {
    Stable,
    Migrating { target_group: GroupId },
    Importing { source_group: GroupId },
    CuttingOver { target_group: GroupId },
}

/// 单个 `Slot` 的路由条目.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SlotEntry {
    pub group_id: GroupId,
    pub state: SlotState,
}

/// 单个 `DataGroup` 的副本成员与 Leader 拓扑.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GroupTopology {
    pub group_id: GroupId,
    pub members: BTreeSet<NodeId>,
    pub leader: Option<NodeId>,
}

/// 由 `MetaRaft` 原子发布的不可变全局路由快照.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RouteSnapshot {
    pub version: u64,
    pub nodes: BTreeMap<NodeId, NodeEndpoint>,
    pub groups: BTreeMap<GroupId, GroupTopology>,
    pub slots: Vec<SlotEntry>,
}

impl RouteSnapshot {
    pub fn new_empty() -> Self {
        Self {
            version: 0,
            nodes: BTreeMap::new(),
            groups: BTreeMap::new(),
            slots: vec![
                SlotEntry {
                    group_id: 0,
                    state: SlotState::Stable,
                };
                SLOT_COUNT as usize
            ],
        }
    }

    /// 将 `0..16384` `Slot` 均匀分配给 `1..=group_count` `DataGroup`.
    pub fn new_uniform(nodes: BTreeMap<NodeId, NodeEndpoint>, group_count: u16) -> Self {
        let count = group_count.max(1);
        let members: BTreeSet<NodeId> = nodes.keys().copied().collect();
        let leader = members.iter().next().copied();
        let mut groups = BTreeMap::new();
        for idx in 0..count {
            let gid = data_group_id(idx);
            groups.insert(
                gid,
                GroupTopology {
                    group_id: gid,
                    members: members.clone(),
                    leader,
                },
            );
        }
        let mut slots = Vec::with_capacity(SLOT_COUNT as usize);
        for slot in 0..SLOT_COUNT as u32 {
            let idx = (slot * u32::from(count) / u32::from(SLOT_COUNT)) as u16;
            slots.push(SlotEntry {
                group_id: data_group_id(idx),
                state: SlotState::Stable,
            });
        }
        Self {
            version: 1,
            nodes,
            groups,
            slots,
        }
    }

    pub(crate) fn from_peers_uniform(
        peers: &[NodeEndpoint],
        data_group_count: u16,
        clear_leaders: bool,
    ) -> Self {
        let nodes: BTreeMap<NodeId, NodeEndpoint> =
            peers.iter().cloned().map(|ep| (ep.node_id, ep)).collect();
        let mut snap = Self::new_uniform(nodes, data_group_count);
        if clear_leaders {
            for g in snap.groups.values_mut() {
                g.leader = None;
            }
        }
        snap
    }

    pub fn slot_entry(&self, slot: u16) -> Option<&SlotEntry> {
        self.slots.get(slot as usize)
    }

    /// 合并返回指定 `DataGroup` 当前归属的连续 `[start, end_exclusive)` `Slot` 区间.
    pub fn group_slot_ranges(&self, group_id: GroupId) -> Vec<(u16, u16)> {
        let mut ranges = Vec::new();
        let mut start: Option<u16> = None;
        for (idx, entry) in self.slots.iter().enumerate() {
            let owned = entry.group_id == group_id;
            match (start, owned) {
                (None, true) => start = Some(idx as u16),
                (Some(s), false) => {
                    ranges.push((s, idx as u16));
                    start = None;
                }
                _ => {}
            }
        }
        if let Some(s) = start {
            ranges.push((s, SLOT_COUNT));
        }
        ranges
    }

    pub fn group_leader_endpoint(&self, group_id: GroupId) -> Option<&NodeEndpoint> {
        let topo = self.groups.get(&group_id)?;
        let leader_id = topo.leader?;
        self.nodes.get(&leader_id)
    }

    fn resolve_group_leader<FLeader>(&self, gid: GroupId, live_leader: &FLeader) -> Option<NodeId>
    where
        FLeader: Fn(GroupId) -> Option<Option<NodeId>>,
    {
        match live_leader(gid) {
            Some(live) => live,
            None => self.groups.get(&gid).and_then(|g| g.leader),
        }
    }

    /// 校验本地节点对目标 `Slot` 的服务资格与重定向语义 (`MOVED`/`ASK`/`TRYAGAIN`/`CLUSTERDOWN`).
    pub(crate) fn authorize_slot_with<FLeader, FRole>(
        &self,
        local_node: NodeId,
        query: SlotAccess,
        live_leader: FLeader,
        is_local_leader: FRole,
    ) -> Result<GroupId>
    where
        FLeader: Fn(GroupId) -> Option<Option<NodeId>>,
        FRole: Fn(GroupId) -> bool,
    {
        if self.version == 0 {
            return Err(Error::ClusterDown("cluster is initializing".into()));
        }
        let entry = self
            .slot_entry(query.slot)
            .ok_or_else(|| Error::ClusterDown("slot out of range".into()))?;
        if entry.group_id == 0 {
            return Err(Error::ClusterDown("slot not assigned".into()));
        }
        let target_gid =
            self.resolve_target_group(local_node, query, entry, &live_leader, &is_local_leader)?;
        if is_local_leader(target_gid) {
            return Ok(target_gid);
        }
        let topo = self
            .groups
            .get(&target_gid)
            .ok_or_else(|| Error::ClusterDown("data group missing".into()))?;
        if !query.is_write && query.readonly_conn && topo.members.contains(&local_node) {
            return Ok(target_gid);
        }
        let lid = self.resolve_group_leader(target_gid, &live_leader);
        Err(self.moved_or_tryagain(
            local_node,
            query.slot,
            lid,
            &format!("group {target_gid} leader election in progress"),
        ))
    }

    fn resolve_target_group<FLeader, FRole>(
        &self,
        local_node: NodeId,
        query: SlotAccess,
        entry: &SlotEntry,
        live_leader: &FLeader,
        is_local_leader: &FRole,
    ) -> Result<GroupId>
    where
        FLeader: Fn(GroupId) -> Option<Option<NodeId>>,
        FRole: Fn(GroupId) -> bool,
    {
        let resolve_leader = |gid| self.resolve_group_leader(gid, live_leader);
        match entry.state {
            SlotState::Stable => Ok(entry.group_id),
            SlotState::Migrating { target_group } if query.asking => {
                if is_local_leader(target_group) {
                    return Err(Error::TryAgain(format!("slot {} migrating", query.slot)));
                }
                Err(self.ask_or_tryagain(
                    local_node,
                    query.slot,
                    resolve_leader(target_group),
                    &format!("slot {} migrating", query.slot),
                ))
            }
            SlotState::Migrating { .. } => Ok(entry.group_id),
            SlotState::CuttingOver { target_group } if query.is_write => {
                if query.asking && is_local_leader(target_group) {
                    return Err(Error::TryAgain(format!("slot {} cutting over", query.slot)));
                }
                Err(self.ask_or_tryagain(
                    local_node,
                    query.slot,
                    resolve_leader(target_group),
                    &format!("slot {} cutting over", query.slot),
                ))
            }
            SlotState::CuttingOver { .. } => Ok(entry.group_id),
            SlotState::Importing { .. } if !query.asking => Err(self.moved_or_tryagain(
                local_node,
                query.slot,
                resolve_leader(entry.group_id),
                &format!("group {} leader election in progress", entry.group_id),
            )),
            SlotState::Importing { .. } => Ok(entry.group_id),
        }
    }

    pub fn moved_or_tryagain(
        &self,
        local_node: NodeId,
        slot: u16,
        leader_id: Option<NodeId>,
        reason: &str,
    ) -> Error {
        if let Some(lid) = leader_id
            && lid != local_node
            && let Some(ep) = self.nodes.get(&lid)
        {
            return Error::Moved {
                slot,
                addr: ep.client_addr.clone(),
            };
        }
        Error::TryAgain(reason.to_string())
    }

    pub fn ask_or_tryagain(
        &self,
        local_node: NodeId,
        slot: u16,
        leader_id: Option<NodeId>,
        reason: &str,
    ) -> Error {
        if let Some(lid) = leader_id
            && lid != local_node
            && let Some(ep) = self.nodes.get(&lid)
        {
            return Error::Ask {
                slot,
                addr: ep.client_addr.clone(),
            };
        }
        Error::TryAgain(reason.to_string())
    }

    #[cfg(test)]
    pub(crate) fn route_slot_for_test(
        &self,
        local_node: NodeId,
        slot: u16,
        is_write: bool,
        asking: bool,
        readonly_conn: bool,
    ) -> Result<GroupId> {
        self.authorize_slot_with(
            local_node,
            SlotAccess {
                slot,
                is_write,
                asking,
                readonly_conn,
            },
            |_| None,
            |gid| self.groups.get(&gid).and_then(|g| g.leader) == Some(local_node),
        )
    }
}

/// 单次 `Slot` 路由访问上下文.
#[derive(Debug, Clone, Copy)]
pub(crate) struct SlotAccess {
    pub(crate) slot: u16,
    pub(crate) is_write: bool,
    pub(crate) asking: bool,
    pub(crate) readonly_conn: bool,
}

/// `MetaRaft` 受理的拓扑与槽位状态变更命令.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum MetaCommand {
    InitTopology(RouteSnapshot),
    RegisterNode(NodeEndpoint),
    RemoveNode(NodeId),
    UpdateGroupLeader {
        group_id: GroupId,
        leader: Option<NodeId>,
    },
    UpdateGroupMembers {
        group_id: GroupId,
        members: BTreeSet<NodeId>,
    },
    SetSlotState {
        slot: u16,
        state: SlotState,
    },
    CommitSlotOwner {
        slot: u16,
        new_group: GroupId,
    },
    SetSlotRangeState {
        slot_start: u16,
        slot_end: u16,
        state: SlotState,
    },
    CommitSlotRangeOwner {
        slot_start: u16,
        slot_end: u16,
        new_group: GroupId,
    },
}

fn group_entry_mut(snap: &mut RouteSnapshot, group_id: GroupId) -> &mut GroupTopology {
    snap.groups
        .entry(group_id)
        .or_insert_with(|| GroupTopology {
            group_id,
            members: BTreeSet::new(),
            leader: None,
        })
}

/// 将已提交 `MetaCommand` 确定性应用至 `RouteSnapshot` 并推进版本号.
pub fn apply_meta_command(snap: &mut RouteSnapshot, cmd: &MetaCommand) {
    match cmd {
        MetaCommand::InitTopology(next) => {
            if snap.version > 0 {
                return;
            }
            *snap = next.clone();
            snap.version = snap.version.max(1);
            return;
        }
        MetaCommand::RegisterNode(ep) => {
            snap.nodes.insert(ep.node_id, ep.clone());
        }
        MetaCommand::RemoveNode(node_id) => {
            snap.nodes.remove(node_id);
        }
        MetaCommand::UpdateGroupLeader { group_id, leader } => {
            group_entry_mut(snap, *group_id).leader = *leader;
        }
        MetaCommand::UpdateGroupMembers { group_id, members } => {
            group_entry_mut(snap, *group_id).members = members.clone();
        }
        MetaCommand::SetSlotState { slot, state } => {
            if let Some(entry) = snap.slots.get_mut(*slot as usize) {
                entry.state = *state;
            }
        }
        MetaCommand::CommitSlotOwner { slot, new_group } => {
            if let Some(entry) = snap.slots.get_mut(*slot as usize) {
                entry.group_id = *new_group;
                entry.state = SlotState::Stable;
            }
        }
        MetaCommand::SetSlotRangeState {
            slot_start,
            slot_end,
            state,
        } => {
            let end = (*slot_end).min(SLOT_COUNT) as usize;
            for entry in snap.slots.iter_mut().take(end).skip(*slot_start as usize) {
                entry.state = *state;
            }
        }
        MetaCommand::CommitSlotRangeOwner {
            slot_start,
            slot_end,
            new_group,
        } => {
            let end = (*slot_end).min(SLOT_COUNT) as usize;
            for entry in snap.slots.iter_mut().take(end).skip(*slot_start as usize) {
                entry.group_id = *new_group;
                entry.state = SlotState::Stable;
            }
        }
    }
    snap.version = snap.version.saturating_add(1);
}

/// 无锁读取, 原子发布的 `RouteSnapshot` 句柄.
#[derive(Clone)]
pub struct RouteStore {
    inner: Arc<ArcSwap<RouteSnapshot>>,
}

impl RouteStore {
    pub fn new(initial: RouteSnapshot) -> Self {
        Self {
            inner: Arc::new(ArcSwap::from_pointee(initial)),
        }
    }

    pub fn load(&self) -> arc_swap::Guard<Arc<RouteSnapshot>> {
        self.inner.load()
    }

    pub fn publish(&self, snapshot: RouteSnapshot) {
        self.inner.store(Arc::new(snapshot));
    }
}

pub(crate) fn map_raft_write_err_for_slot(
    route_store: &RouteStore,
    local_node: NodeId,
    slot: u16,
    err: openraft::error::RaftError<
        crate::cluster::types::ClusterTypeConfig,
        openraft::error::ClientWriteError<crate::cluster::types::ClusterTypeConfig>,
    >,
) -> Error {
    if let openraft::error::RaftError::APIError(
        openraft::error::ClientWriteError::ForwardToLeader(fwd),
    ) = err
    {
        return forward_to_slot_err(route_store, local_node, slot, &fwd);
    }
    Error::Cluster(err.to_string())
}

pub(crate) fn map_raft_read_err_for_slot(
    route_store: &RouteStore,
    local_node: NodeId,
    slot: u16,
    err: openraft::error::RaftError<
        crate::cluster::types::ClusterTypeConfig,
        openraft::error::LinearizableReadError<crate::cluster::types::ClusterTypeConfig>,
    >,
) -> Error {
    use openraft::error::{LinearizableReadError, RaftError};
    match err {
        RaftError::APIError(LinearizableReadError::ForwardToLeader(fwd)) => {
            forward_to_slot_err(route_store, local_node, slot, &fwd)
        }
        RaftError::APIError(LinearizableReadError::QuorumNotEnough(e)) => {
            Error::TryAgain(format!("slot {slot} quorum not ready: {e}"))
        }
        other => Error::Cluster(other.to_string()),
    }
}

fn forward_to_slot_err(
    route_store: &RouteStore,
    local_node: NodeId,
    slot: u16,
    fwd: &openraft::error::ForwardToLeader<crate::cluster::types::ClusterTypeConfig>,
) -> Error {
    use openraft::error::ForwardReason;
    match fwd.reason {
        ForwardReason::LeadershipTransfer => {
            Error::TryAgain(format!("slot {slot} leadership transfer in progress"))
        }
        ForwardReason::LeaseExpired => Error::TryAgain(format!("slot {slot} leader lease expired")),
        ForwardReason::NotLeader => route_store.load().moved_or_tryagain(
            local_node,
            slot,
            fwd.leader_id,
            "group leader election in progress",
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clu_route_01_uniform_partition_ranges_and_redirects() {
        let mut nodes = BTreeMap::new();
        nodes.insert(
            1,
            NodeEndpoint {
                node_id: 1,
                client_addr: "127.0.0.1:7001".into(),
                raft_addr: "127.0.0.1:17001".into(),
            },
        );
        nodes.insert(
            2,
            NodeEndpoint {
                node_id: 2,
                client_addr: "127.0.0.1:7002".into(),
                raft_addr: "127.0.0.1:17002".into(),
            },
        );
        let mut snap = RouteSnapshot::new_uniform(nodes, 4);
        assert_eq!(snap.slots.len(), SLOT_COUNT as usize);
        assert_eq!(snap.group_slot_ranges(1), vec![(0, 4096)]);
        assert_eq!(snap.group_slot_ranges(4), vec![(12288, 16384)]);
        assert_eq!(
            snap.route_slot_for_test(1, 10, true, false, false)
                .expect("local"),
            1
        );
        assert!(matches!(
            snap.route_slot_for_test(2, 10, true, false, false),
            Err(Error::Moved { slot: 10, ref addr }) if addr == "127.0.0.1:7001"
        ));
        // READONLY 副本读放行, 写拒绝, 非成员节点拒绝
        assert_eq!(
            snap.route_slot_for_test(2, 10, false, false, true)
                .expect("readonly replica"),
            1
        );
        assert!(matches!(
            snap.route_slot_for_test(2, 10, true, false, true),
            Err(Error::Moved { slot: 10, .. })
        ));
        assert!(matches!(
            snap.route_slot_for_test(99, 10, false, false, true),
            Err(Error::Moved { slot: 10, .. })
        ));

        apply_meta_command(
            &mut snap,
            &MetaCommand::UpdateGroupLeader {
                group_id: 2,
                leader: Some(2),
            },
        );
        apply_meta_command(
            &mut snap,
            &MetaCommand::SetSlotState {
                slot: 10,
                state: SlotState::CuttingOver { target_group: 2 },
            },
        );
        assert!(matches!(
            snap.route_slot_for_test(1, 10, true, false, false),
            Err(Error::Ask { slot: 10, ref addr }) if addr == "127.0.0.1:7002"
        ));
        apply_meta_command(
            &mut snap,
            &MetaCommand::SetSlotState {
                slot: 11,
                state: SlotState::Importing { source_group: 2 },
            },
        );
        assert!(matches!(
            snap.route_slot_for_test(1, 11, false, false, false),
            Err(Error::TryAgain(_))
        ));
        assert_eq!(
            snap.route_slot_for_test(1, 11, false, true, false)
                .expect("importing asking"),
            1
        );
        apply_meta_command(
            &mut snap,
            &MetaCommand::CommitSlotOwner {
                slot: 10,
                new_group: 2,
            },
        );
        assert_eq!(
            snap.route_slot_for_test(2, 10, true, false, false)
                .expect("migrated"),
            2
        );

        // version == 0 返回 ClusterDown; 无 Leader 返回 TryAgain
        let empty = RouteSnapshot::new_empty();
        assert!(matches!(
            empty.route_slot_for_test(1, 10, false, false, false),
            Err(Error::ClusterDown(_))
        ));
        apply_meta_command(
            &mut snap,
            &MetaCommand::UpdateGroupLeader {
                group_id: 2,
                leader: None,
            },
        );
        assert!(matches!(
            snap.route_slot_for_test(1, 10, true, false, false),
            Err(Error::TryAgain(_))
        ));
    }

    #[test]
    fn hosted_group_mid_election_returns_tryagain_instead_of_stale_moved() {
        let mut nodes = BTreeMap::new();
        for id in 1..=3 {
            nodes.insert(
                id,
                NodeEndpoint {
                    node_id: id,
                    client_addr: format!("127.0.0.1:{}", 7000 + id),
                    raft_addr: format!("127.0.0.1:{}", 17000 + id),
                },
            );
        }
        let snap = RouteSnapshot::new_uniform(nodes, 1);
        let query = SlotAccess {
            slot: 0,
            is_write: true,
            asking: false,
            readonly_conn: false,
        };
        // 本地节点 2 承载该组且正处于选主中 (Some(None)), 不得回退快照中的旧 Leader 1
        assert!(matches!(
            snap.authorize_slot_with(2, query, |_| Some(None), |_| false),
            Err(Error::TryAgain(_))
        ));
        // 本地节点 2 未承载该组 (None) 时, 按快照返回指向节点 1 的 MOVED
        assert!(matches!(
            snap.authorize_slot_with(2, query, |_| None, |_| false),
            Err(Error::Moved { slot: 0, ref addr }) if addr == "127.0.0.1:7001"
        ));
    }

    #[test]
    fn map_raft_read_err_maps_quorum_not_enough_to_try_again() {
        use openraft::errors::{LinearizableReadError, QuorumNotEnough, RaftError};
        use std::collections::BTreeSet;

        let store = RouteStore::new(RouteSnapshot::new_empty());
        let err = RaftError::APIError(LinearizableReadError::QuorumNotEnough(QuorumNotEnough {
            cluster: "[{1, 2, 3}]".into(),
            got: BTreeSet::from([2]),
        }));
        let mapped = map_raft_read_err_for_slot(&store, 2, 42, err);
        assert!(matches!(mapped, Error::TryAgain(_)));
    }

    #[test]
    fn map_raft_forward_reason_distinguishes_transfer_and_not_leader() {
        use openraft::error::{
            ClientWriteError, ForwardReason, ForwardToLeader, LinearizableReadError, RaftError,
        };

        let mut nodes = BTreeMap::new();
        for id in 1..=2 {
            nodes.insert(
                id,
                NodeEndpoint {
                    node_id: id,
                    client_addr: format!("127.0.0.1:{}", 7000 + id),
                    raft_addr: format!("127.0.0.1:{}", 17000 + id),
                },
            );
        }
        let store = RouteStore::new(RouteSnapshot::new_uniform(nodes, 1));

        let transfer_fwd = ForwardToLeader {
            leader_id: Some(2),
            leader_node: None,
            reason: ForwardReason::LeadershipTransfer,
        };
        assert!(matches!(
            map_raft_write_err_for_slot(
                &store,
                1,
                42,
                RaftError::APIError(ClientWriteError::ForwardToLeader(transfer_fwd.clone())),
            ),
            Error::TryAgain(_)
        ));
        assert!(matches!(
            map_raft_read_err_for_slot(
                &store,
                1,
                42,
                RaftError::APIError(LinearizableReadError::ForwardToLeader(transfer_fwd)),
            ),
            Error::TryAgain(_)
        ));

        let lease_fwd = ForwardToLeader {
            leader_id: Some(2),
            leader_node: None,
            reason: ForwardReason::LeaseExpired,
        };
        assert!(matches!(
            map_raft_read_err_for_slot(
                &store,
                1,
                42,
                RaftError::APIError(LinearizableReadError::ForwardToLeader(lease_fwd)),
            ),
            Error::TryAgain(_)
        ));

        let not_leader_fwd = ForwardToLeader {
            leader_id: Some(2),
            leader_node: None,
            reason: ForwardReason::NotLeader,
        };
        assert!(matches!(
            map_raft_write_err_for_slot(
                &store,
                1,
                42,
                RaftError::APIError(ClientWriteError::ForwardToLeader(not_leader_fwd)),
            ),
            Error::Moved { slot: 42, ref addr } if addr == "127.0.0.1:7002"
        ));
    }
}
