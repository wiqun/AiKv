//! `cluster` 组件多节点 TCP MultiRaft, `AppendBatcher`, 安全快照与集群 `Pub/Sub` 集成测试.

use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use parking_lot::Mutex;
use tempfile::TempDir;

use super::*;
use crate::codec::{MetaValue, SubkeyTag, encode_meta_key, encode_subkey};
use crate::common::{AiKvConfig, key_slot};
use crate::pubsub::{DeliverStatus, PubSubHub, PubSubMessage, PubSubSink};
use crate::storage::{CfKind, DataDB, StorageBatch, StorageOp, StoreView};

struct TestNodeHarness {
    node: ClusterNode,
    _data_dir: TempDir,
    _log_dir: TempDir,
}

async fn start_cluster_node(node_id: u16, group_count: u16, snapshot_logs: u64) -> TestNodeHarness {
    let data_dir = TempDir::new().expect("data tmp");
    let log_dir = TempDir::new().expect("log tmp");
    let mut cfg = AiKvConfig::for_testing();
    cfg.storage.data_dir = data_dir.path().to_string_lossy().into_owned();
    cfg.cluster.enabled = true;
    cfg.cluster.node_id = node_id;
    cfg.cluster.data_group_count = group_count;
    cfg.cluster.raft_log_dir = log_dir.path().to_string_lossy().into_owned();
    cfg.cluster.heartbeat_interval_ms = 50;
    cfg.cluster.election_timeout_min_ms = 150;
    cfg.cluster.election_timeout_max_ms = 300;

    let data_db = Arc::new(DataDB::open(data_dir.path(), &cfg.storage).expect("open data db"));
    let pubsub = Arc::new(PubSubHub::new());
    let node = ClusterNode::start_with_snapshot_threshold(
        &cfg.cluster,
        data_db,
        pubsub,
        "127.0.0.1:0",
        snapshot_logs,
    )
    .await
    .expect("start cluster node");

    TestNodeHarness {
        node,
        _data_dir: data_dir,
        _log_dir: log_dir,
    }
}

