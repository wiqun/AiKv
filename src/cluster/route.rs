//! 单一权威路由快照 (`RouteSnapshot`), `RouteStore` (`ArcSwap`) 与 `Slot` 状态机转移.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration;

use arc_swap::ArcSwap;
use serde::{Deserialize, Serialize};
use tokio::sync::watch;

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

/// 副本成员变更执行阶段.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum MembershipChangePhase {
    AddingLearner,
    PromotingVoter,
    RemovingOld,
}

/// `DataGroup` 副本角色: 完整业务数据副本或仅参与投票与日志确认的轻仲裁 `Witness`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum ReplicaRole {
    #[default]
    DataReplica,
    Witness,
}

/// 单个 `DataGroup` 的在途副本成员变更意图 (严格与已生效 `members` 隔离).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct MembershipChange {
    pub phase: MembershipChangePhase,
    pub add_node: Option<NodeId>,
    pub remove_node: Option<NodeId>,
    #[serde(default)]
    pub add_role: ReplicaRole,
}

/// 单个 `DataGroup` 的副本成员与 Leader 拓扑.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GroupTopology {
    pub group_id: GroupId,
    pub members: BTreeSet<NodeId>,
    #[serde(default)]
    pub witnesses: BTreeSet<NodeId>,
    pub leader: Option<NodeId>,
    #[serde(default)]
    pub pending_change: Option<MembershipChange>,
}

impl GroupTopology {
    pub fn is_witness(&self, node_id: NodeId) -> bool {
        self.witnesses.contains(&node_id)
    }

    pub fn data_replica_count(&self) -> usize {
        self.members
            .iter()
            .filter(|id| !self.witnesses.contains(id))
            .count()
    }

