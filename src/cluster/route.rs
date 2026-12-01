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

    /// 校验本地节点对目标 `Slot` 的服务资格与重定向语义 (`MOVED`/`ASK`/`CLUSTERDOWN`).
    pub fn route_slot(
        &self,
        local_node: NodeId,
        slot: u16,
        is_write: bool,
        asking: bool,
    ) -> Result<GroupId> {
        let entry = self
            .slot_entry(slot)
            .ok_or_else(|| Error::ClusterDown("slot out of range".into()))?;
        if entry.group_id == 0 {
            return Err(Error::ClusterDown("slot not assigned".into()));
        }
        let target_gid = match entry.state {
            SlotState::Stable => entry.group_id,
            SlotState::Migrating { target_group } => {
                if asking {
                    if self.is_group_leader(target_group, local_node) {
                        return Err(Error::TryAgain(format!("slot {slot} migrating")));
                    }
                    return Err(self.ask_err(slot, target_group));
                }
                entry.group_id
            }
            SlotState::CuttingOver { target_group } => {
                if is_write {
                    if asking && self.is_group_leader(target_group, local_node) {
                        return Err(Error::TryAgain(format!("slot {slot} cutting over")));
                    }
                    return Err(self.ask_err(slot, target_group));
                }
                entry.group_id
            }
            SlotState::Importing { .. } => {
                if !asking {
                    return Err(self.moved_err(slot, entry.group_id));
                }
                entry.group_id
            }
        };

        let topo = self
            .groups
            .get(&target_gid)
            .ok_or_else(|| Error::ClusterDown("data group missing".into()))?;
        if topo.leader == Some(local_node) {
            return Ok(target_gid);
        }
        Err(self.moved_err(slot, target_gid))
    }

    fn is_group_leader(&self, group_id: GroupId, node_id: NodeId) -> bool {
        self.groups.get(&group_id).and_then(|g| g.leader) == Some(node_id)
    }

    fn moved_err(&self, slot: u16, group_id: GroupId) -> Error {
        match self.group_leader_endpoint(group_id) {
            Some(ep) => Error::Moved {
                slot,
                addr: ep.client_addr.clone(),
            },
            None => Error::ClusterDown(format!("group {group_id} has no leader")),
        }
    }

    fn ask_err(&self, slot: u16, group_id: GroupId) -> Error {
        match self.group_leader_endpoint(group_id) {
            Some(ep) => Error::Ask {
                slot,
                addr: ep.client_addr.clone(),
            },
            None => Error::TryAgain(format!("slot {slot} cutting over")),
        }
    }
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
        assert_eq!(snap.route_slot(1, 10, true, false).expect("local"), 1);
        assert!(matches!(
            snap.route_slot(2, 10, true, false),
            Err(Error::Moved { slot: 10, ref addr }) if addr == "127.0.0.1:7001"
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
            snap.route_slot(1, 10, true, false),
            Err(Error::Ask { slot: 10, ref addr }) if addr == "127.0.0.1:7002"
        ));
        apply_meta_command(
            &mut snap,
            &MetaCommand::CommitSlotOwner {
                slot: 10,
                new_group: 2,
            },
        );
        assert_eq!(snap.route_slot(2, 10, true, false).expect("migrated"), 2);
    }
}
