//! 副本成员变更规划器与状态机驱动器 (`MembershipReconciler`).

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use tokio::sync::watch;

use crate::cluster::consensus::GroupHandle;
use crate::cluster::control::ClusterControl;
use crate::cluster::route::{
    GroupTopology, MembershipChange, MembershipChangePhase, MetaCommand, ReplicaRole,
    RouteSnapshot, SlotState,
};
use crate::cluster::types::{GroupId, NodeId};
use crate::common::{Error, Result};

const RECONCILE_INTERVAL: Duration = Duration::from_millis(150);
const MAX_CONCURRENT_RECONCILES: usize = 2;

pub(crate) async fn schedule_rebalance(
    control: &ClusterControl,
    replication_factor: u16,
    witness_replicas: u16,
    drain_node: Option<NodeId>,
) -> Result<usize> {
    let snap = control.route_store().load();
    if snap.version == 0 {
        return Err(Error::ClusterDown("cluster is initializing".into()));
    }
    if let Some(dn) = drain_node {
        if !snap.nodes.contains_key(&dn) {
            return Err(Error::Command(format!("node {dn} not found")));
        }
        let remaining = snap.nodes.len().saturating_sub(1);
        if remaining < usize::from(replication_factor) {
            return Err(Error::Command(format!(
                "cannot drain node {dn}: remaining nodes {remaining} < replication_factor {replication_factor}",
            )));
        }
        if witness_replicas > 0 && remaining.saturating_sub(usize::from(witness_replicas)) < 2 {
            return Err(Error::Command(format!(
                "cannot drain node {dn}: remaining nodes {remaining} would leave < 2 DataReplicas",
            )));
        }
    }
    let plan = plan_replica_rebalance_with_witness(
        &snap,
        usize::from(replication_factor),
        usize::from(witness_replicas),
        drain_node,
    );
    let mut scheduled = 0usize;
    for (gid, change) in plan {
        let ver = control
            .propose_meta(MetaCommand::BeginMembershipChange {
                group_id: gid,
                change,
            })
            .await?;
        control
            .wait_route_version(ver, Duration::from_secs(3))
            .await?;
        scheduled += 1;
    }
    Ok(scheduled)
}

/// 纯函数: 基于当前 `RouteSnapshot` 规划最小副本迁移步数 (`RF = target_rf`, 可选 `drain_node`).
#[cfg(test)]
pub(crate) fn plan_replica_rebalance(
    snap: &RouteSnapshot,
    target_rf: usize,
    drain_node: Option<NodeId>,
) -> Vec<(GroupId, MembershipChange)> {
    plan_replica_rebalance_with_witness(snap, target_rf, 0, drain_node)
}

/// 纯函数: 规划副本均衡并保障每个启用 Witness 的组严格维持至少 2 个 `DataReplica`.
pub(crate) fn plan_replica_rebalance_with_witness(
    snap: &RouteSnapshot,
    target_rf: usize,
    target_witnesses: usize,
    drain_node: Option<NodeId>,
) -> Vec<(GroupId, MembershipChange)> {
    let eligible: Vec<NodeId> = snap
        .nodes
        .keys()
        .copied()
        .filter(|&nid| Some(nid) != drain_node)
        .collect();
    let effective_rf = target_rf.min(eligible.len());
    if effective_rf == 0 || snap.groups.is_empty() {
        return Vec::new();
    }

    let mut sim_members = build_simulated_members(snap);
    let mut counts = count_sim_replicas(snap, &eligible, &sim_members);
    let schedulable = collect_schedulable_groups(snap);
    let mut plan = Vec::new();
    let mut scheduled = BTreeSet::new();

    if let Some(drain_id) = drain_node {
        plan_drain_pass(
            snap,
            &schedulable,
            drain_id,
            effective_rf,
            target_witnesses,
            &mut sim_members,
            &mut counts,
            &mut scheduled,
            &mut plan,
        );
    }
    plan_under_replicated_pass(
        &schedulable,
        effective_rf,
        &mut sim_members,
        &mut counts,
        &mut scheduled,
        &mut plan,
    );
    plan_over_replicated_pass(
        snap,
        &schedulable,
        effective_rf,
        target_witnesses,
        &mut sim_members,
        &mut counts,
        &mut scheduled,
        &mut plan,
    );
    if drain_node.is_none() {
        plan_balance_pass(
            snap,
            &schedulable,
            target_witnesses,
            &mut sim_members,
            &mut counts,
            &mut scheduled,
            &mut plan,
        );
    }
    plan
}

