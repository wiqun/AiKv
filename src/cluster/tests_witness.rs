//! 黄金方案 1 (`ADR-0026`) 与 `T25` 端到端集成测试:
//! - T22: 3 节点 `RaftLogDB` (`raft_sync_log=false` + `MetaRaft` 强刷隔离) 读写与故障切主;
//! - T24: 3 节点 `2 DataReplica + 1 Log-Only Witness` 业务零落盘, 单数据副本宕机不断写与 0 丢数;
//! - T25: 4 节点 (`meta_voter_cap=3`) 同名空盘节点 (Voter/Learner, bootstrap/snapshot) 重启自动收敛.

use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use tempfile::TempDir;

use super::*;
use crate::codec::{MetaValue, encode_meta_key};
use crate::common::AiKvConfig;
use crate::pubsub::PubSubHub;
use crate::storage::{CfKind, DataDB, StorageBatch, StorageOp, StoreView};

struct Harness {
    node: ClusterNode,
    _data_dir: TempDir,
    _log_dir: TempDir,
}

async fn start_custom_node(node_id: u16, sync_log: bool, witness_replicas: u16) -> Harness {
    let data_dir = TempDir::new().expect("data tmp");
    let log_dir = TempDir::new().expect("log tmp");
    let mut cfg = AiKvConfig::for_testing();
    cfg.storage.data_dir = data_dir.path().to_string_lossy().into_owned();
    cfg.cluster.enabled = true;
    cfg.cluster.node_id = node_id;
    cfg.cluster.data_group_count = 1;
    cfg.cluster.replication_factor = 3;
    cfg.cluster.witness_replicas = witness_replicas;
    cfg.cluster.raft_sync_log = sync_log;
    cfg.cluster.raft_log_async_sync_interval_ms = if sync_log { 0 } else { 30 };
    cfg.cluster.raft_log_dir = log_dir.path().to_string_lossy().into_owned();
    cfg.cluster.heartbeat_interval_ms = 60;
    cfg.cluster.election_timeout_min_ms = 250;
    cfg.cluster.election_timeout_max_ms = 500;
    cfg.cluster.auto_balance_leaders = false;

    let data_db = Arc::new(DataDB::open(data_dir.path(), &cfg.storage).expect("open db"));
    let node = ClusterNode::start(
        &cfg.cluster,
        data_db,
        Arc::new(PubSubHub::new()),
        format!("127.0.0.1:{}", 7300 + node_id),
        "127.0.0.1:0",
    )
    .await
    .expect("start node");
    Harness {
        node,
        _data_dir: data_dir,
        _log_dir: log_dir,
    }
}

