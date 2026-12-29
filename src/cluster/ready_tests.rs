//! `ADR-0027` (`T28`) 同步 `Ready`-Loop 批驱动 MultiRaft 端到端测试与 `OpenRaft` 对比微基准.

use std::sync::Arc;
use std::time::{Duration, Instant};

use tempfile::TempDir;

use super::*;
use crate::codec::{MetaValue, encode_meta_key};
use crate::common::AiKvConfig;
use crate::pubsub::PubSubHub;
use crate::storage::{CfKind, DataDB, StorageBatch, StorageOp, StoreView};

struct NodeH {
    node: ClusterNode,
    _data_dir: TempDir,
    _log_dir: TempDir,
}

async fn start_node(node_id: u16, sync_log: bool, witness_replicas: u16, groups: u16) -> NodeH {
    let data_dir = TempDir::new().expect("data tmp");
    let log_dir = TempDir::new().expect("log tmp");
    let mut cfg = AiKvConfig::for_testing();
    cfg.storage.data_dir = data_dir.path().to_string_lossy().into_owned();
    cfg.cluster.enabled = true;
    cfg.cluster.node_id = node_id;
    cfg.cluster.data_group_count = groups;
    cfg.cluster.replication_factor = 3;
    cfg.cluster.witness_replicas = witness_replicas;
    cfg.cluster.raft_sync_log = sync_log;
    cfg.cluster.raft_log_async_sync_interval_ms = if sync_log { 0 } else { 30 };
    cfg.cluster.raft_wal_preallocate_bytes = 4 * 1024 * 1024;
    cfg.cluster.raft_log_dir = log_dir.path().to_string_lossy().into_owned();
    cfg.cluster.heartbeat_interval_ms = 60;
    cfg.cluster.election_timeout_min_ms = 240;
    cfg.cluster.election_timeout_max_ms = 480;
    cfg.cluster.auto_balance_leaders = false;

    let db = Arc::new(DataDB::open_with_wal_mode(data_dir.path(), &cfg.storage, true).expect("db"));
    let node = ClusterNode::start(
        &cfg.cluster,
        db,
        Arc::new(PubSubHub::new()),
        format!("127.0.0.1:{}", 7500 + node_id),
        "127.0.0.1:0",
    )
    .await
    .expect("start");
    NodeH {
        node,
        _data_dir: data_dir,
        _log_dir: log_dir,
    }
}