fn build_simulated_members(snap: &RouteSnapshot) -> BTreeMap<GroupId, BTreeSet<NodeId>> {
    let mut out = BTreeMap::new();
    for (&gid, topo) in &snap.groups {
        let mut m = topo.members.clone();
        if let Some(ch) = topo.pending_change {
            if let Some(add) = ch.add_node {
                m.insert(add);
            }
            if let Some(rem) = ch.remove_node {
                m.remove(&rem);
            }
        }
        out.insert(gid, m);
    }
    out
}

fn count_sim_replicas(
    snap: &RouteSnapshot,
    eligible: &[NodeId],
    sim_members: &BTreeMap<GroupId, BTreeSet<NodeId>>,
) -> BTreeMap<NodeId, usize> {
    let mut counts: BTreeMap<NodeId, usize> = eligible.iter().map(|&id| (id, 0)).collect();
    for &gid in snap.groups.keys() {
        if let Some(m) = sim_members.get(&gid) {
            for &nid in m {
                if let Some(c) = counts.get_mut(&nid) {
                    *c += 1;
                }
            }
        }
    }
    counts
}

fn collect_schedulable_groups(snap: &RouteSnapshot) -> Vec<GroupId> {
    let mut unstable = BTreeSet::new();
    for entry in &snap.slots {
        if entry.group_id > 0 && entry.state != SlotState::Stable {
            unstable.insert(entry.group_id);
        }
    }
    snap.groups
        .iter()
        .filter(|(gid, topo)| topo.pending_change.is_none() && !unstable.contains(gid))
        .map(|(&gid, _)| gid)
        .collect()
}

fn pick_least_loaded(
    counts: &BTreeMap<NodeId, usize>,
    exclude: &BTreeSet<NodeId>,
) -> Option<NodeId> {
    counts
        .iter()
        .filter(|(nid, _)| !exclude.contains(nid))
        .min_by_key(|&(&nid, &c)| (c, nid))
        .map(|(&nid, _)| nid)
}

#[allow(clippy::too_many_arguments)]
fn plan_drain_pass(
    snap: &RouteSnapshot,
    schedulable: &[GroupId],
    drain_id: NodeId,
    effective_rf: usize,
    target_witnesses: usize,
    sim_members: &mut BTreeMap<GroupId, BTreeSet<NodeId>>,
    counts: &mut BTreeMap<NodeId, usize>,
    scheduled: &mut BTreeSet<GroupId>,
    plan: &mut Vec<(GroupId, MembershipChange)>,
) {
    for &gid in schedulable {
        let Some(m) = sim_members.get(&gid) else {
            continue;
        };
        if !m.contains(&drain_id) {
            continue;
        }
        let add_node = if m.len().saturating_sub(1) < effective_rf {
            pick_least_loaded(counts, m)
        } else {
            None
        };
        let add_role = if target_witnesses > 0
            && snap
                .groups
                .get(&gid)
                .is_some_and(|g| g.is_witness(drain_id))
        {
            ReplicaRole::Witness
        } else {
            ReplicaRole::DataReplica
        };
        let phase = if add_node.is_some() {
            MembershipChangePhase::AddingLearner
        } else {
            MembershipChangePhase::RemovingOld
        };
        if let Some(m_mut) = sim_members.get_mut(&gid) {
            m_mut.remove(&drain_id);
            if let Some(add) = add_node {
                m_mut.insert(add);
                if let Some(c) = counts.get_mut(&add) {
                    *c += 1;
                }
            }
        }
        scheduled.insert(gid);
        plan.push((
            gid,
            MembershipChange {
                phase,
                add_node,
                remove_node: Some(drain_id),
                add_role,
            },
        ));
    }
}