async fn boot_3_nodes(sync_log: bool, witness_replicas: u16) -> Vec<Harness> {
    let nodes = vec![
        start_custom_node(1, sync_log, witness_replicas).await,
        start_custom_node(2, sync_log, witness_replicas).await,
        start_custom_node(3, sync_log, witness_replicas).await,
    ];
    let eps: Vec<NodeEndpoint> = nodes
        .iter()
        .map(|h| NodeEndpoint {
            node_id: h.node.node_id(),
            client_addr: h.node.client_addr().to_string(),
            raft_addr: h.node.raft_addr().to_string(),
        })
        .collect();
    for h in &nodes {
        h.node.register_peers(&eps);
    }
    nodes[0].node.bootstrap(eps).await.expect("bootstrap");

    let gid = data_group_id(0);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(6);
    loop {
        let all_ready = nodes.iter().all(|h| h.node.route_snapshot().version >= 1);
        let leader = nodes
            .iter()
            .find(|h| h.node.group_role(gid) == GroupRole::Leader);
        if all_ready && let Some(lh) = leader {
            let is_wit = lh
                .node
                .route_snapshot()
                .groups
                .get(&gid)
                .is_some_and(|g| g.is_witness(lh.node.node_id()));
            if !is_wit {
                break;
            }
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "cluster bootstrap ready timeout"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    nodes
}

fn put_batch(key: &[u8], val: &[u8]) -> StorageBatch {
    let mut b = StorageBatch::new();
    b.push(StorageOp::Put {
        cf: CfKind::Meta,
        key: encode_meta_key(key),
        value: MetaValue::InlineString {
            expire_ms: 0,
            data: val.to_vec(),
        }
        .encode(),
    });
    b
}

#[tokio::test]
async fn clu_wit_01_three_node_two_data_one_witness_survives_data_replica_loss() {
    let mut nodes = boot_3_nodes(false, 1).await;
    let gid = data_group_id(0);
    let snap = nodes[0].node.route_snapshot();
    let witness_id = *snap.groups[&gid].witnesses.iter().next().expect("witness");
    assert_eq!(snap.groups[&gid].data_replica_count(), 2);

    let l_idx = nodes
        .iter()
        .position(|h| h.node.group_role(gid) == GroupRole::Leader)
        .expect("leader idx");
    let w_idx = nodes
        .iter()
        .position(|h| h.node.node_id() == witness_id)
        .expect("witness idx");
    assert_ne!(l_idx, w_idx, "DataGroup leader must be a DataReplica");

    for i in 0..20u32 {
        let k = format!("{{wit_e2e}}:k{i}");
        nodes[l_idx]
            .node
            .propose_data_batch(gid, put_batch(k.as_bytes(), format!("v{i}").as_bytes()))
            .await
            .expect("write before failure");
    }

    let other_data_idx = (0..3)
        .find(|&i| i != l_idx && i != w_idx)
        .expect("other data replica");
    let k0 = encode_meta_key(b"{wit_e2e}:k0");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while nodes[other_data_idx]
        .node
        .data_db()
        .get_pinned(CfKind::Meta, &k0)
        .expect("get")
        .is_none()
    {
        assert!(
            tokio::time::Instant::now() < deadline,
            "second DataReplica did not catch up"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(
        nodes[w_idx]
            .node
            .data_db()
            .get_pinned(CfKind::Meta, &k0)
            .expect("witness get"),
        None,
        "Log-Only Witness must store 0 business keys in DataDB"
    );
    assert_eq!(nodes[w_idx].node.info_summary().witness_groups, 1);

    let killed = nodes.remove(other_data_idx);
    killed.node.shutdown().await.expect("stop data replica");

    let live_leader_idx = nodes
        .iter()
        .position(|h| h.node.group_role(gid) == GroupRole::Leader)
        .expect("surviving leader");
    for i in 20..30u32 {
        let k = format!("{{wit_e2e}}:k{i}");
        nodes[live_leader_idx]
            .node
            .propose_data_batch(gid, put_batch(k.as_bytes(), format!("v{i}").as_bytes()))
            .await
            .expect("write must continue with 1 DataReplica + 1 Witness");
    }

    let survivor_w_idx = nodes
        .iter()
        .position(|h| h.node.node_id() == witness_id)
        .expect("witness survivor");
    for i in 0..30u32 {
        let k = encode_meta_key(format!("{{wit_e2e}}:k{i}").as_bytes());
        assert_eq!(
            nodes[live_leader_idx]
                .node
                .data_db()
                .get_pinned(CfKind::Meta, &k)
                .expect("read survivor"),
            Some(Bytes::from(
                MetaValue::InlineString {
                    expire_ms: 0,
                    data: format!("v{i}").into_bytes(),
                }
                .encode()
            ))
        );
        assert_eq!(
            nodes[survivor_w_idx]
                .node
                .data_db()
                .get_pinned(CfKind::Meta, &k)
                .expect("witness still empty"),
            None
        );
    }

    for h in nodes {
        h.node.shutdown().await.expect("shutdown");
    }
}

#[tokio::test]
async fn clu_memq_01_three_node_failover_and_meta_forced_sync() {
    let mut nodes = boot_3_nodes(false, 0).await;
    let gid = data_group_id(0);
    let l_idx = nodes
        .iter()
        .position(|h| h.node.group_role(gid) == GroupRole::Leader)
        .expect("leader idx");

    for i in 0..30u32 {
        let k = format!("{{mq_e2e}}:k{i}");
        nodes[l_idx]
            .node
            .propose_data_batch(gid, put_batch(k.as_bytes(), format!("v{i}").as_bytes()))
            .await
            .expect("write");
    }
    let meta_summary = nodes[l_idx].node.info_summary();
    assert!(!meta_summary.raft_log.raft_sync_log);
    assert!(
        meta_summary.raft_log.unsynced_append_batches >= 1,
        "DataGroup must use fast unsynced appends"
    );
    let total_meta_syncs: u64 = nodes
        .iter()
        .map(|h| h.node.info_summary().raft_log.meta_forced_syncs)
        .sum();
    assert!(
        total_meta_syncs >= 1,
        "MetaRaft must force sync even when raft_sync_log=false"
    );

    let old_leader = nodes.remove(l_idx);
    old_leader.node.shutdown().await.expect("stop old leader");

    let new_leader_idx = {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(6);
        loop {
            if let Some(pos) = nodes
                .iter()
                .position(|h| h.node.group_role(gid) == GroupRole::Leader)
            {
                break pos;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "new leader election timeout"
            );
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    };
    nodes[new_leader_idx]
        .node
        .propose_data_batch(gid, put_batch(b"{mq_e2e}:after", b"ok"))
        .await
        .expect("write after failover");

    for i in 0..30u32 {
        let k = encode_meta_key(format!("{{mq_e2e}}:k{i}").as_bytes());
        assert!(
            nodes[new_leader_idx]
                .node
                .data_db()
                .get_pinned(CfKind::Meta, &k)
                .expect("read")
                .is_some(),
            "key {i} missing after failover"
        );
    }

    for h in nodes {
        h.node.shutdown().await.expect("shutdown");
    }
}

#[tokio::test]
async fn t25_wiped_same_node_id_meta_raft_recovery() {
    for (wipe_idx, bootstrap_on_restart, trigger_snapshot) in [
        (2usize, true, false),
        (2usize, false, false),
        (3usize, true, false),
        (3usize, false, false),
        (2usize, false, true),
        (3usize, false, true),
    ] {
        let mut nodes = Vec::new();
        let mut data_dirs = Vec::new();
        let mut log_dirs = Vec::new();
        let mut eps = Vec::new();
        for i in 1..=4u16 {
            let data_dir = TempDir::new().expect("data tmp");
            let log_dir = TempDir::new().expect("log tmp");
            let mut cfg = AiKvConfig::for_testing();
            cfg.storage.data_dir = data_dir.path().to_string_lossy().into_owned();
            cfg.cluster.enabled = true;
            cfg.cluster.node_id = i;
            cfg.cluster.data_group_count = 2;
            cfg.cluster.replication_factor = 3;
            cfg.cluster.witness_replicas = 1;
            cfg.cluster.meta_voter_cap = 3;
            cfg.cluster.raft_log_dir = log_dir.path().to_string_lossy().into_owned();
            cfg.cluster.heartbeat_interval_ms = 60;
            cfg.cluster.election_timeout_min_ms = 200;
            cfg.cluster.election_timeout_max_ms = 400;
            cfg.cluster.auto_balance_leaders = false;
            let data_db = Arc::new(DataDB::open(data_dir.path(), &cfg.storage).expect("open db"));
            let node = ClusterNode::start(
                &cfg.cluster,
                data_db,
                Arc::new(PubSubHub::new()),
                format!("127.0.0.1:{}", 7400 + i),
                "127.0.0.1:0",
            )
            .await
            .expect("start node");
            eps.push(NodeEndpoint {
                node_id: node.node_id(),
                client_addr: node.client_addr().to_string(),
                raft_addr: node.raft_addr().to_string(),
            });
            nodes.push(node);
            data_dirs.push(data_dir);
            log_dirs.push(log_dir);
        }
        for n in &nodes {
            n.register_peers(&eps);
        }
        nodes[0].bootstrap(eps.clone()).await.expect("bootstrap");
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while !nodes.iter().all(|n| n.route_snapshot().version >= 1) {
            assert!(
                tokio::time::Instant::now() < deadline,
                "initial converge timeout"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        if trigger_snapshot {
            if let Some(lid) = nodes[0].group_current_leader(META_GROUP_ID)
                && let Some(ln) = nodes.iter().find(|n| n.node_id() == lid)
            {
                let _ = ln.trigger_snapshot(META_GROUP_ID).await;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        let victim_id = (wipe_idx + 1) as u16;
        let victim_addr = nodes[wipe_idx].raft_addr().to_string();
        let victim = nodes.remove(wipe_idx);
        let _ = victim.shutdown().await;

        let new_data = TempDir::new().expect("new data");
        let new_log = TempDir::new().expect("new log");
        let mut cfg = AiKvConfig::for_testing();
        cfg.storage.data_dir = new_data.path().to_string_lossy().into_owned();
        cfg.cluster.enabled = true;
        cfg.cluster.node_id = victim_id;
        cfg.cluster.data_group_count = 2;
        cfg.cluster.replication_factor = 3;
        cfg.cluster.witness_replicas = 1;
        cfg.cluster.meta_voter_cap = 3;
        cfg.cluster.raft_log_dir = new_log.path().to_string_lossy().into_owned();
        cfg.cluster.heartbeat_interval_ms = 60;
        cfg.cluster.election_timeout_min_ms = 200;
        cfg.cluster.election_timeout_max_ms = 400;
        cfg.cluster.auto_balance_leaders = false;
        let data_db = Arc::new(DataDB::open(new_data.path(), &cfg.storage).expect("open db"));
        let restarted = ClusterNode::start(
            &cfg.cluster,
            data_db,
            Arc::new(PubSubHub::new()),
            format!("127.0.0.1:{}", 7400 + victim_id),
            &victim_addr,
        )
        .await
        .expect("restart");
        if bootstrap_on_restart {
            restarted
                .bootstrap_members(eps.clone())
                .await
                .expect("bootstrap_members");
        } else {
            restarted.register_peers(&eps);
        }
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while restarted.route_snapshot().version < 1 && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(
            restarted.route_snapshot().version >= 1,
            "T25 failed: victim={victim_id} bootstrap={bootstrap_on_restart} snap={trigger_snapshot} stayed at route version {}",
            restarted.route_snapshot().version,
        );
        assert!(
            restarted.group_current_leader(META_GROUP_ID).is_some(),
            "T25 failed: victim={victim_id} meta leader missing"
        );
        assert!(
            nodes[0].group_current_leader(META_GROUP_ID).is_some(),
            "T25 failed: surviving leader lost meta leader"
        );
        let _ = restarted.shutdown().await;
        for n in nodes {
            let _ = n.shutdown().await;
        }
        drop(new_data);
        drop(new_log);
        drop(data_dirs);
        drop(log_dirs);
    }
}