async fn boot_3(sync_log: bool, witness_replicas: u16, groups: u16) -> Vec<NodeH> {
    let nodes = vec![
        start_node(1, sync_log, witness_replicas, groups).await,
        start_node(2, sync_log, witness_replicas, groups).await,
        start_node(3, sync_log, witness_replicas, groups).await,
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
        assert!(tokio::time::Instant::now() < deadline, "bootstrap timeout");
        tokio::time::sleep(Duration::from_millis(20)).await;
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
async fn ready_loop_3_node_writes_lease_read_failover_and_witness() {
    let mut nodes = boot_3(false, 1, 2).await;
    let gid = data_group_id(0);
    let snap = nodes[0].node.route_snapshot();
    let wit_id = *snap.groups[&gid].witnesses.iter().next().expect("witness");

    let l_idx = nodes
        .iter()
        .position(|h| h.node.group_role(gid) == GroupRole::Leader)
        .expect("leader");
    let w_idx = nodes
        .iter()
        .position(|h| h.node.node_id() == wit_id)
        .expect("witness idx");

    for i in 0..30u32 {
        let k = format!("{{rl}}:k{i}");
        nodes[l_idx]
            .node
            .propose_data_batch(gid, put_batch(k.as_bytes(), format!("v{i}").as_bytes()))
            .await
            .expect("ready loop write");
    }
    // 线性一致读 (LeaseRead 0 RTT)
    nodes[l_idx]
        .node
        .ensure_linearizable_read(gid)
        .await
        .expect("linearizable read");

    // 校验跨组单帧 MultiRaftBatch 统计生效
    let (frames, msgs) = nodes[l_idx].node.batcher_stats();
    assert!(frames > 0 && msgs >= frames, "frames={frames} msgs={msgs}");

    // 等待另一个数据副本追平, 并确认 Witness 业务 MetaCF 严格零写入
    let k0 = encode_meta_key(b"{rl}:k0");
    let other_data = (0..3)
        .find(|&i| i != l_idx && i != w_idx)
        .expect("other data");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while nodes[other_data]
        .node
        .data_db()
        .get_pinned(CfKind::Meta, &k0)
        .expect("get")
        .is_none()
    {
        assert!(tokio::time::Instant::now() < deadline, "replica catchup");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(
        nodes[w_idx]
            .node
            .data_db()
            .get_pinned(CfKind::Meta, &k0)
            .expect("witness get"),
        None
    );

    // 强停 Leader 触发切主, 验证新 Leader 继续写入且全部 30 键 0 丢失
    let old_leader = nodes.remove(l_idx);
    old_leader.node.shutdown().await.expect("stop leader");
    let new_l = {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(6);
        loop {
            if let Some(pos) = nodes
                .iter()
                .position(|h| h.node.group_role(gid) == GroupRole::Leader)
            {
                let is_wit = nodes[pos]
                    .node
                    .route_snapshot()
                    .groups
                    .get(&gid)
                    .is_some_and(|g| g.is_witness(nodes[pos].node.node_id()));
                if !is_wit {
                    break pos;
                }
            }
            assert!(tokio::time::Instant::now() < deadline, "failover timeout");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    nodes[new_l]
        .node
        .propose_data_batch(gid, put_batch(b"{rl}:after", b"ok"))
        .await
        .expect("write after failover");
    for i in 0..30u32 {
        let k = encode_meta_key(format!("{{rl}}:k{i}").as_bytes());
        assert!(
            nodes[new_l]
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
async fn ready_loop_t25_wiped_same_node_id_recovery() {
    let mut nodes = boot_3(false, 0, 1).await;
    let eps: Vec<NodeEndpoint> = nodes
        .iter()
        .map(|h| NodeEndpoint {
            node_id: h.node.node_id(),
            client_addr: h.node.client_addr().to_string(),
            raft_addr: h.node.raft_addr().to_string(),
        })
        .collect();
    let gid = data_group_id(0);
    let l_idx = nodes
        .iter()
        .position(|h| h.node.group_role(gid) == GroupRole::Leader)
        .expect("leader");
    for i in 0..10u32 {
        nodes[l_idx]
            .node
            .propose_data_batch(gid, put_batch(format!("{{w}}:k{i}").as_bytes(), b"v"))
            .await
            .expect("write");
    }
    let victim_idx = (l_idx + 1) % 3;
    let victim_id = nodes[victim_idx].node.node_id() as u16;
    let victim_addr = nodes[victim_idx].node.raft_addr().to_string();
    let victim = nodes.remove(victim_idx);
    victim.node.shutdown().await.expect("stop victim");

    let new_data = TempDir::new().expect("data tmp");
    let new_log = TempDir::new().expect("log tmp");
    let mut cfg = AiKvConfig::for_testing();
    cfg.storage.data_dir = new_data.path().to_string_lossy().into_owned();
    cfg.cluster.enabled = true;
    cfg.cluster.node_id = victim_id;
    cfg.cluster.data_group_count = 1;
    cfg.cluster.replication_factor = 3;
    cfg.cluster.raft_sync_log = false;
    cfg.cluster.raft_wal_preallocate_bytes = 4 * 1024 * 1024;
    cfg.cluster.raft_log_dir = new_log.path().to_string_lossy().into_owned();
    cfg.cluster.heartbeat_interval_ms = 60;
    cfg.cluster.election_timeout_min_ms = 240;
    cfg.cluster.election_timeout_max_ms = 480;
    cfg.cluster.auto_balance_leaders = false;
    let db = Arc::new(DataDB::open_with_wal_mode(new_data.path(), &cfg.storage, true).expect("db"));
    let restarted = ClusterNode::start(
        &cfg.cluster,
        db,
        Arc::new(PubSubHub::new()),
        format!("127.0.0.1:{}", 7500 + victim_id),
        &victim_addr,
    )
    .await
    .expect("restart");
    restarted.register_peers(&eps);

    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while restarted.route_snapshot().version < 1 && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    assert!(
        restarted.route_snapshot().version >= 1,
        "ReadyLoop T25 wiped node did not recover MetaRaft"
    );
    let _ = restarted.shutdown().await;
    for h in nodes {
        h.node.shutdown().await.expect("shutdown");
    }
}

/// 本机 3 节点 release `c=1` 写延迟与 `MultiRaftBatch` 合批率微基准.
#[tokio::test]
#[ignore = "local release c=1 ReadyLoop benchmark"]
async fn bench_c1_ready_loop() {
    let cases = [
        ("readyloop_sync_true", true),
        ("readyloop_sync_false", false),
    ];
    for (name, sync_log) in cases {
        let nodes = boot_3(sync_log, 0, 1).await;
        let gid = data_group_id(0);
        let l_idx = nodes
            .iter()
            .position(|h| h.node.group_role(gid) == GroupRole::Leader)
            .expect("leader");
        for i in 0..30u32 {
            nodes[l_idx]
                .node
                .propose_data_batch(gid, put_batch(format!("{{b}}:w{i}").as_bytes(), b"v"))
                .await
                .expect("warmup");
        }
        let n = 400u32;
        let mut us = Vec::with_capacity(n as usize);
        let t_all = Instant::now();
        for i in 0..n {
            let b = put_batch(format!("{{b}}:k{i}").as_bytes(), b"payload_128b_test");
            let t0 = Instant::now();
            nodes[l_idx]
                .node
                .propose_data_batch(gid, b)
                .await
                .expect("write");
            us.push(t0.elapsed().as_micros() as u64);
        }
        let total_s = t_all.elapsed().as_secs_f64();
        us.sort_unstable();
        let p50 = us[us.len() / 2];
        let p99 = us[(us.len() * 99) / 100];
        let avg = us.iter().sum::<u64>() / us.len() as u64;
        let ops = (f64::from(n) / total_s) as u64;
        let (frames, msgs) = nodes[l_idx].node.batcher_stats();
        println!(
            "{name}: ops/s={ops} avg_us={avg} p50_us={p50} p99_us={p99} frames={frames} msgs={msgs}"
        );
        for h in nodes {
            h.node.shutdown().await.expect("shutdown");
        }
    }
}

#[tokio::test]
async fn ready_loop_t31_online_slot_migration_and_witness() {
    let nodes = boot_3(false, 1, 2).await;
    let slot = 0u16;
    let snap = nodes[0].node.route_snapshot();
    let src_gid = snap.slot_entry(slot).expect("slot 0").group_id;
    let dst_gid = if src_gid == data_group_id(0) {
        data_group_id(1)
    } else {
        data_group_id(0)
    };
    let dl = tokio::time::Instant::now() + Duration::from_secs(5);
    while [src_gid, dst_gid].iter().any(|&g| {
        nodes
            .iter()
            .all(|h| h.node.group_role(g) != GroupRole::Leader)
            || nodes.iter().any(|h| {
                h.node
                    .route_snapshot()
                    .groups
                    .get(&g)
                    .and_then(|t| t.leader)
                    .is_none()
            })
            || nodes.iter().any(|h| {
                h.node.group_role(g) == GroupRole::Leader
                    && h.node
                        .route_snapshot()
                        .groups
                        .get(&g)
                        .is_some_and(|t| t.is_witness(h.node.node_id()))
            })
    }) {
        assert!(
            tokio::time::Instant::now() < dl,
            "src/dst group leader timeout"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let snap = nodes[0].node.route_snapshot();
    let src_leader_id = nodes[0]
        .node
        .resolved_group_leader(&snap, src_gid)
        .expect("src leader");
    let src_idx = nodes
        .iter()
        .position(|h| h.node.node_id() == src_leader_id)
        .expect("src idx");
    let wit_id = *snap.groups[&dst_gid].witnesses.iter().next().expect("wit");
    let wit_idx = nodes
        .iter()
        .position(|h| h.node.node_id() == wit_id)
        .expect("wit idx");

    let mut keys = Vec::new();
    let mut cand = 0u32;
    while keys.len() < 15 {
        let k = format!("mkey{cand}");
        cand += 1;
        if crate::common::key_slot(k.as_bytes()) == slot {
            keys.push(k);
        }
    }
    for (i, k) in keys.iter().enumerate() {
        nodes[src_idx]
            .node
            .propose_data_batch(
                src_gid,
                put_batch(k.as_bytes(), format!("mv{i}").as_bytes()),
            )
            .await
            .expect("pre-migrate write");
    }

    nodes[src_idx]
        .node
        .migrate_slots(slot, slot + 1, dst_gid)
        .await
        .expect("ready loop migrate slot 0");

    let dst_snap = nodes[0].node.route_snapshot();
    assert_eq!(
        dst_snap.slot_entry(slot).expect("slot after").group_id,
        dst_gid
    );
    let dst_leader_id = nodes[0]
        .node
        .resolved_group_leader(&dst_snap, dst_gid)
        .expect("dst leader");
    let dst_idx = nodes
        .iter()
        .position(|h| h.node.node_id() == dst_leader_id)
        .expect("dst idx");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(4);
    let k0 = encode_meta_key(keys[0].as_bytes());
    while nodes[dst_idx]
        .node
        .data_db()
        .get_pinned(CfKind::Meta, &k0)
        .expect("get")
        .is_none()
    {
        assert!(tokio::time::Instant::now() < deadline, "dst key 0 missing");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    for (i, k) in keys.iter().enumerate() {
        let ek = encode_meta_key(k.as_bytes());
        assert_eq!(
            nodes[dst_idx]
                .node
                .data_db()
                .get_pinned(CfKind::Meta, &ek)
                .expect("read dst"),
            Some(bytes::Bytes::from(
                MetaValue::InlineString {
                    expire_ms: 0,
                    data: format!("mv{i}").into_bytes(),
                }
                .encode()
            )),
            "migrated key {k} mismatch"
        );
        // 3 节点 2 组下, dst_gid 的 Witness 可能是 src_gid 的 DataReplica (共址保留原数据防误删);
        // 仅当该节点在 src_gid 上不是 DataReplica 时严格断言零业务落盘.
        let is_src_data = dst_snap
            .groups
            .get(&src_gid)
            .is_some_and(|g| g.members.contains(&wit_id) && !g.is_witness(wit_id));
        if !is_src_data {
            assert_eq!(
                nodes[wit_idx]
                    .node
                    .data_db()
                    .get_pinned(CfKind::Meta, &ek)
                    .expect("witness read"),
                None,
                "Witness must stay empty after slot migration"
            );
        }
    }

    for h in nodes {
        h.node.shutdown().await.expect("shutdown");
    }
}

#[tokio::test]
async fn ready_loop_t32_streaming_snapshot_catchup_and_witness_meta() {
    let mut nodes = boot_3(false, 1, 1).await;
    let eps: Vec<NodeEndpoint> = nodes
        .iter()
        .map(|h| NodeEndpoint {
            node_id: h.node.node_id(),
            client_addr: h.node.client_addr().to_string(),
            raft_addr: h.node.raft_addr().to_string(),
        })
        .collect();
    let gid = data_group_id(0);
    let snap = nodes[0].node.route_snapshot();
    let wit_id = *snap.groups[&gid].witnesses.iter().next().expect("wit");
    let l_idx = nodes
        .iter()
        .position(|h| h.node.group_role(gid) == GroupRole::Leader)
        .expect("leader");
    let w_idx = nodes
        .iter()
        .position(|h| h.node.node_id() == wit_id)
        .expect("wit idx");
    let victim_idx = (0..3)
        .find(|&i| i != l_idx && i != w_idx)
        .expect("data replica victim");
    let victim_id = nodes[victim_idx].node.node_id() as u16;
    let victim_addr = nodes[victim_idx].node.raft_addr().to_string();

    let victim = nodes.remove(victim_idx);
    victim.node.shutdown().await.expect("stop victim");

    let live_l_idx = nodes
        .iter()
        .position(|h| h.node.group_role(gid) == GroupRole::Leader)
        .expect("live leader");
    for i in 0..100u32 {
        nodes[live_l_idx]
            .node
            .propose_data_batch(
                gid,
                put_batch(
                    format!("{{snap}}:k{i}").as_bytes(),
                    format!("sv{i}").as_bytes(),
                ),
            )
            .await
            .expect("write while victim offline");
    }
    nodes[live_l_idx]
        .node
        .trigger_snapshot(gid)
        .await
        .expect("trigger snapshot");
    tokio::time::sleep(Duration::from_millis(200)).await;

    let new_data = TempDir::new().expect("new data");
    let new_log = TempDir::new().expect("new log");
    let mut cfg = AiKvConfig::for_testing();
    cfg.storage.data_dir = new_data.path().to_string_lossy().into_owned();
    cfg.cluster.enabled = true;
    cfg.cluster.node_id = victim_id;
    cfg.cluster.data_group_count = 1;
    cfg.cluster.replication_factor = 3;
    cfg.cluster.witness_replicas = 1;
    cfg.cluster.raft_sync_log = false;
    cfg.cluster.raft_wal_preallocate_bytes = 4 * 1024 * 1024;
    cfg.cluster.raft_log_dir = new_log.path().to_string_lossy().into_owned();
    cfg.cluster.heartbeat_interval_ms = 60;
    cfg.cluster.election_timeout_min_ms = 240;
    cfg.cluster.election_timeout_max_ms = 480;
    cfg.cluster.auto_balance_leaders = false;
    let db = Arc::new(DataDB::open_with_wal_mode(new_data.path(), &cfg.storage, true).expect("db"));
    let restarted = ClusterNode::start(
        &cfg.cluster,
        db,
        Arc::new(PubSubHub::new()),
        format!("127.0.0.1:{}", 7500 + victim_id),
        &victim_addr,
    )
    .await
    .expect("restart");
    restarted.register_peers(&eps);

    let k99 = encode_meta_key(b"{snap}:k99");
    let k0 = encode_meta_key(b"{snap}:k0");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(8);
    while restarted
        .data_db()
        .get_pinned(CfKind::Meta, &k0)
        .expect("get")
        .is_none()
        || restarted
            .data_db()
            .get_pinned(CfKind::Meta, &k99)
            .expect("get")
            .is_none()
    {
        assert!(
            tokio::time::Instant::now() < deadline,
            "victim did not catch up via streaming ReadyFullSnapshot"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    for i in 0..100u32 {
        let ek = encode_meta_key(format!("{{snap}}:k{i}").as_bytes());
        assert_eq!(
            restarted
                .data_db()
                .get_pinned(CfKind::Meta, &ek)
                .expect("read"),
            Some(bytes::Bytes::from(
                MetaValue::InlineString {
                    expire_ms: 0,
                    data: format!("sv{i}").into_bytes(),
                }
                .encode()
            )),
            "snapshot key {i} missing on restarted node"
        );
    }
    let live_w_idx = nodes
        .iter()
        .position(|h| h.node.node_id() == wit_id)
        .expect("live witness");
    assert_eq!(
        nodes[live_w_idx]
            .node
            .data_db()
            .get_pinned(CfKind::Meta, &k0)
            .expect("wit get"),
        None
    );

    let _ = restarted.shutdown().await;
    for h in nodes {
        h.node.shutdown().await.expect("shutdown");
    }
}

#[test]
fn ready_loop_t32_stale_snapshot_rejected_without_advancing_commit() {
    use crate::cluster::raft_core::{CoreConfig, RaftCore};
    use crate::cluster::shared_wal_io::WalHardState;
    use std::collections::BTreeSet;

    let hs = WalHardState {
        vote_term: 5,
        vote_node: 1,
        vote_committed: true,
        committed_index: 10,
        committed_term: 5,
        committed_node: 1,
    };
    let mut core = RaftCore::new(
        CoreConfig {
            group_id: 1,
            node_id: 2,
            heartbeat_ticks: 3,
            election_min_ticks: 12,
            election_max_ticks: 24,
            lease_ticks: 6,
        },
        hs,
        0,
        0,
        10,
        5,
        BTreeSet::from([1, 2, 3]),
        BTreeSet::new(),
    );
    let ok = core.apply_committed_snapshot(4, 1, 50, 4, BTreeSet::from([1, 2, 3]), BTreeSet::new());
    assert!(!ok);
    assert_eq!(core.committed_index(), 10);
    assert_eq!(core.applied_index(), 0);
}

#[test]
fn ready_loop_t35_delayed_append_resp_does_not_extend_lease() {
    use crate::cluster::raft_core::{
        CoreConfig, LEASE_SEND_CTX_BIT, RaftCore, RaftMsgPayload, RaftWireMsg, ReadyBatch,
        monotonic_now_ns,
    };
    use crate::cluster::shared_wal_io::WalHardState;
    use std::collections::BTreeSet;

    // 推进单调时钟超过 200ms, 使 old_ms = 0 明显早于 lease_win (120ms).
    std::thread::sleep(Duration::from_millis(160));
    let now_ms = monotonic_now_ns() / 1_000_000;
    let stale_send_ms = now_ms.saturating_sub(150).max(1);

    let mut core = RaftCore::new(
        CoreConfig {
            group_id: 1,
            node_id: 1,
            heartbeat_ticks: 3,
            election_min_ticks: 12,
            election_max_ticks: 24,
            lease_ticks: 6,
        },
        WalHardState::default(),
        0,
        0,
        0,
        0,
        BTreeSet::from([1, 2, 3]),
        BTreeSet::new(),
    );
    core.bootstrap_membership(BTreeSet::from([1, 2, 3]), BTreeSet::new());
    let mut rb = ReadyBatch::default();
    let empty_wal = |_: u64, _: u64| Vec::new();
    // 驱动成为 Leader 并提交 no-op.
    core.transfer_leader(1, &mut rb);
    core.step(
        RaftWireMsg {
            group_id: 1,
            from: 2,
            to: 1,
            term: core.term(),
            payload: RaftMsgPayload::VoteResp { granted: true },
        },
        &mut rb,
        &empty_wal,
    );
    let _ = rb;
    // 模拟延迟到达的过期 AppendResp (send_ms 已超 120ms 租约窗): 严禁续租!
    let mut rb2 = ReadyBatch::default();
    core.step(
        RaftWireMsg {
            group_id: 1,
            from: 2,
            to: 1,
            term: core.term(),
            payload: RaftMsgPayload::AppendResp {
                success: true,
                match_index: core.last_log_index(),
                conflict_index: 0,
                conflict_term: 0,
                read_ctx: LEASE_SEND_CTX_BIT | stale_send_ms,
            },
        },
        &mut rb2,
        &empty_wal,
    );
    assert_eq!(
        core.lease_valid_until_ns(),
        0,
        "stale delayed AppendResp must never extend LeaseRead window"
    );
}

#[tokio::test]
async fn ready_loop_t35_silent_heartbeat_renews_lease_and_stepdown_clears() {
    let nodes = boot_3(false, 0, 1).await;
    let gid = data_group_id(0);
    let l_idx = nodes
        .iter()
        .position(|h| h.node.group_role(gid) == GroupRole::Leader)
        .expect("leader");
    nodes[l_idx]
        .node
        .propose_data_batch(gid, put_batch(b"{t35}:k", b"v"))
        .await
        .expect("seed");
    // 静默等待 450ms (远超 120ms 租约窗), 验证纯心跳 AppendResp 即使 rb.is_empty() 也持续续租.
    tokio::time::sleep(Duration::from_millis(450)).await;
    nodes[l_idx]
        .node
        .ensure_linearizable_read(gid)
        .await
        .expect("lease read after silent period");
    let follower_idx = (0..3).find(|&i| i != l_idx).expect("follower");
    let follower_id = nodes[follower_idx].node.node_id();
    nodes[l_idx]
        .node
        .transfer_group_leader(gid, follower_id)
        .await
        .expect("transfer leader");
    let dl = tokio::time::Instant::now() + Duration::from_secs(3);
    while nodes[l_idx].node.group_role(gid) == GroupRole::Leader {
        assert!(tokio::time::Instant::now() < dl, "stepdown timeout");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        nodes[l_idx]
            .node
            .ensure_linearizable_read(gid)
            .await
            .is_err(),
        "stepped-down leader must immediately reject linearizable read"
    );
    for h in nodes {
        h.node.shutdown().await.expect("shutdown");
    }
}
