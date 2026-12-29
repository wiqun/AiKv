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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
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

#[tokio::test]
async fn clu_mig_02_online_slot_migration_all_types_and_roundtrip() {
    let nodes = start_3_node_cluster(4, 500).await;
    let key_str = b"{mig02}:str";
    let key_big = b"{mig02}:big";
    let key_hash = b"{mig02}:hash";
    let key_zset = b"{mig02}:zset";
    let slot = key_slot(key_str);

    let src_gid = nodes[0]
        .node
        .route_snapshot()
        .slot_entry(slot)
        .expect("slot")
        .group_id;
    let dst_gid = if src_gid == 1 { 2 } else { 1 };
    let l_idx = find_leader_idx(&nodes, src_gid);

    let big_val = vec![b'X'; 6144];
    let mut batch = StorageBatch::new();
    batch.push(StorageOp::Put {
        cf: CfKind::Meta,
        key: encode_meta_key(key_str),
        value: MetaValue::InlineString {
            expire_ms: 0,
            data: b"hello".to_vec(),
        }
        .encode(),
    });
    batch.push(StorageOp::Put {
        cf: CfKind::Meta,
        key: encode_meta_key(key_big),
        value: MetaValue::ChunkedString {
            expire_ms: 0,
            version: 10,
            byte_len: big_val.len() as u64,
        }
        .encode(),
    });
    batch.push(StorageOp::Put {
        cf: CfKind::Subkey,
        key: encode_subkey(key_big, 10, SubkeyTag::Chunk, &0u32.to_be_bytes()),
        value: big_val[..4096].to_vec(),
    });
    batch.push(StorageOp::Put {
        cf: CfKind::Subkey,
        key: encode_subkey(key_big, 10, SubkeyTag::Chunk, &1u32.to_be_bytes()),
        value: big_val[4096..].to_vec(),
    });
    batch.push(StorageOp::Put {
        cf: CfKind::Meta,
        key: encode_meta_key(key_hash),
        value: MetaValue::Hash {
            expire_ms: 0,
            version: 11,
            size: 1,
        }
        .encode(),
    });
    batch.push(StorageOp::Put {
        cf: CfKind::Subkey,
        key: encode_subkey(key_hash, 11, SubkeyTag::Hash, b"f1"),
        value: b"hv1".to_vec(),
    });
    batch.push(StorageOp::Put {
        cf: CfKind::Meta,
        key: encode_meta_key(key_zset),
        value: MetaValue::ZSet {
            expire_ms: 0,
            version: 12,
            size: 1,
        }
        .encode(),
    });
    batch.push(StorageOp::Put {
        cf: CfKind::Subkey,
        key: encode_subkey(key_zset, 12, SubkeyTag::ZSetMember, b"m1"),
        value: 42.0f64.to_be_bytes().to_vec(),
    });
    nodes[l_idx]
        .node
        .propose_data_batch(src_gid, batch)
        .await
        .expect("propose all types");

    // 迁槽至 dst_gid 并校验非法目标拒绝
    assert!(
        nodes[0]
            .node
            .migrate_slots(slot, slot + 1, src_gid)
            .await
            .is_err()
    );
    assert!(
        nodes[0]
            .node
            .migrate_slots(slot, slot + 1, 99)
            .await
            .is_err()
    );
    let summary = nodes[0]
        .node
        .migrate_slots(slot, slot + 1, dst_gid)
        .await
        .expect("migrate forward");
    assert_eq!(summary.source_group, src_gid);
    assert_eq!(summary.target_group, dst_gid);

    // 验证全部节点路由归属切换且数据完整
    for h in &nodes {
        let dl = tokio::time::Instant::now() + Duration::from_secs(4);
        while h
            .node
            .route_snapshot()
            .slot_entry(slot)
            .is_none_or(|e| e.group_id != dst_gid || e.state != SlotState::Stable)
            || h.node
                .data_db()
                .get_pinned(CfKind::Meta, &encode_meta_key(key_str))
                .expect("g")
                .is_none()
        {
            assert!(
                tokio::time::Instant::now() < dl,
                "node {} converge timeout",
                h.node.node_id()
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(
            h.node
                .data_db()
                .get_pinned(CfKind::Meta, &encode_meta_key(key_str))
                .expect("get str")
                .is_some()
        );
        assert_eq!(
            h.node
                .data_db()
                .get_pinned(
                    CfKind::Subkey,
                    &encode_subkey(key_big, 10, SubkeyTag::Chunk, &1u32.to_be_bytes())
                )
                .expect("get chunk"),
            Some(Bytes::copy_from_slice(&big_val[4096..]))
        );
    }

    // 空槽迁移与往返迁回 src_gid
    let empty_slot = (slot + 1) % crate::common::SLOT_COUNT;
    let empty_dst = if nodes[0]
        .node
        .route_snapshot()
        .slot_entry(empty_slot)
        .expect("e")
        .group_id
        == 1
    {
        2
    } else {
        1
    };
    nodes[0]
        .node
        .migrate_slots(empty_slot, empty_slot + 1, empty_dst)
        .await
        .expect("empty slot migrate");
    nodes[0]
        .node
        .migrate_slots(slot, slot + 1, src_gid)
        .await
        .expect("roundtrip migrate");
    assert_eq!(
        nodes[0]
            .node
            .route_snapshot()
            .slot_entry(slot)
            .expect("rt")
            .group_id,
        src_gid
    );

    for h in nodes {
        h.node.shutdown().await.expect("shutdown");
    }
}

#[tokio::test]
async fn clu_mig_03_fence_blocks_stale_source_and_disjoint_purge() {
    let nodes = start_3_node_cluster(4, 500).await;
    let key = b"{mig03}:k1";
    let slot = key_slot(key);
    let src_gid = nodes[0]
        .node
        .route_snapshot()
        .slot_entry(slot)
        .expect("slot")
        .group_id;
    let dst_gid = if src_gid == 1 { 2 } else { 1 };
    let l_idx = find_leader_idx(&nodes, src_gid);

    let mut batch = StorageBatch::new();
    batch.push(StorageOp::Put {
        cf: CfKind::Meta,
        key: encode_meta_key(key),
        value: MetaValue::InlineString {
            expire_ms: 0,
            data: b"keep_me".to_vec(),
        }
        .encode(),
    });
    nodes[l_idx]
        .node
        .propose_data_batch(src_gid, batch)
        .await
        .expect("propose");

    nodes[0]
        .node
        .migrate_slots(slot, slot + 1, dst_gid)
        .await
        .expect("migrate");
    tokio::time::sleep(Duration::from_millis(80)).await;

    // 共享成员节点执行 CleanupMigratedSlot 后不得误删共享 DataDB 数据
    for h in &nodes {
        assert!(
            h.node
                .data_db()
                .get_pinned(CfKind::Meta, &encode_meta_key(key))
                .expect("shared db intact")
                .is_some()
        );
    }

    // 额外校验非目标成员节点上的 SlotOwnerFence 拦截行为
    let fence = crate::cluster::migration::SlotOwnerFence::new();
    fence.advance_range(slot, slot + 1, dst_gid, 50);
    let stale_op = StorageOp::Put {
        cf: CfKind::Meta,
        key: encode_meta_key(key),
        value: b"stale".to_vec(),
    };
    assert!(!fence.should_apply_op(src_gid, &stale_op));
    assert!(fence.should_apply_op(dst_gid, &stale_op));

    for h in nodes {
        h.node.shutdown().await.expect("shutdown");
    }
}

async fn start_slow_hb_3_node_cluster() -> Vec<TestNodeHarness> {
    let mut harnesses = Vec::with_capacity(3);
    for node_id in 1..=3 {
        let data_dir = TempDir::new().expect("data tmp");
        let log_dir = TempDir::new().expect("log tmp");
        let mut cfg = AiKvConfig::for_testing();
        cfg.storage.data_dir = data_dir.path().to_string_lossy().into_owned();
        cfg.cluster.enabled = true;
        cfg.cluster.node_id = node_id;
        cfg.cluster.data_group_count = 1;
        cfg.cluster.raft_log_dir = log_dir.path().to_string_lossy().into_owned();
        cfg.cluster.heartbeat_interval_ms = 1_000;
        cfg.cluster.election_timeout_min_ms = 1_200;
        cfg.cluster.election_timeout_max_ms = 1_800;
        cfg.cluster.auto_balance_leaders = false;

        let data_db = Arc::new(DataDB::open(data_dir.path(), &cfg.storage).expect("open data db"));
        let pubsub = Arc::new(PubSubHub::new());
        let node = ClusterNode::start(&cfg.cluster, data_db, pubsub, String::new(), "127.0.0.1:0")
            .await
            .expect("start cluster node");
        harnesses.push(TestNodeHarness {
            node,
            _data_dir: data_dir,
            _log_dir: log_dir,
        });
    }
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
    let gid = data_group_id(0);
    harnesses[0]
        .node
        .wait_group_leader(gid, Duration::from_secs(5))
        .await
        .expect("initial group leader");
    harnesses
}

#[tokio::test]
async fn fresh_leader_after_transfer_falls_back_from_lease_to_read_index() {
    let nodes = start_slow_hb_3_node_cluster().await;
    let gid = data_group_id(0);
    let l_idx = find_leader_idx(&nodes, gid);
    let t_idx = (l_idx + 1) % 3;
    let target_id = nodes[t_idx].node.node_id();

    nodes[l_idx]
        .node
        .transfer_group_leader(gid, target_id)
        .await
        .expect("transfer_leader");

    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while nodes[t_idx].node.group_role(gid) != GroupRole::Leader {
        assert!(
            tokio::time::Instant::now() < deadline,
            "target node did not become leader in time"
        );
        tokio::time::sleep(Duration::from_millis(1)).await;
    }

    nodes[t_idx]
        .node
        .ensure_linearizable_read_for_slot(0, gid)
        .await
        .expect("fresh leader ensure_linearizable_read_for_slot must fall back to ReadIndex");
    nodes[t_idx]
        .node
        .ensure_linearizable_read(gid)
        .await
        .expect("fresh leader ensure_linearizable_read must fall back to ReadIndex");

    for h in nodes {
        h.node.shutdown().await.expect("shutdown");
    }
}

#[tokio::test]
async fn clu_sync_01_continuous_leader_balance_rebalances_after_skew() {
    let nodes = start_3_node_cluster(3, 500).await;
    let target_id = nodes[0].node.node_id();
    for idx in 0..3 {
        let gid = data_group_id(idx);
        let l_idx = find_leader_idx(&nodes, gid);
        if l_idx != 0 {
            nodes[l_idx]
                .node
                .transfer_group_leader(gid, target_id)
                .await
                .expect("concentrate leader on node 0");
        }
    }
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let all_on_0 = (0..3).all(|i| {
            let gid = data_group_id(i);
            nodes[0].node.group_role(gid) == GroupRole::Leader
                && nodes[0]
                    .node
                    .route_snapshot()
                    .groups
                    .get(&gid)
                    .and_then(|g| g.leader)
                    == Some(target_id)
        });
        if all_on_0 {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "leaders did not concentrate on node 0"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    let mut bstate =
        crate::cluster::sync::BalanceState::new(Duration::from_millis(1), Duration::from_millis(1));
    let bal_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        tokio::time::sleep(Duration::from_millis(20)).await;
        nodes[0].node.run_balance_step_for_test(&mut bstate).await;
        let snap = nodes[0].node.route_snapshot();
        let count0 = (0..3)
            .filter(|&i| {
                snap.groups.get(&data_group_id(i)).and_then(|g| g.leader) == Some(target_id)
            })
            .count();
        if count0 <= 1 {
            break;
        }
        assert!(
            tokio::time::Instant::now() < bal_deadline,
            "continuous balancer did not shed leaders from node 0 (count0={count0})"
        );
    }

    for h in nodes {
        h.node.shutdown().await.expect("shutdown");
    }
}

#[tokio::test]
async fn clu_sync_02_fast_cold_start_convergence_and_steady_cooldown() {
    let nodes = start_3_node_cluster(6, 500).await;
    let target_id = nodes[0].node.node_id();
    for idx in 0..6 {
        let gid = data_group_id(idx);
        let l_idx = find_leader_idx(&nodes, gid);
        if l_idx != 0 {
            nodes[l_idx]
                .node
                .transfer_group_leader(gid, target_id)
                .await
                .expect("concentrate leader on node 0");
        }
    }
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let snap = nodes[0].node.route_snapshot();
        let all_on_0 = (0..6).all(|i| {
            let gid = data_group_id(i);
            nodes[0].node.group_role(gid) == GroupRole::Leader
                && snap.groups.get(&gid).and_then(|g| g.leader) == Some(target_id)
        });
        if all_on_0 {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "concentrate timeout"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    let mut bstate =
        crate::cluster::sync::BalanceState::new(Duration::from_secs(10), Duration::from_secs(30));
    let conv_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        tokio::time::sleep(Duration::from_millis(50)).await;
        nodes[0].node.run_balance_step_for_test(&mut bstate).await;
        if bstate.is_initial_converged() {
            break;
        }
        assert!(
            tokio::time::Instant::now() < conv_deadline,
            "cold-start fast convergence did not finish within 5s"
        );
    }
    assert!(bstate.is_initial_converged());

    let gid = (0..6)
        .map(data_group_id)
        .find(|&g| nodes[0].node.group_role(g) != GroupRole::Leader)
        .expect("at least one non-node0 leader");
    let owner_idx = find_leader_idx(&nodes, gid);
    nodes[owner_idx]
        .node
        .transfer_group_leader(gid, target_id)
        .await
        .expect("re-skew one group");
    tokio::time::sleep(Duration::from_millis(100)).await;
    let before = nodes[0].node.route_snapshot();
    let count_before = (0..6)
        .filter(|&i| before.groups.get(&data_group_id(i)).and_then(|g| g.leader) == Some(target_id))
        .count();
    nodes[0].node.run_balance_step_for_test(&mut bstate).await;
    let after = nodes[0].node.route_snapshot();
    let count_after = (0..6)
        .filter(|&i| after.groups.get(&data_group_id(i)).and_then(|g| g.leader) == Some(target_id))
        .count();
    assert_eq!(
        count_before, count_after,
        "steady cooldown must prevent immediate re-transfer"
    );

    for h in nodes {
        h.node.shutdown().await.expect("shutdown");
    }
}
