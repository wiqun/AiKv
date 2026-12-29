//! `MembershipReconciler` 规划器与 3->4->3 在线扩缩容白盒测试 (Seam S4 & S5).

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration;

use tempfile::TempDir;

use crate::cluster::ClusterNode;
use crate::cluster::reconciler::{plan_replica_rebalance, plan_replica_rebalance_with_witness};
use crate::cluster::route::{
    MembershipChange, MembershipChangePhase, MetaCommand, ReplicaRole, RouteSnapshot, SlotState,
    apply_meta_command,
};
use crate::cluster::types::{GroupId, META_GROUP_ID, NodeEndpoint, NodeId, data_group_id};
use crate::codec::encode_meta_key;
use crate::common::{AiKvConfig, key_slot};
use crate::pubsub::PubSubHub;
use crate::storage::{CfKind, DataDB, StorageBatch, StorageOp, StoreView};

struct TestHandle {
    node: ClusterNode,
    db: Arc<DataDB>,
    _data_dir: TempDir,
    _log_dir: TempDir,
}

async fn start_node(
    node_id: u16,
    data_group_count: u16,
    replication_factor: u16,
    join: bool,
) -> TestHandle {
    let data_dir = TempDir::new().expect("data tmp");
    let log_dir = TempDir::new().expect("log tmp");
    let mut cfg = AiKvConfig::for_testing();
    cfg.storage.data_dir = data_dir.path().to_string_lossy().into_owned();
    cfg.cluster.enabled = true;
    cfg.cluster.node_id = node_id;
    cfg.cluster.data_group_count = data_group_count;
    cfg.cluster.replication_factor = replication_factor;
    cfg.cluster.meta_voter_cap = 3;
    cfg.cluster.join = join;
    cfg.cluster.auto_balance_leaders = true;
    cfg.cluster.raft_log_dir = log_dir.path().to_string_lossy().into_owned();
    let db = Arc::new(DataDB::open(data_dir.path(), &cfg.storage).expect("open db"));
    let node = ClusterNode::start(
        &cfg.cluster,
        Arc::clone(&db),
        Arc::new(PubSubHub::new()),
        format!("127.0.0.1:{}", 6400 + node_id),
        "127.0.0.1:0",
    )
    .await
    .expect("start cluster node");
    TestHandle {
        node,
        db,
        _data_dir: data_dir,
        _log_dir: log_dir,
    }
}

