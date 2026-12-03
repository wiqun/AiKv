//! 副本成员变更规划器与状态机驱动器 (`MembershipReconciler`).

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration;

use openraft::async_runtime::watch::WatchReceiver;
use openraft::{BasicNode, ChangeMembers, ServerState};
use tokio::sync::watch;

use crate::cluster::group_registry::GroupRegistry;
use crate::cluster::node::ClusterRaft;
use crate::cluster::route::{
    GroupTopology, MembershipChange, MembershipChangePhase, MetaCommand, RouteSnapshot, RouteStore,
    SlotState,
};
use crate::cluster::rpc::RpcClientPool;
use crate::cluster::sync::propose_meta_via_leader;
use crate::cluster::types::{GroupId, NodeId};
use crate::common::{Error, Result};

const RECONCILE_INTERVAL: Duration = Duration::from_millis(150);
const MAX_CONCURRENT_RECONCILES: usize = 2;

pub(crate) async fn schedule_rebalance(
    node_id: NodeId,
    replication_factor: u16,
    registry: &GroupRegistry,
    route_store: &RouteStore,
    rpc_pool: &RpcClientPool,
    drain_node: Option<NodeId>,
) -> Result<usize> {
    let snap = route_store.load();
    if snap.version == 0 {
        return Err(Error::ClusterDown("cluster is initializing".into()));
    }
    if let Some(dn) = drain_node {
        if !snap.nodes.contains_key(&dn) {
            return Err(Error::Command(format!("node {dn} not found")));
        }
        if snap.nodes.len().saturating_sub(1) < usize::from(replication_factor) {
            return Err(Error::Command(format!(
                "cannot drain node {dn}: remaining nodes {} < replication_factor {replication_factor}",
                snap.nodes.len().saturating_sub(1)
            )));
        }
    }
    let plan = plan_replica_rebalance(&snap, usize::from(replication_factor), drain_node);
    let mut scheduled = 0usize;
    for (gid, change) in plan {
        let ver = propose_meta_via_leader(
            node_id,
            registry,
            route_store,
            rpc_pool,
            MetaCommand::BeginMembershipChange {
                group_id: gid,
                change,
            },
        )
        .await?;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while route_store.load().version < ver && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        scheduled += 1;
    }
    Ok(scheduled)
}

pub(crate) struct ReconcileCtx {
    pub(crate) node_id: NodeId,
    pub(crate) registry: Arc<GroupRegistry>,
    pub(crate) route_store: RouteStore,
    pub(crate) rpc_pool: Arc<RpcClientPool>,
}

/// 纯函数: 基于当前 `RouteSnapshot` 规划最小副本迁移步数 (`RF = target_rf`, 可选 `drain_node`).
pub(crate) fn plan_replica_rebalance(
    snap: &RouteSnapshot,
    target_rf: usize,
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
            &schedulable,
            drain_id,
            effective_rf,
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
    if drain_node.is_none() {
        plan_balance_pass(
            &schedulable,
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

fn plan_drain_pass(
    schedulable: &[GroupId],
    drain_id: NodeId,
    effective_rf: usize,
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
            },
        ));
    }
}

fn plan_balance_pass(
    schedulable: &[GroupId],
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
            },
        ));
    }
}

pub(crate) async fn reconcile_loop(ctx: ReconcileCtx, mut shutdown_rx: watch::Receiver<bool>) {
    let mut ticker = tokio::time::interval(RECONCILE_INTERVAL);
    loop {
        tokio::select! {
            _ = shutdown_rx.changed() => break,
            _ = ticker.tick() => {
                tokio::select! {
                    _ = shutdown_rx.changed() => break,
                    _ = reconcile_once(&ctx) => {}
                }
            }
        }
    }
}

async fn reconcile_once(ctx: &ReconcileCtx) {
    let snap = ctx.route_store.load();
    if snap.version == 0 {
        return;
    }
    reconcile_local_groups(ctx, &snap).await;
    reconcile_pending_changes(ctx, &snap).await;
}

async fn reconcile_local_groups(ctx: &ReconcileCtx, snap: &RouteSnapshot) {
    for (&gid, topo) in &snap.groups {
        let should_mount = topo.members.contains(&ctx.node_id)
            || topo
                .pending_change
                .as_ref()
                .is_some_and(|c| c.add_node == Some(ctx.node_id));
        if should_mount && ctx.registry.get(gid).is_none() {
            let _ = ctx.registry.ensure_group(gid).await;
        } else if !should_mount && topo.pending_change.is_none() && ctx.registry.get(gid).is_some()
        {
            let ranges = snap.group_slot_ranges(gid);
            let _ = ctx.registry.remove_group(gid, &ranges).await;
        }
    }
}

async fn reconcile_pending_changes(ctx: &ReconcileCtx, snap: &RouteSnapshot) {
    let mut tasks = Vec::new();
    for (&gid, topo) in &snap.groups {
        if tasks.len() >= MAX_CONCURRENT_RECONCILES {
            break;
        }
        let Some(change) = topo.pending_change else {
            continue;
        };
        let Some(raft) = ctx.registry.get(gid) else {
            continue;
        };
        if raft.metrics().borrow_watched().state != ServerState::Leader {
            continue;
        }
        tasks.push(drive_group_change(ctx, snap, gid, topo, change, raft));
    }
    if !tasks.is_empty() {
        futures_util::future::join_all(tasks).await;
    }
}