async fn start_3_node_cluster(group_count: u16, snapshot_logs: u64) -> Vec<TestNodeHarness> {
    let harnesses = vec![
        start_cluster_node(1, group_count, snapshot_logs).await,
        start_cluster_node(2, group_count, snapshot_logs).await,
        start_cluster_node(3, group_count, snapshot_logs).await,
    ];
    let endpoints: Vec<NodeEndpoint> = harnesses
        .iter()
        .map(|h| NodeEndpoint {
            node_id: h.node.node_id(),
            client_addr: format!("127.0.0.1:{}", 7000 + h.node.node_id()),
            raft_addr: h.node.raft_addr().to_string(),
        })
        .collect();
    for h in &harnesses {
        h.node.register_peers(&endpoints);
    }
    harnesses[0]
        .node
        .bootstrap(endpoints)
        .await
        .expect("bootstrap");

    // 等待全部 DataGroup 选出 Leader 并由 MetaRaft Leader 发布 RouteSnapshot
    let meta_leader = harnesses[0]
        .node
        .wait_group_leader(META_GROUP_ID, Duration::from_secs(5))
        .await
        .expect("meta leader");
    let meta_idx = harnesses
        .iter()
        .position(|h| h.node.node_id() == meta_leader)
        .expect("meta leader idx");
    for idx in 0..group_count {
        let gid = data_group_id(idx);
        let leader = harnesses[0]
            .node
            .wait_group_leader(gid, Duration::from_secs(5))
            .await
            .expect("group leader");
        harnesses[meta_idx]
            .node
            .propose_meta(MetaCommand::UpdateGroupLeader {
                group_id: gid,
                leader: Some(leader),
            })
            .await
            .expect("update leader");
    }
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        if harnesses
            .iter()
            .all(|h| h.node.route_snapshot().version >= 1)
        {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "route_snapshot did not initialize on all nodes"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    harnesses
}

fn find_leader_idx(harnesses: &[TestNodeHarness], group_id: GroupId) -> usize {
    harnesses
        .iter()
        .position(|h| h.node.group_role(group_id) == GroupRole::Leader)
        .expect("must have leader")
}

#[tokio::test]
async fn clu_raft_batch_pubsub_01_three_node_replication_failover_and_broadcast() {
    let mut nodes = start_3_node_cluster(2, 500).await;

    // 验证 AppendBatcher 心跳聚合统计
    tokio::time::sleep(Duration::from_millis(160)).await;
    let meta_leader_idx = find_leader_idx(&nodes, META_GROUP_ID);
    let (batches, reqs) = nodes[meta_leader_idx].node.batcher_stats();
    assert!(batches > 0 && reqs >= batches);

    // 验证 RouteSnapshot 已复制到全部 3 节点 (轮询等待 follower apply 完成, 避免并发负载下时序抖动)
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        if nodes.iter().all(|h| h.node.route_snapshot().version >= 1) {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "route_snapshot did not replicate to all nodes in time"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    // 写入 DataGroup 1 (取 slot 0 归属组)
    let key = b"clu_k1";
    let slot = key_slot(key);
    let gid = nodes[0]
        .node
        .route_snapshot()
        .slot_entry(slot)
        .expect("slot")
        .group_id;
    let l_idx = find_leader_idx(&nodes, gid);
    let f_idx = (l_idx + 1) % 3;

    let mut batch = StorageBatch::new();
    batch.push(StorageOp::Put {
        cf: CfKind::Meta,
        key: encode_meta_key(key),
        value: MetaValue::InlineString {
            expire_ms: 0,
            data: b"clu_v1".to_vec(),
        }
        .encode(),
    });
    nodes[l_idx]
        .node
        .propose_data_batch(gid, batch)
        .await
        .expect("propose");

    // Leader LeaseRead 成功, Follower 拒绝
    nodes[l_idx]
        .node
        .ensure_linearizable_read(gid)
        .await
        .expect("leader lease read");
    assert!(
        nodes[f_idx]
            .node
            .ensure_linearizable_read(gid)
            .await
            .is_err()
    );

    // 集群 PubSub 广播 (Node 0 发布 -> Node 1/2 接收)
    struct RecSink(Mutex<Vec<PubSubMessage>>);
    impl PubSubSink for RecSink {
        fn try_send(&self, msg: PubSubMessage) -> DeliverStatus {
            self.0.lock().push(msg);
            DeliverStatus::Delivered
        }
    }
    let sink = Arc::new(RecSink(Mutex::new(Vec::new())));
    let sub_id = nodes[1].node.pubsub().register_subscriber(sink.clone());
    nodes[1]
        .node
        .pubsub()
        .subscribe(sub_id, &[Bytes::from_static(b"ch:inv")]);
    assert_eq!(nodes[0].node.publish_cluster_pubsub(b"ch:inv", b"p1"), 0);
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert_eq!(
        sink.0.lock().as_slice(),
        &[PubSubMessage::Message {
            channel: Bytes::from_static(b"ch:inv"),
            payload: Bytes::from_static(b"p1"),
        }]
    );
    nodes[1].node.pubsub().unregister_subscriber(sub_id);

    // 停掉当前 Leader, 剩余 2 节点重新选主并可继续写入
    let stopped_id = nodes[l_idx].node.node_id();
    let stopped = nodes.remove(l_idx);
    stopped.node.shutdown().await.expect("shutdown leader");
    let mut wrote_after_failover = false;
    for _ in 0..60 {
        if let Some(pos) = nodes.iter().position(|h| {
            h.node.group_role(gid) == GroupRole::Leader && h.node.node_id() != stopped_id
        }) {
            let mut b2 = StorageBatch::new();
            b2.push(StorageOp::Put {
                cf: CfKind::Meta,
                key: encode_meta_key(b"clu_k2"),
                value: MetaValue::InlineString {
                    expire_ms: 0,
                    data: b"clu_v2".to_vec(),
                }
                .encode(),
            });
            if nodes[pos].node.propose_data_batch(gid, b2).await.is_ok() {
                wrote_after_failover = true;
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(wrote_after_failover, "write after failover must succeed");

    for h in nodes {
        h.node.shutdown().await.expect("shutdown");
    }
}

#[tokio::test]
async fn clu_snap_01_safe_slot_sst_snapshot_and_isolation() {
    let nodes = start_3_node_cluster(2, 10).await;
    let key_a = b"{snapA}:h1";
    let slot_a = key_slot(key_a);
    let gid = nodes[0]
        .node
        .route_snapshot()
        .slot_entry(slot_a)
        .expect("slot")
        .group_id;
    let l_idx = find_leader_idx(&nodes, gid);

    let mut b = StorageBatch::new();
    b.push(StorageOp::Put {
        cf: CfKind::Meta,
        key: encode_meta_key(key_a),
        value: MetaValue::Hash {
            expire_ms: 0,
            version: 77,
            size: 1,
        }
        .encode(),
    });
    b.push(StorageOp::Put {
        cf: CfKind::Subkey,
        key: encode_subkey(key_a, 77, SubkeyTag::Hash, b"f1"),
        value: b"val1".to_vec(),
    });
    nodes[l_idx]
        .node
        .propose_data_batch(gid, b)
        .await
        .expect("propose hash");

    nodes[l_idx]
        .node
        .trigger_snapshot(gid)
        .await
        .expect("trigger snapshot");
    let subkey = encode_subkey(key_a, 77, SubkeyTag::Hash, b"f1");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        let all_synced = nodes.iter().all(|h| {
            h.node
                .data_db()
                .get_pinned(CfKind::Subkey, &subkey)
                .ok()
                .flatten()
                == Some(Bytes::from_static(b"val1"))
        });
        if all_synced {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "snapshot/replication did not sync to all nodes in time"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    for h in nodes {
        h.node.shutdown().await.expect("shutdown");
    }
}