fn plan_under_replicated_pass(
    schedulable: &[GroupId],
    effective_rf: usize,
    sim_members: &mut BTreeMap<GroupId, BTreeSet<NodeId>>,
    counts: &mut BTreeMap<NodeId, usize>,
    scheduled: &mut BTreeSet<GroupId>,
    plan: &mut Vec<(GroupId, MembershipChange)>,
) {
    for &gid in schedulable {
        if scheduled.contains(&gid) {
            continue;
        }
        let Some(m) = sim_members.get(&gid) else {
            continue;
        };
        if m.len() >= effective_rf {
            continue;
        }
        let Some(add_id) = pick_least_loaded(counts, m) else {
            continue;
        };
        if let Some(m_mut) = sim_members.get_mut(&gid) {
            m_mut.insert(add_id);
        }
        if let Some(c) = counts.get_mut(&add_id) {
            *c += 1;
        }
        scheduled.insert(gid);
        plan.push((
            gid,
            MembershipChange {
                phase: MembershipChangePhase::AddingLearner,
                add_node: Some(add_id),
                remove_node: None,
                add_role: ReplicaRole::DataReplica,
            },
        ));
    }
}

#[allow(clippy::too_many_arguments)]
fn plan_over_replicated_pass(
    snap: &RouteSnapshot,
    schedulable: &[GroupId],
    effective_rf: usize,
    target_witnesses: usize,
    sim_members: &mut BTreeMap<GroupId, BTreeSet<NodeId>>,
    counts: &mut BTreeMap<NodeId, usize>,
    scheduled: &mut BTreeSet<GroupId>,
    plan: &mut Vec<(GroupId, MembershipChange)>,
) {
    for &gid in schedulable {
        if scheduled.contains(&gid) {
            continue;
        }
        let Some(m) = sim_members.get(&gid) else {
            continue;
        };
        if m.len() <= effective_rf {
            continue;
        }
        let topo = snap.groups.get(&gid);
        let protect_data = target_witnesses > 0 || topo.is_some_and(|t| !t.witnesses.is_empty());
        let Some(&rem_id) = m
            .iter()
            .filter(|&&cand| {
                if !protect_data {
                    return true;
                }
                let is_wit = topo.is_some_and(|t| t.is_witness(cand));
                if is_wit {
                    return true;
                }
                let remaining_data = m
                    .iter()
                    .filter(|&&x| x != cand && !topo.is_some_and(|t| t.is_witness(x)))
                    .count();
                remaining_data >= 2
            })
            .max_by_key(|&&nid| (counts.get(&nid).copied().unwrap_or(0), nid))
        else {
            continue;
        };
        if let Some(m_mut) = sim_members.get_mut(&gid) {
            m_mut.remove(&rem_id);
        }
        if let Some(c) = counts.get_mut(&rem_id) {
            *c = c.saturating_sub(1);
        }
        scheduled.insert(gid);
        plan.push((
            gid,
            MembershipChange {
                phase: MembershipChangePhase::RemovingOld,
                add_node: None,
                remove_node: Some(rem_id),
                add_role: ReplicaRole::DataReplica,
            },
        ));
    }
}