async fn start_cluster(count: u16, data_group_count: u16) -> Vec<TestHandle> {
    let mut nodes = Vec::new();
    for nid in 1..=count {
        nodes.push(start_node(nid, data_group_count, 3, false).await);
    }
    let endpoints: Vec<NodeEndpoint> = nodes
        .iter()
        .map(|h| NodeEndpoint {
            node_id: h.node.node_id(),
            client_addr: h.node.client_addr().to_string(),
            raft_addr: h.node.raft_addr().to_string(),
        })
        .collect();
    for h in &nodes {
        h.node.register_peers(&endpoints);
    }
    nodes[0].node.bootstrap(endpoints).await.expect("bootstrap");

    let deadline = tokio::time::Instant::now() + Duration::from_secs(6);
    loop {
        if nodes.iter().all(|h| h.node.route_snapshot().version > 0)
            && (0..data_group_count).all(|i| {
                nodes[0]
                    .node
                    .group_current_leader(data_group_id(i))
                    .is_some()
            })
        {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "cluster init timeout"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    nodes
}

fn find_key_for_group(snap: &RouteSnapshot, gid: GroupId) -> (u16, Vec<u8>) {
    let ranges = snap.group_slot_ranges(gid);
    let (s, _) = ranges[0];
    for i in 0..200_000u32 {
        let raw = format!("{{rec_{i}}}:k");
        if key_slot(raw.as_bytes()) == s {
            return (s, encode_meta_key(raw.as_bytes()));
        }
    }
    panic!("no key found for slot {s}");
}

fn replica_counts(snap: &RouteSnapshot) -> BTreeMap<NodeId, usize> {
    let mut counts: BTreeMap<NodeId, usize> = snap.nodes.keys().map(|&id| (id, 0)).collect();
    for topo in snap.groups.values() {
        for &nid in &topo.members {
            if let Some(c) = counts.get_mut(&nid) {
                *c += 1;
            }
        }
    }
    counts
}

fn apply_plan_for_test(snap: &mut RouteSnapshot, plan: &[(GroupId, MembershipChange)]) {
    for &(gid, ch) in plan {
        let before = snap.groups[&gid].members.clone();
        apply_meta_command(
            snap,
            &MetaCommand::BeginMembershipChange {
                group_id: gid,
                change: ch,
            },
        );
        // Seam S4 不变量: CommitMembershipChange 前不得污染已生效 members
        assert_eq!(snap.groups[&gid].members, before);
        apply_meta_command(
            snap,
            &MetaCommand::AdvanceMembershipChange {
                group_id: gid,
                phase: MembershipChangePhase::PromotingVoter,
            },
        );
        assert_eq!(snap.groups[&gid].members, before);
        let mut next = before;
        if let Some(add) = ch.add_node {
            next.insert(add);
        }
        if let Some(rem) = ch.remove_node {
            next.remove(&rem);
        }
        apply_meta_command(
            snap,
            &MetaCommand::CommitMembershipChange {
                group_id: gid,
                members: next,
            },
        );
    }
}

#[test]
fn clu_rec_01_plan_replica_rebalance_scale_out_and_drain() {
    let mut nodes = BTreeMap::new();
    for id in 1..=3u64 {
        nodes.insert(
            id,
            NodeEndpoint {
                node_id: id,
                client_addr: format!("127.0.0.1:637{id}"),
                raft_addr: format!("127.0.0.1:1637{id}"),
            },
        );
    }
    let mut snap = RouteSnapshot::new_uniform(nodes, 16);

    // 3 -> 4: 16 groups x 3 = 48 replicas -> 12/12/12/12 (12 moves)
    apply_meta_command(
        &mut snap,
        &MetaCommand::RegisterNode(NodeEndpoint {
            node_id: 4,
            client_addr: "127.0.0.1:6374".into(),
            raft_addr: "127.0.0.1:16374".into(),
        }),
    );
    let plan34 = plan_replica_rebalance(&snap, 3, None);
    assert_eq!(plan34.len(), 12);
    apply_plan_for_test(&mut snap, &plan34);
    assert_eq!(
        replica_counts(&snap),
        BTreeMap::from([(1, 12), (2, 12), (3, 12), (4, 12)])
    );
    assert!(snap.groups.values().all(|g| g.members.len() == 3));

    // 跳过正处于 Migrating 或已有 pending_change 的组
    apply_meta_command(
        &mut snap,
        &MetaCommand::SetSlotState {
            slot: 0,
            state: SlotState::Migrating { target_group: 2 },
        },
    );
    apply_meta_command(
        &mut snap,
        &MetaCommand::RegisterNode(NodeEndpoint {
            node_id: 5,
            client_addr: "127.0.0.1:6375".into(),
            raft_addr: "127.0.0.1:16375".into(),
        }),
    );
    let plan45 = plan_replica_rebalance(&snap, 3, None);
    assert!(!plan45.iter().any(|&(gid, _)| gid == data_group_id(0)));
    apply_meta_command(
        &mut snap,
        &MetaCommand::SetSlotState {
            slot: 0,
            state: SlotState::Stable,
        },
    );

    // DRAIN 4 -> 16/16/16/0 (移除节点 4 全部副本, 排除节点 5 仅验证 drain)
    snap.nodes.remove(&5);
    let plan_drain = plan_replica_rebalance(&snap, 3, Some(4));
    assert_eq!(plan_drain.len(), 12);
    apply_plan_for_test(&mut snap, &plan_drain);
    assert_eq!(
        replica_counts(&snap),
        BTreeMap::from([(1, 16), (2, 16), (3, 16), (4, 0)])
    );
    assert!(snap.groups.values().all(|g| g.members.len() == 3));
}

#[tokio::test]
async fn clu_rec_02_online_scale_out_3_to_4_and_drain_back_to_3() {
    let nodes = start_cluster(3, 6).await;
    let snap0 = nodes[0].node.route_snapshot();
    let mut written: Vec<(GroupId, u16, Vec<u8>, Vec<u8>)> = Vec::new();
    for idx in 0..6u16 {
        let gid = data_group_id(idx);
        let (slot, key) = find_key_for_group(&snap0, gid);
        let val = if idx == 0 {
            vec![b'B'; 70 * 1024]
        } else {
            format!("init_{idx}").into_bytes()
        };
        let dl = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            let lid = nodes[0]
                .node
                .wait_group_leader(gid, Duration::from_secs(3))
                .await
                .expect("leader");
            let l_idx = nodes
                .iter()
                .position(|h| h.node.node_id() == lid)
                .expect("idx");
            let mut batch = StorageBatch::new();
            batch.push(StorageOp::Put {
                cf: CfKind::Meta,
                key: key.clone(),
                value: val.clone(),
            });
            match nodes[l_idx]
                .node
                .propose_data_batch_for_slot(slot, gid, batch)
                .await
            {
                Ok(()) => break,
                Err(crate::common::Error::TryAgain(_) | crate::common::Error::Moved { .. })
                    if tokio::time::Instant::now() < dl =>
                {
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }
                Err(e) => panic!("seed write: {e}"),
            }
        }
        written.push((gid, slot, key, val));
    }

    let node4 = start_node(4, 6, 3, true).await;
    assert_eq!(node4.node.mounted_group_ids(), vec![META_GROUP_ID]);
    nodes[0]
        .node
        .add_node(NodeEndpoint {
            node_id: 4,
            client_addr: node4.node.client_addr().to_string(),
            raft_addr: node4.node.raft_addr().to_string(),
        })
        .await
        .expect("add node 4");

    // 触发 3 -> 4 扩容平衡, 并穿插并发写入
    let scheduled = nodes[0].node.rebalance(None).await.expect("rebalance 3->4");
    assert!(scheduled > 0);
    for seq in 0..12u16 {
        let (gid, slot, _, _) = &written[(seq % 6) as usize];
        let k = encode_meta_key(format!("{{rec_conc_{seq}}}:{slot}").as_bytes());
        let mut b = StorageBatch::new();
        b.push(StorageOp::Put {
            cf: CfKind::Meta,
            key: k,
            value: format!("c_{seq}").into_bytes(),
        });
        let _ = nodes[0].node.propose_data_batch(*gid, b).await;
        tokio::time::sleep(Duration::from_millis(30)).await;
    }

    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    loop {
        let snap = nodes[0].node.route_snapshot();
        let counts = replica_counts(&snap);
        let max_c = counts.values().copied().max().unwrap_or(0);
        let min_c = counts.values().copied().min().unwrap_or(0);
        let pending = nodes[0].node.pending_membership_changes();
        let mounted_match = nodes.iter().chain(std::iter::once(&node4)).all(|h| {
            let nid = h.node.node_id();
            let expected: BTreeSet<GroupId> = std::iter::once(META_GROUP_ID)
                .chain(
                    snap.groups
                        .iter()
                        .filter(|(_, g)| g.members.contains(&nid))
                        .map(|(&gid, _)| gid),
                )
                .collect();
            let actual: BTreeSet<GroupId> = h.node.mounted_group_ids().into_iter().collect();
            actual == expected
        });
        if pending == 0 && max_c.saturating_sub(min_c) <= 1 && mounted_match {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "3->4 rebalance timeout: pending={pending}, counts={counts:?}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    let snap4 = node4.node.route_snapshot();
    assert!(snap4.groups.values().all(|g| g.members.len() == 3));
    for (gid, _, key, val) in &written {
        let owner_id = *snap4.groups[gid].members.iter().next().expect("owner");
        let owner = nodes
            .iter()
            .chain(std::iter::once(&node4))
            .find(|h| h.node.node_id() == owner_id)
            .expect("owner handle");
        let got = owner
            .db
            .snapshot()
            .get_pinned(CfKind::Meta, key)
            .expect("read");
        assert_eq!(got.as_deref(), Some(val.as_slice()));
    }

    // 缩容: DRAIN 4 -> DELNODE 4
    let drained = nodes[0].node.rebalance(Some(4)).await.expect("drain 4");
    assert!(drained > 0);
    let drain_deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    loop {
        let snap = nodes[0].node.route_snapshot();
        let counts = replica_counts(&snap);
        if nodes[0].node.pending_membership_changes() == 0
            && counts.get(&4).copied().unwrap_or(0) == 0
            && node4.node.mounted_group_ids() == vec![META_GROUP_ID]
        {
            break;
        }
        assert!(
            tokio::time::Instant::now() < drain_deadline,
            "drain 4 timeout: counts={counts:?}, mounted={:?}",
            node4.node.mounted_group_ids()
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    nodes[0].node.remove_node(4).await.expect("remove node 4");
    let final_snap = nodes[0].node.route_snapshot();
    assert_eq!(final_snap.nodes.len(), 3);
    assert!(
        final_snap
            .groups
            .values()
            .all(|g| g.members == BTreeSet::from([1, 2, 3]))
    );
    for (gid, _, key, val) in &written {
        let lid = nodes[0].node.group_current_leader(*gid).expect("leader");
        let l_idx = nodes
            .iter()
            .position(|h| h.node.node_id() == lid)
            .expect("idx");
        nodes[l_idx]
            .node
            .ensure_linearizable_read(*gid)
            .await
            .expect("linearizable read");
        let got = nodes[l_idx]
            .db
            .snapshot()
            .get_pinned(CfKind::Meta, key)
            .expect("read back");
        assert_eq!(got.as_deref(), Some(val.as_slice()));
    }

    node4.node.shutdown().await.expect("shutdown node4");
    for h in nodes {
        h.node.shutdown().await.expect("shutdown");
    }
}

#[test]
fn clu_rec_03_plan_shrinks_over_replicated_groups() {
    let mut nodes = BTreeMap::new();
    for id in 1..=6u64 {
        nodes.insert(
            id,
            NodeEndpoint {
                node_id: id,
                client_addr: format!("127.0.0.1:637{id}"),
                raft_addr: format!("127.0.0.1:1637{id}"),
            },
        );
    }
    // 构造全员 6 副本初始快照, 验证缩容计划将其收敛为 RF=3 (每节点 8 组)
    let mut snap = RouteSnapshot::new_uniform(nodes, 16);
    assert!(snap.groups.values().all(|g| g.members.len() == 6));
    for _ in 0..3 {
        let plan = plan_replica_rebalance(&snap, 3, None);
        if plan.is_empty() {
            break;
        }
        apply_plan_for_test(&mut snap, &plan);
    }
    assert!(snap.groups.values().all(|g| g.members.len() == 3));
    let counts = replica_counts(&snap);
    assert_eq!(counts.len(), 6);
    assert!(counts.values().all(|&c| c == 8));
}

#[test]
fn clu_rec_04_witness_drain_balance_and_over_replicated_guards() {
    let mut nodes = BTreeMap::new();
    for id in 1..=4u64 {
        nodes.insert(
            id,
            NodeEndpoint {
                node_id: id,
                client_addr: format!("127.0.0.1:637{id}"),
                raft_addr: format!("127.0.0.1:1637{id}"),
            },
        );
    }

    // 1. Drain a Witness node -> preserves ReplicaRole::Witness and keeps 2 DataReplicas
    let mut snap = RouteSnapshot::new_uniform_with_rf_and_witness(nodes.clone(), 4, 3, 1);
    let g1_wit = *snap.groups[&1].witnesses.iter().next().expect("witness");
    let drain_wit_plan = plan_replica_rebalance_with_witness(&snap, 3, 1, Some(g1_wit));
    let (_, ch_wit) = drain_wit_plan
        .iter()
        .find(|(gid, _)| *gid == 1)
        .expect("group 1 must be drained");
    assert_eq!(ch_wit.remove_node, Some(g1_wit));
    assert_eq!(ch_wit.add_role, ReplicaRole::Witness);
    apply_plan_for_test(&mut snap, &drain_wit_plan);
    assert_eq!(snap.groups[&1].members.len(), 3);
    assert_eq!(snap.groups[&1].witnesses.len(), 1);
    assert_eq!(snap.groups[&1].data_replica_count(), 2);
    assert!(!snap.groups[&1].members.contains(&g1_wit));

    // 2. Drain a DataReplica node -> preserves ReplicaRole::DataReplica and keeps Witness untouched
    let g1_data = snap.groups[&1]
        .data_replicas()
        .next()
        .expect("data replica");
    let g1_old_wit = snap.groups[&1].witnesses.clone();
    let drain_data_plan = plan_replica_rebalance_with_witness(&snap, 3, 1, Some(g1_data));
    let (_, ch_data) = drain_data_plan
        .iter()
        .find(|(gid, _)| *gid == 1)
        .expect("group 1 data replica must be drained");
    assert_eq!(ch_data.remove_node, Some(g1_data));
    assert_eq!(ch_data.add_role, ReplicaRole::DataReplica);
    apply_plan_for_test(&mut snap, &drain_data_plan);
    assert_eq!(snap.groups[&1].witnesses, g1_old_wit);
    assert_eq!(snap.groups[&1].data_replica_count(), 2);

    // 3. Over-replicated group (2 DataReplica + 2 Witness on RF=3): even though DataReplica node 1
    // has the highest replica count across all groups, planner must remove a Witness to preserve
    // data_replica_count >= 2.
    let mut over_snap = RouteSnapshot::new_uniform_with_rf_and_witness(nodes.clone(), 4, 3, 1);
    for gid in 1..=4 {
        let mut mems = BTreeSet::from([1u64, 2, 3]);
        if gid == 1 {
            mems.insert(4);
        }
        apply_meta_command(
            &mut over_snap,
            &MetaCommand::UpdateGroupMembers {
                group_id: gid,
                members: mems,
            },
        );
        apply_meta_command(
            &mut over_snap,
            &MetaCommand::SetGroupWitnesses {
                group_id: gid,
                witnesses: if gid == 1 {
                    BTreeSet::from([3, 4])
                } else {
                    BTreeSet::from([3])
                },
            },
        );
    }
    // Now node 1 (DataReplica in g1) has count=4, node 4 (Witness in g1) has count=1.
    // Over-replicated pass must STILL refuse to drop DataReplica node 1 and drop a Witness instead!
    let over_plan = plan_replica_rebalance_with_witness(&over_snap, 3, 1, None);
    let (_, ch_over) = over_plan
        .iter()
        .find(|(gid, _)| *gid == 1)
        .expect("over-replicated group 1 must shrink");
    let removed = ch_over.remove_node.expect("must remove a node");
    assert!(
        over_snap.groups[&1].is_witness(removed),
        "must remove Witness instead of DataReplica (removed={removed})"
    );
    apply_plan_for_test(&mut over_snap, &over_plan);
    assert_eq!(over_snap.groups[&1].data_replica_count(), 2);

    // 4. Rebalance shifting a Witness replica preserves ReplicaRole::Witness
    let mut bal_snap = RouteSnapshot::new_uniform_with_rf_and_witness(nodes, 4, 3, 1);
    for gid in 1..=4 {
        apply_meta_command(
            &mut bal_snap,
            &MetaCommand::UpdateGroupMembers {
                group_id: gid,
                members: BTreeSet::from([1, 2, 3]),
            },
        );
        apply_meta_command(
            &mut bal_snap,
            &MetaCommand::SetGroupWitnesses {
                group_id: gid,
                witnesses: BTreeSet::from([3]),
            },
        );
    }
    // All groups sit on {1,2,3} with node 3 as Witness; node 4 has 0 replicas.
    // max_node tie-breaks to highest id (3 = Witness), min_node = 4 -> must add node 4 as Witness!
    let bal_plan = plan_replica_rebalance_with_witness(&bal_snap, 3, 1, None);
    assert!(!bal_plan.is_empty());
    let (_, ch_bal) = bal_plan[0];
    assert_eq!(ch_bal.remove_node, Some(3));
    assert_eq!(ch_bal.add_node, Some(4));
    assert_eq!(ch_bal.add_role, ReplicaRole::Witness);
    apply_plan_for_test(&mut bal_snap, &bal_plan[..1]);
    assert_eq!(
        bal_snap.groups[&bal_plan[0].0].witnesses,
        BTreeSet::from([4])
    );
    assert_eq!(bal_snap.groups[&bal_plan[0].0].data_replica_count(), 2);
}