async fn drive_group_change(
    ctx: &ReconcileCtx,
    snap: &RouteSnapshot,
    gid: GroupId,
    _topo: &GroupTopology,
    change: MembershipChange,
    raft: ClusterRaft,
) {
    match change.phase {
        MembershipChangePhase::AddingLearner => {
            drive_adding_learner(ctx, snap, gid, change, &raft).await;
        }
        MembershipChangePhase::PromotingVoter => {
            drive_promoting_voter(ctx, gid, change, &raft).await;
        }
        MembershipChangePhase::RemovingOld => {
            drive_removing_old(ctx, gid, change, &raft).await;
        }
    }
}

async fn drive_adding_learner(
    ctx: &ReconcileCtx,
    snap: &RouteSnapshot,
    gid: GroupId,
    change: MembershipChange,
    raft: &ClusterRaft,
) {
    if let Some(add_id) = change.add_node {
        let Some(ep) = snap.nodes.get(&add_id) else {
            return;
        };
        let already_voter = raft
            .metrics()
            .borrow_watched()
            .membership_config
            .membership()
            .voter_ids()
            .any(|id| id == add_id);
        if !already_voter
            && raft
                .add_learner(add_id, BasicNode::new(ep.raft_addr.clone()), true)
                .await
                .is_err()
        {
            return;
        }
        let _ = propose_meta_via_leader(
            ctx.node_id,
            &ctx.registry,
            &ctx.route_store,
            &ctx.rpc_pool,
            MetaCommand::AdvanceMembershipChange {
                group_id: gid,
                phase: MembershipChangePhase::PromotingVoter,
            },
        )
        .await;
    } else {
        let _ = propose_meta_via_leader(
            ctx.node_id,
            &ctx.registry,
            &ctx.route_store,
            &ctx.rpc_pool,
            MetaCommand::AdvanceMembershipChange {
                group_id: gid,
                phase: MembershipChangePhase::RemovingOld,
            },
        )
        .await;
    }
}

async fn drive_promoting_voter(
    ctx: &ReconcileCtx,
    gid: GroupId,
    change: MembershipChange,
    raft: &ClusterRaft,
) {
    if let Some(add_id) = change.add_node {
        let already_voter = raft
            .metrics()
            .borrow_watched()
            .membership_config
            .membership()
            .voter_ids()
            .any(|id| id == add_id);
        if !already_voter
            && raft
                .change_membership(ChangeMembers::AddVoterIds(BTreeSet::from([add_id])), true)
                .await
                .is_err()
        {
            return;
        }
    }
    if change.remove_node.is_some() {
        let _ = propose_meta_via_leader(
            ctx.node_id,
            &ctx.registry,
            &ctx.route_store,
            &ctx.rpc_pool,
            MetaCommand::AdvanceMembershipChange {
                group_id: gid,
                phase: MembershipChangePhase::RemovingOld,
            },
        )
        .await;
        return;
    }
    let members: BTreeSet<NodeId> = raft
        .metrics()
        .borrow_watched()
        .membership_config
        .membership()
        .voter_ids()
        .collect();
    let _ = propose_meta_via_leader(
        ctx.node_id,
        &ctx.registry,
        &ctx.route_store,
        &ctx.rpc_pool,
        MetaCommand::CommitMembershipChange {
            group_id: gid,
            members,
        },
    )
    .await;
}

async fn drive_removing_old(
    ctx: &ReconcileCtx,
    gid: GroupId,
    change: MembershipChange,
    raft: &ClusterRaft,
) {
    if let Some(rem_id) = change.remove_node {
        if rem_id == ctx.node_id {
            let target = raft
                .metrics()
                .borrow_watched()
                .membership_config
                .membership()
                .voter_ids()
                .find(|&id| id != rem_id);
            if let Some(other) = target {
                let _ = raft.trigger().transfer_leader(other).await;
            }
            return;
        }
        let (is_voter, is_learner) = {
            let m = raft.metrics().borrow_watched().clone();
            let mem = m.membership_config.membership();
            (
                mem.voter_ids().any(|id| id == rem_id),
                mem.non_write_voter_ids().any(|id| id == rem_id),
            )
        };
        if is_voter {
            if raft
                .change_membership(ChangeMembers::RemoveVoters(BTreeSet::from([rem_id])), false)
                .await
                .is_err()
            {
                return;
            }
        } else if is_learner
            && raft
                .change_membership(ChangeMembers::RemoveNodes(BTreeSet::from([rem_id])), false)
                .await
                .is_err()
        {
            return;
        }
    }
    let members: BTreeSet<NodeId> = raft
        .metrics()
        .borrow_watched()
        .membership_config
        .membership()
        .voter_ids()
        .collect();
    let _ = propose_meta_via_leader(
        ctx.node_id,
        &ctx.registry,
        &ctx.route_store,
        &ctx.rpc_pool,
        MetaCommand::CommitMembershipChange {
            group_id: gid,
            members,
        },
    )
    .await;
}