fn plan_balance_pass(
    snap: &RouteSnapshot,
    schedulable: &[GroupId],
    target_witnesses: usize,
    sim_members: &mut BTreeMap<GroupId, BTreeSet<NodeId>>,
    counts: &mut BTreeMap<NodeId, usize>,
    scheduled: &mut BTreeSet<GroupId>,
    plan: &mut Vec<(GroupId, MembershipChange)>,
) {
    while let Some((&max_node, &max_c)) = counts.iter().max_by_key(|&(&nid, &c)| (c, nid)) {
        let Some((&min_node, &min_c)) = counts.iter().min_by_key(|&(&nid, &c)| (c, nid)) else {
            break;
        };
        if max_c.saturating_sub(min_c) < 2 {
            break;
        }
        let candidate = schedulable.iter().copied().find(|gid| {
            !scheduled.contains(gid)
                && sim_members
                    .get(gid)
                    .is_some_and(|m| m.contains(&max_node) && !m.contains(&min_node))
        });
        let Some(gid) = candidate else {
            break;
        };
        let add_role = if target_witnesses > 0
            && snap
                .groups
                .get(&gid)
                .is_some_and(|g| g.is_witness(max_node))
        {
            ReplicaRole::Witness
        } else {
            ReplicaRole::DataReplica
        };
        if let Some(m_mut) = sim_members.get_mut(&gid) {
            m_mut.remove(&max_node);
            m_mut.insert(min_node);
        }
        if let Some(c) = counts.get_mut(&max_node) {
            *c = c.saturating_sub(1);
        }
        if let Some(c) = counts.get_mut(&min_node) {
            *c += 1;
        }
        scheduled.insert(gid);
        plan.push((
            gid,
            MembershipChange {
                phase: MembershipChangePhase::AddingLearner,
                add_node: Some(min_node),
                remove_node: Some(max_node),
                add_role,
            },
        ));
    }
}

pub(crate) async fn reconcile_loop(
    control: ClusterControl,
    mut shutdown_rx: watch::Receiver<bool>,
) {
    let mut ticker = tokio::time::interval(RECONCILE_INTERVAL);
    let mut route_rx = control.route_store().subscribe_version();
    loop {
        tokio::select! {
            _ = shutdown_rx.changed() => break,
            changed = route_rx.changed() => {
                if changed.is_ok() {
                    tokio::select! {
                        _ = shutdown_rx.changed() => break,
                        _ = reconcile_once(&control) => {}
                    }
                }
            }
            _ = ticker.tick() => {
                tokio::select! {
                    _ = shutdown_rx.changed() => break,
                    _ = reconcile_once(&control) => {}
                }
            }
        }
    }
}

async fn reconcile_once(control: &ClusterControl) {
    let snap = control.route_store().load();
    if snap.version == 0 {
        return;
    }
    reconcile_local_groups(control, &snap).await;
    reconcile_pending_changes(control, &snap).await;
}

pub(crate) async fn reconcile_local_groups(control: &ClusterControl, snap: &RouteSnapshot) {
    let node_id = control.node_id();
    let registry = control.registry();
    for (&gid, topo) in &snap.groups {
        let should_mount = topo.members.contains(&node_id)
            || topo
                .pending_change
                .as_ref()
                .is_some_and(|c| c.add_node == Some(node_id));
        if should_mount && registry.get(gid).is_none() {
            let _ = registry.ensure_group(gid).await;
        } else if !should_mount && topo.pending_change.is_none() && registry.get(gid).is_some() {
            let ranges = snap.group_slot_ranges(gid);
            let _ = registry.remove_group(gid, &ranges).await;
        }
        if topo.pending_change.is_none()
            && topo.leader.is_none()
            && topo.members.iter().next() == Some(&node_id)
            && let Some(raft) = registry.get(gid)
            && !raft.is_initialized().await.unwrap_or(true)
        {
            let members: Vec<_> = topo
                .members
                .iter()
                .filter_map(|nid| snap.nodes.get(nid).cloned())
                .collect();
            if members.len() == topo.members.len() && !members.is_empty() {
                let _ = raft.initialize_group(&members).await;
            }
        }
    }
}