    pub fn data_replicas(&self) -> impl Iterator<Item = NodeId> + '_ {
        self.members
            .iter()
            .copied()
            .filter(|id| !self.witnesses.contains(id))
    }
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

    /// 将 `0..16384` `Slot` 均匀分配给 `1..=group_count` `DataGroup`, 成员覆盖全部节点.
    pub fn new_uniform(nodes: BTreeMap<NodeId, NodeEndpoint>, group_count: u16) -> Self {
        let rf = nodes.len().clamp(1, u16::MAX as usize) as u16;
        Self::new_uniform_with_rf(nodes, group_count, rf)
    }

    /// 将 `0..16384` `Slot` 均匀分配给 `1..=group_count` `DataGroup`, 并按 `replication_factor` 均衡分配副本.
    pub fn new_uniform_with_rf(
        nodes: BTreeMap<NodeId, NodeEndpoint>,
        group_count: u16,
        replication_factor: u16,
    ) -> Self {
        Self::new_uniform_with_rf_and_witness(nodes, group_count, replication_factor, 0)
    }

    /// 将 `0..16384` `Slot` 均匀分配给 `1..=group_count` `DataGroup`, 可选按 `witness_replicas` 轮转指派轻仲裁 `Witness`.
    pub fn new_uniform_with_rf_and_witness(
        nodes: BTreeMap<NodeId, NodeEndpoint>,
        group_count: u16,
        replication_factor: u16,
        witness_replicas: u16,
    ) -> Self {
        let count = group_count.max(1);
        let sorted_ids: Vec<NodeId> = nodes.keys().copied().collect();
        let placement = plan_initial_group_members(&sorted_ids, count, replication_factor);
        let mut witness_counts: BTreeMap<NodeId, usize> =
            sorted_ids.iter().map(|&id| (id, 0)).collect();
        let mut groups = BTreeMap::new();
        for (gid, members) in placement {
            let witnesses =
                pick_group_witnesses(&members, usize::from(witness_replicas), &mut witness_counts);
            let leader = members.iter().copied().find(|id| !witnesses.contains(id));
            groups.insert(
                gid,
                GroupTopology {
                    group_id: gid,
                    members,
                    witnesses,
                    leader,
                    pending_change: None,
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

    #[cfg(test)]
    pub(crate) fn from_peers_uniform(
        peers: &[NodeEndpoint],
        data_group_count: u16,
        clear_leaders: bool,
    ) -> Self {
        let rf = peers.len().clamp(1, u16::MAX as usize) as u16;
        Self::from_peers_uniform_with_rf(peers, data_group_count, rf, clear_leaders)
    }

    #[cfg(test)]
    pub(crate) fn from_peers_uniform_with_rf(
        peers: &[NodeEndpoint],
        data_group_count: u16,
        replication_factor: u16,
        clear_leaders: bool,
    ) -> Self {
        Self::from_peers_uniform_with_rf_and_witness(
            peers,
            data_group_count,
            replication_factor,
            0,
            clear_leaders,
        )
    }

    pub(crate) fn from_peers_uniform_with_rf_and_witness(
        peers: &[NodeEndpoint],
        data_group_count: u16,
        replication_factor: u16,
        witness_replicas: u16,
        clear_leaders: bool,
    ) -> Self {
        let nodes: BTreeMap<NodeId, NodeEndpoint> =
            peers.iter().cloned().map(|ep| (ep.node_id, ep)).collect();
        let mut snap = Self::new_uniform_with_rf_and_witness(
            nodes,
            data_group_count,
            replication_factor,
            witness_replicas,
        );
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
        let topo = self
            .groups
            .get(&target_gid)
            .ok_or_else(|| Error::ClusterDown("data group missing".into()))?;
        if is_local_leader(target_gid) {
            if topo.is_witness(local_node) {
                return Err(Error::TryAgain(format!(
                    "witness node cannot serve slot {} traffic",
                    query.slot
                )));
            }
            return Ok(target_gid);
        }
        if !query.is_write
            && query.readonly_conn
            && topo.members.contains(&local_node)
            && !topo.is_witness(local_node)
        {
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
    SetGroupWitnesses {
        group_id: GroupId,
        witnesses: BTreeSet<NodeId>,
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
    BeginMembershipChange {
        group_id: GroupId,
        change: MembershipChange,
    },
    AdvanceMembershipChange {
        group_id: GroupId,
        phase: MembershipChangePhase,
    },
    CommitMembershipChange {
        group_id: GroupId,
        members: BTreeSet<NodeId>,
    },
    AbortMembershipChange {
        group_id: GroupId,
    },
}

fn group_entry_mut(snap: &mut RouteSnapshot, group_id: GroupId) -> &mut GroupTopology {
    snap.groups
        .entry(group_id)
        .or_insert_with(|| GroupTopology {
            group_id,
            members: BTreeSet::new(),
            witnesses: BTreeSet::new(),
            leader: None,
            pending_change: None,
        })
}

fn apply_membership_command(snap: &mut RouteSnapshot, cmd: &MetaCommand) {
    match cmd {
        MetaCommand::BeginMembershipChange { group_id, change } => {
            if let Some(topo) = snap.groups.get_mut(group_id)
                && topo.pending_change.is_none()
            {
                topo.pending_change = Some(*change);
            }
        }
        MetaCommand::AdvanceMembershipChange { group_id, phase } => {
            if let Some(topo) = snap.groups.get_mut(group_id)
                && let Some(ref mut ch) = topo.pending_change
            {
                ch.phase = *phase;
            }
        }
        MetaCommand::CommitMembershipChange { group_id, members } => {
            let topo = group_entry_mut(snap, *group_id);
            let pending = topo.pending_change.take();
            topo.members = members.clone();
            topo.witnesses.retain(|nid| topo.members.contains(nid));
            if let Some(ch) = pending
                && ch.add_role == ReplicaRole::Witness
                && let Some(add_id) = ch.add_node
                && topo.members.contains(&add_id)
                && topo.members.len().saturating_sub(topo.witnesses.len() + 1) >= 2
            {
                topo.witnesses.insert(add_id);
            }
            if let Some(lid) = topo.leader
                && (!topo.members.contains(&lid) || topo.witnesses.contains(&lid))
            {
                topo.leader = None;
            }
        }
        MetaCommand::AbortMembershipChange { group_id } => {
            if let Some(topo) = snap.groups.get_mut(group_id) {
                topo.pending_change = None;
            }
        }
        _ => {}
    }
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
            let topo = group_entry_mut(snap, *group_id);
            topo.members = members.clone();
            topo.witnesses.retain(|nid| topo.members.contains(nid));
        }
        MetaCommand::SetGroupWitnesses {
            group_id,
            witnesses,
        } => {
            let topo = group_entry_mut(snap, *group_id);
            let valid_subset = witnesses.iter().all(|nid| topo.members.contains(nid));
            let keeps_two_data =
                witnesses.is_empty() || topo.members.len().saturating_sub(witnesses.len()) >= 2;
            if valid_subset && keeps_two_data {
                topo.witnesses = witnesses.clone();
                if let Some(lid) = topo.leader
                    && topo.witnesses.contains(&lid)
                {
                    topo.leader = None;
                }
            }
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
        MetaCommand::BeginMembershipChange { .. }
        | MetaCommand::AdvanceMembershipChange { .. }
        | MetaCommand::CommitMembershipChange { .. }
        | MetaCommand::AbortMembershipChange { .. } => {
            apply_membership_command(snap, cmd);
        }
    }
    snap.version = snap.version.saturating_add(1);
}

/// 无锁读取, 原子发布并支持版本事件通知的 `RouteSnapshot` 句柄.
#[derive(Clone)]
pub struct RouteStore {
    inner: Arc<ArcSwap<RouteSnapshot>>,
    version_tx: Arc<watch::Sender<u64>>,
}

impl RouteStore {
    pub fn new(initial: RouteSnapshot) -> Self {
        let (tx, _) = watch::channel(initial.version);
        Self {
            inner: Arc::new(ArcSwap::from_pointee(initial)),
            version_tx: Arc::new(tx),
        }
    }

    pub fn load(&self) -> arc_swap::Guard<Arc<RouteSnapshot>> {
        self.inner.load()
    }

    pub fn publish(&self, snapshot: RouteSnapshot) {
        let ver = snapshot.version;
        self.inner.store(Arc::new(snapshot));
        self.version_tx.send_replace(ver);
    }

    pub(crate) fn subscribe_version(&self) -> watch::Receiver<u64> {
        self.version_tx.subscribe()
    }

    /// 事件驱动等待本地 `RouteSnapshot::version >= target_ver`, 超时返回 `Error::TryAgain`.
    pub(crate) async fn wait_version(&self, target_ver: u64, timeout: Duration) -> Result<()> {
        if self.inner.load().version >= target_ver {
            return Ok(());
        }
        let mut rx = self.version_tx.subscribe();
        let wait_fut = async {
            loop {
                if self.inner.load().version >= target_ver {
                    return Ok(());
                }
                if rx.changed().await.is_err() {
                    return Err(Error::TryAgain("route store closed".into()));
                }
            }
        };
        match tokio::time::timeout(timeout, wait_fut).await {
            Ok(res) => res,
            Err(_) => Err(Error::TryAgain("route version sync timeout".into())),
        }
    }
}

pub(crate) fn map_propose_err_for_slot(
    route_store: &RouteStore,
    local_node: NodeId,
    slot: u16,
    err: crate::cluster::consensus::ProposeError,
) -> Error {
    match err {
        crate::cluster::consensus::ProposeError::Forward(fwd) => {
            forward_info_to_slot_err(route_store, local_node, slot, fwd)
        }
        crate::cluster::consensus::ProposeError::Other(msg) => Error::Cluster(msg),
    }
}

pub(crate) fn map_read_err_for_slot(
    route_store: &RouteStore,
    local_node: NodeId,
    slot: u16,
    err: crate::cluster::consensus::ReadError,
) -> Error {
    match err {
        crate::cluster::consensus::ReadError::Forward(fwd) => {
            forward_info_to_slot_err(route_store, local_node, slot, fwd)
        }
        crate::cluster::consensus::ReadError::QuorumNotEnough(e) => {
            Error::TryAgain(format!("slot {slot} quorum not ready: {e}"))
        }
        crate::cluster::consensus::ReadError::Other(msg) => Error::Cluster(msg),
    }
}

fn forward_info_to_slot_err(
    route_store: &RouteStore,
    local_node: NodeId,
    slot: u16,
    fwd: crate::cluster::consensus::ForwardInfo,
) -> Error {
    if fwd.is_transfer {
        return Error::TryAgain(format!("slot {slot} leadership transfer in progress"));
    }
    route_store.load().moved_or_tryagain(
        local_node,
        slot,
        fwd.leader_id,
        "group leader election in progress",
    )
}

/// 确定性均衡初始副本放置: 为每个 `DataGroup` 分配精确 `min(N, rf)` 个节点, 保证各节点承载数极差 `<= 1`.
pub(crate) fn plan_initial_group_members(
    sorted_nodes: &[NodeId],
    group_count: u16,
    replication_factor: u16,
) -> BTreeMap<GroupId, BTreeSet<NodeId>> {
    let mut out = BTreeMap::new();
    if sorted_nodes.is_empty() {
        return out;
    }
    let count = group_count.max(1);
    let n = sorted_nodes.len();
    let rf = usize::from(replication_factor).clamp(1, n);
    let mut counts = vec![0usize; n];
    for idx in 0..count {
        let gid = data_group_id(idx);
        let start = (idx as usize) % n;
        let mut members = BTreeSet::new();
        for _ in 0..rf {
            let mut best_pos = None;
            for offset in 0..n {
                let pos = (start + offset) % n;
                if members.contains(&sorted_nodes[pos]) {
                    continue;
                }
                let key = (counts[pos], offset);
                if best_pos.is_none_or(|(_, best_key)| key < best_key) {
                    best_pos = Some((pos, key));
                }
            }
            if let Some((pos, _)) = best_pos {
                members.insert(sorted_nodes[pos]);
                counts[pos] += 1;
            }
        }
        out.insert(gid, members);
    }
    out
}

/// 在单组 `members` 内按全局负载最小均衡挑选 `witness_replicas` 个 `Log-Only Witness`, 严格保留至少 2 个 `DataReplica`.
fn pick_group_witnesses(
    members: &BTreeSet<NodeId>,
    target_witnesses: usize,
    witness_counts: &mut BTreeMap<NodeId, usize>,
) -> BTreeSet<NodeId> {
    let mut out = BTreeSet::new();
    if target_witnesses == 0 || members.len() < target_witnesses.saturating_add(2) {
        return out;
    }
    let mut candidates: Vec<NodeId> = members.iter().copied().collect();
    candidates.sort_by_key(|nid| (witness_counts.get(nid).copied().unwrap_or(0), *nid));
    for nid in candidates.into_iter().take(target_witnesses) {
        out.insert(nid);
        *witness_counts.entry(nid).or_insert(0) += 1;
    }
    out
}

#[cfg(test)]
#[path = "route_tests.rs"]
mod tests;
