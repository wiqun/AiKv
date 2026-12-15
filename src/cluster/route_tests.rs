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
