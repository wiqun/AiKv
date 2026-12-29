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
    use crate::cluster::consensus::ReadError;

    let store = RouteStore::new(RouteSnapshot::new_empty());
    let err = ReadError::QuorumNotEnough("cluster=[{1,2,3}] got={2}".into());
    let mapped = map_read_err_for_slot(&store, 2, 42, err);
    assert!(matches!(mapped, Error::TryAgain(_)));
}

#[test]
fn map_raft_forward_reason_distinguishes_transfer_and_not_leader() {
    use crate::cluster::consensus::{ForwardInfo, ProposeError, ReadError};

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

    let transfer_fwd = ForwardInfo {
        leader_id: Some(2),
        is_transfer: true,
    };
    assert!(matches!(
        map_propose_err_for_slot(&store, 1, 42, ProposeError::Forward(transfer_fwd)),
        Error::TryAgain(_)
    ));
    assert!(matches!(
        map_read_err_for_slot(&store, 1, 42, ReadError::Forward(transfer_fwd)),
        Error::TryAgain(_)
    ));

    let not_leader_fwd = ForwardInfo {
        leader_id: Some(2),
        is_transfer: false,
    };
    assert!(matches!(
        map_propose_err_for_slot(&store, 1, 42, ProposeError::Forward(not_leader_fwd)),
        Error::Moved { slot: 42, ref addr } if addr == "127.0.0.1:7002"
    ));
}

#[test]
fn clu_route_02_initial_rf_placement_balances_six_nodes() {
    let nodes6: Vec<NodeId> = (1..=6).collect();
    let p6 = plan_initial_group_members(&nodes6, 16, 3);
    assert_eq!(p6.len(), 16);
    let mut counts6 = BTreeMap::new();
    for members in p6.values() {
        assert_eq!(members.len(), 3);
        for &nid in members {
            *counts6.entry(nid).or_insert(0usize) += 1;
        }
    }
    assert_eq!(counts6.len(), 6);
    assert!(counts6.values().all(|&c| c == 8));

    let p6_rf1 = plan_initial_group_members(&nodes6, 16, 1);
    assert!(p6_rf1.values().all(|m| m.len() == 1));

    let nodes3: Vec<NodeId> = (1..=3).collect();
    let p3 = plan_initial_group_members(&nodes3, 16, 3);
    assert!(p3.values().all(|m| m.len() == 3));

    let nodes1 = vec![1];
    let p1 = plan_initial_group_members(&nodes1, 4, 3);
    assert!(p1.values().all(|m| m.len() == 1 && m.contains(&1)));
}

#[test]
fn clu_route_03_witness_placement_guards_and_traffic_rejection() {
    let mut nodes = BTreeMap::new();
    for id in 1..=6u64 {
        nodes.insert(
            id,
            NodeEndpoint {
                node_id: id,
                client_addr: format!("127.0.0.1:{}", 7000 + id),
                raft_addr: format!("127.0.0.1:{}", 17000 + id),
            },
        );
    }
    let mut snap = RouteSnapshot::new_uniform_with_rf_and_witness(nodes, 16, 3, 1);
    let mut w_counts: BTreeMap<NodeId, usize> = BTreeMap::new();
    for topo in snap.groups.values() {
        assert_eq!(topo.members.len(), 3);
        assert_eq!(topo.witnesses.len(), 1);
        assert_eq!(topo.data_replica_count(), 2);
        let lid = topo.leader.expect("leader must be set");
        assert!(!topo.is_witness(lid), "leader must be a DataReplica");
        for &wid in &topo.witnesses {
            *w_counts.entry(wid).or_insert(0) += 1;
        }
    }
    let min_w = *w_counts.values().min().expect("min");
    let max_w = *w_counts.values().max().expect("max");
    assert!(max_w - min_w <= 1, "witness distribution must be balanced");

    // Witness 拒绝 READONLY 读与作为 Leader 服务客户端流量
    let g1 = &snap.groups[&1];
    let w1 = *g1.witnesses.iter().next().expect("witness");
    let d1 = g1.data_replicas().next().expect("data replica");
    let ro_q = SlotAccess {
        slot: 0,
        is_write: false,
        asking: false,
        readonly_conn: true,
    };
    assert!(matches!(
        snap.authorize_slot_with(w1, ro_q, |_| Some(Some(d1)), |_| false),
        Err(Error::Moved { slot: 0, .. })
    ));
    assert!(matches!(
        snap.authorize_slot_with(w1, ro_q, |_| Some(Some(w1)), |_| true),
        Err(Error::TryAgain(_))
    ));
    assert_eq!(
        snap.authorize_slot_with(d1, ro_q, |_| Some(Some(d1)), |_| false)
            .expect("data replica readonly ok"),
        1
    );

    // SetGroupWitnesses 拒绝留下 < 2 个 DataReplica 的非法变更
    let two_members: BTreeSet<NodeId> = snap.groups[&1].members.iter().copied().take(2).collect();
    apply_meta_command(
        &mut snap,
        &MetaCommand::SetGroupWitnesses {
            group_id: 1,
            witnesses: two_members,
        },
    );
    assert_eq!(snap.groups[&1].witnesses.len(), 1);
}