async fn reconcile_pending_changes(control: &ClusterControl, snap: &RouteSnapshot) {
    let mut tasks = Vec::new();
    for (&gid, topo) in &snap.groups {
        if tasks.len() >= MAX_CONCURRENT_RECONCILES {
            break;
        }
        let Some(change) = topo.pending_change else {
            continue;
        };
        let Some(raft) = control.registry().get(gid) else {
            continue;
        };
        if !raft.is_leader() {
            continue;
        }
        tasks.push(drive_group_change(control, snap, gid, topo, change, raft));
    }
    if !tasks.is_empty() {
        futures_util::future::join_all(tasks).await;
    }
}

async fn drive_group_change(
    control: &ClusterControl,
    snap: &RouteSnapshot,
    gid: GroupId,
    _topo: &GroupTopology,
    change: MembershipChange,
    raft: GroupHandle,
) {
    match change.phase {
        MembershipChangePhase::AddingLearner => {
            drive_adding_learner(control, snap, gid, change, &raft).await;
        }
        MembershipChangePhase::PromotingVoter => {
            drive_promoting_voter(control, gid, change, &raft).await;
        }
        MembershipChangePhase::RemovingOld => {
            drive_removing_old(control, gid, change, &raft).await;
        }
    }
}

async fn drive_adding_learner(
    control: &ClusterControl,
    snap: &RouteSnapshot,
    gid: GroupId,
    change: MembershipChange,
    raft: &GroupHandle,
) {
    if let Some(add_id) = change.add_node {
        let Some(ep) = snap.nodes.get(&add_id) else {
            return;
        };
        let already_voter = raft.metrics_snapshot().is_voter(add_id);
        if !already_voter && raft.add_learner(ep, true).await.is_err() {
            return;
        }
        let _ = control
            .propose_meta(MetaCommand::AdvanceMembershipChange {
                group_id: gid,
                phase: MembershipChangePhase::PromotingVoter,
            })
            .await;
    } else {
        let _ = control
            .propose_meta(MetaCommand::AdvanceMembershipChange {
                group_id: gid,
                phase: MembershipChangePhase::RemovingOld,
            })
            .await;
    }
}

async fn drive_promoting_voter(
    control: &ClusterControl,
    gid: GroupId,
    change: MembershipChange,
    raft: &GroupHandle,
) {
    if let Some(add_id) = change.add_node {
        let already_voter = raft.metrics_snapshot().is_voter(add_id);
        if !already_voter
            && raft
                .add_voters(BTreeSet::from([add_id]), true)
                .await
                .is_err()
        {
            return;
        }
    }
    if change.remove_node.is_some() {
        let _ = control
            .propose_meta(MetaCommand::AdvanceMembershipChange {
                group_id: gid,
                phase: MembershipChangePhase::RemovingOld,
            })
            .await;
        return;
    }
    let members = raft.metrics_snapshot().voters;
    let _ = control
        .propose_meta(MetaCommand::CommitMembershipChange {
            group_id: gid,
            members,
        })
        .await;
}

async fn drive_removing_old(
    control: &ClusterControl,
    gid: GroupId,
    change: MembershipChange,
    raft: &GroupHandle,
) {
    if let Some(rem_id) = change.remove_node {
        let m = raft.metrics_snapshot();
        if rem_id == control.node_id() {
            if let Some(other) = m.voters.iter().copied().find(|&id| id != rem_id) {
                let _ = raft.transfer_leader(other).await;
            }
            return;
        }
        if m.is_voter(rem_id) {
            if raft
                .remove_voters(BTreeSet::from([rem_id]), false)
                .await
                .is_err()
            {
                return;
            }
        } else if m.is_learner(rem_id)
            && raft
                .remove_nodes(BTreeSet::from([rem_id]), false)
                .await
                .is_err()
        {
            return;
        }
    }
    let members = raft.metrics_snapshot().voters;
    let _ = control
        .propose_meta(MetaCommand::CommitMembershipChange {
            group_id: gid,
            members,
        })
        .await;
}
