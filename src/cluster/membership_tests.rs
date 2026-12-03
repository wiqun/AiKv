//! `MetaRaft` 成员扩缩容 (`ADDNODE` / `DELNODE` / Learner 封顶) 白盒测试 (Seam S3).

use std::sync::Arc;
use std::time::Duration;

use tempfile::TempDir;

use crate::cluster::ClusterNode;
use crate::cluster::types::{META_GROUP_ID, NodeEndpoint, NodeId};
use crate::common::AiKvConfig;
use crate::pubsub::PubSubHub;
use crate::storage::DataDB;

struct TestHandle {
    node: ClusterNode,
    _data_dir: TempDir,
    _log_dir: TempDir,
}

async fn start_node(
    node_id: u16,
    data_group_count: u16,
    meta_voter_cap: u16,
    join: bool,
) -> TestHandle {
    let data_dir = TempDir::new().expect("data tmp");
    let log_dir = TempDir::new().expect("log tmp");
    let mut cfg = AiKvConfig::for_testing();
    cfg.storage.data_dir = data_dir.path().to_string_lossy().into_owned();
    cfg.cluster.enabled = true;
    cfg.cluster.node_id = node_id;
    cfg.cluster.data_group_count = data_group_count;
    cfg.cluster.meta_voter_cap = meta_voter_cap;
    cfg.cluster.join = join;
    cfg.cluster.raft_log_dir = log_dir.path().to_string_lossy().into_owned();
    let db = Arc::new(DataDB::open(data_dir.path(), &cfg.storage).expect("open db"));
    let node = ClusterNode::start(
        &cfg.cluster,
        db,
        Arc::new(PubSubHub::new()),
        format!("127.0.0.1:{}", 6300 + node_id),
        "127.0.0.1:0",
    )
    .await
    .expect("start cluster node");
    TestHandle {
        node,
        _data_dir: data_dir,
        _log_dir: log_dir,
    }
}

async fn start_cluster(count: u16, data_group_count: u16, meta_voter_cap: u16) -> Vec<TestHandle> {
    let mut nodes = Vec::new();
    for nid in 1..=count {
        nodes.push(start_node(nid, data_group_count, meta_voter_cap, false).await);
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

    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        if nodes.iter().all(|h| h.node.route_snapshot().version > 0)
            && nodes[0]
                .node
                .wait_group_leader(META_GROUP_ID, Duration::from_secs(1))
                .await
                .is_some()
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

fn non_leader_idx(nodes: &[TestHandle]) -> usize {
    let leader = nodes[0]
        .node
        .group_current_leader(META_GROUP_ID)
        .expect("meta leader");
    nodes
        .iter()
        .position(|h| h.node.node_id() != leader)
        .unwrap_or(0)
}

#[tokio::test]
async fn clu_mem_01_add_4th_node_as_meta_learner_and_delnode() {
    let nodes = start_cluster(3, 3, 3).await;
    let node4 = start_node(4, 3, 3, true).await;
    assert_eq!(node4.node.mounted_group_ids(), vec![META_GROUP_ID]);

    let ep4 = NodeEndpoint {
        node_id: 4,
        client_addr: node4.node.client_addr().to_string(),
        raft_addr: node4.node.raft_addr().to_string(),
    };
    let caller_idx = non_leader_idx(&nodes);
    nodes[caller_idx]
        .node
        .add_node(ep4.clone())
        .await
        .expect("add 4th node via non-leader forwarding");

    // 幂等重入也必须成功
    nodes[caller_idx]
        .node
        .add_node(ep4)
        .await
        .expect("idempotent add_node");

    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while node4.node.route_snapshot().nodes.len() < 4 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "node4 route sync timeout"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    let mut voters = nodes[0].node.meta_voter_ids();
    voters.sort_unstable();
    assert_eq!(voters, vec![1, 2, 3]);
    assert_eq!(nodes[0].node.meta_learner_ids(), vec![4]);
    assert!(node4.node.authorize_slot(0, false, false, false).is_err());

    // 节点 1 仍持有 DataGroup 副本, DELNODE 必须被拒绝
    let err = nodes[0]
        .node
        .remove_node(1)
        .await
        .expect_err("cannot remove node holding DataGroup replicas");
    assert!(err.to_string().contains("drain"));

    // 节点 4 未持有 DataGroup 副本, 通过非 Leader 发起 DELNODE 成功
    nodes[caller_idx]
        .node
        .remove_node(4)
        .await
        .expect("remove learner node 4");

    let del_deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while nodes[0].node.route_snapshot().nodes.contains_key(&4) {
        assert!(
            tokio::time::Instant::now() < del_deadline,
            "remove route timeout"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(nodes[0].node.meta_learner_ids().is_empty());

    node4.node.shutdown().await.expect("shutdown node4");
    for h in nodes {
        h.node.shutdown().await.expect("shutdown");
    }
}

#[tokio::test]
async fn clu_mem_02_remove_meta_voter_promotes_learner() {
    let nodes = start_cluster(2, 1, 2).await;
    let node3 = start_node(3, 1, 2, true).await;
    let ep3 = NodeEndpoint {
        node_id: 3,
        client_addr: node3.node.client_addr().to_string(),
        raft_addr: node3.node.raft_addr().to_string(),
    };
    nodes[0].node.add_node(ep3).await.expect("add node 3");
    assert_eq!(nodes[0].node.meta_learner_ids(), vec![3]);

    // 将 group 1 的成员记录缩容为仅 [1], 模拟 node 2 已排空 DataGroup
    let ver = nodes[0]
        .node
        .propose_meta(crate::cluster::MetaCommand::UpdateGroupMembers {
            group_id: crate::cluster::data_group_id(0),
            members: [1 as NodeId].into_iter().collect(),
        })
        .await
        .expect("shrink group 1 members");
    nodes[0]
        .node
        .wait_route_version(ver)
        .await
        .expect("wait shrink");
    nodes[1]
        .node
        .wait_route_version(ver)
        .await
        .expect("wait shrink on node 2");

    // 即使 node 2 当前是 MetaRaft Leader, remove_node(2) 也应先将 learner 3 晋升为 voter, 再安全移除 node 2
    nodes[1]
        .node
        .remove_node(2)
        .await
        .expect("remove voter node 2");

    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while nodes[0].node.route_snapshot().nodes.contains_key(&2) {
        assert!(
            tokio::time::Instant::now() < deadline,
            "remove node2 timeout"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    let mut voters = nodes[0].node.meta_voter_ids();
    voters.sort_unstable();
    assert_eq!(voters, vec![1, 3]);
    assert!(nodes[0].node.meta_learner_ids().is_empty());

    node3.node.shutdown().await.expect("shutdown node3");
    for h in nodes {
        h.node.shutdown().await.expect("shutdown");
    }
}
