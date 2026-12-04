//! `server` 集群模式端到端白盒集成测试 (`SRV-CLU-01` ~ `SRV-CLU-02`).

use std::net::{SocketAddr, TcpListener as StdTcpListener};
use std::time::Duration;

use bytes::Bytes;
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

use crate::common::{AiKvConfig, ClusterPeerConfig, key_slot};
use crate::protocol::{ParseLimits, ProtocolVersion, RespParser, RespValue, encode_bytes};
use crate::server::AiKvServer;

fn alloc_addr() -> String {
    let l = StdTcpListener::bind("127.0.0.1:0").expect("bind ephemeral");
    l.local_addr().expect("local_addr").to_string()
}

struct RespClient {
    stream: TcpStream,
    parser: RespParser,
}

impl RespClient {
    async fn connect(addr: SocketAddr) -> Self {
        let stream = TcpStream::connect(addr).await.expect("connect");
        Self {
            stream,
            parser: RespParser::new(ParseLimits::default()),
        }
    }

    async fn cmd(&mut self, args: &[&[u8]]) -> RespValue {
        let frame = RespValue::Array(Some(
            args.iter()
                .map(|a| RespValue::BulkString(Some(Bytes::copy_from_slice(a))))
                .collect(),
        ));
        let wire = encode_bytes(&frame, ProtocolVersion::Resp2);
        self.stream.write_all(&wire).await.expect("write");
        self.read_reply().await
    }

    async fn read_reply(&mut self) -> RespValue {
        let mut buf = [0u8; 8192];
        loop {
            if let Some(val) = self.parser.parse_next().expect("parse") {
                return val;
            }
            let n = tokio::time::timeout(Duration::from_secs(5), self.stream.read(&mut buf))
                .await
                .expect("read timeout")
                .expect("read io");
            assert!(n > 0, "unexpected EOF");
            self.parser.feed(&buf[..n]).expect("feed");
        }
    }
}

struct NodeSpec {
    node_id: u16,
    _dir: TempDir,
    cfg: AiKvConfig,
}

fn make_3node_specs(group_count: u16) -> Vec<NodeSpec> {
    let mut peers = Vec::new();
    let mut dirs = Vec::new();
    for nid in 1..=3u16 {
        peers.push(ClusterPeerConfig {
            node_id: nid,
            client_addr: alloc_addr(),
            raft_addr: alloc_addr(),
        });
        dirs.push(TempDir::new().expect("tempdir"));
    }

    peers
        .iter()
        .zip(dirs)
        .map(|(p, dir)| {
            let mut cfg = AiKvConfig::for_testing();
            cfg.server.bind = p.client_addr.clone();
            cfg.server.storage_worker_threads = 2;
            cfg.server.script_worker_threads = 2;
            cfg.storage.data_dir = dir.path().join("data").to_string_lossy().into_owned();
            cfg.cluster.enabled = true;
            cfg.cluster.node_id = p.node_id;
            cfg.cluster.data_group_count = group_count;
            cfg.cluster.raft_bind = p.raft_addr.clone();
            cfg.cluster.raft_log_dir = dir.path().join("raft").to_string_lossy().into_owned();
            cfg.cluster.bootstrap = p.node_id == 1;
            cfg.cluster.peers = peers.clone();
            NodeSpec {
                node_id: p.node_id,
                _dir: dir,
                cfg,
            }
        })
        .collect()
}

async fn start_cluster(specs: &[NodeSpec]) -> Vec<AiKvServer> {
    let mut out = Vec::with_capacity(specs.len());
    for s in specs {
        out.push(AiKvServer::start(s.cfg.clone()).await.expect("start node"));
    }
    wait_cluster_ready(&out).await;
    out
}

async fn wait_cluster_ready(nodes: &[AiKvServer]) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let mut all_ok = true;
        for srv in nodes {
            let mut c = RespClient::connect(srv.local_addr()).await;
            let RespValue::BulkString(Some(raw)) = c.cmd(&[b"CLUSTER", b"INFO"]).await else {
                all_ok = false;
                break;
            };
            let txt = String::from_utf8_lossy(&raw);
            if !txt.contains("cluster_state:ok") || !txt.contains("cluster_slots_assigned:16384") {
                all_ok = false;
                break;
            }
            let snap_ready = srv
                .cluster_node()
                .map(|cn| {
                    let rs = cn.route_snapshot();
                    rs.version > 0 && rs.groups.values().all(|g| g.leader.is_some())
                })
                .unwrap_or(false);
            if !snap_ready {
                all_ok = false;
                break;
            }
        }
        if all_ok {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "cluster did not become ready in time"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

fn find_slot_leader_idx(nodes: &[AiKvServer], slot: u16) -> usize {
    let rs = nodes[0].cluster_node().expect("cluster").route_snapshot();
    let gid = rs.slot_entry(slot).expect("slot").group_id;
    let leader_id = rs.groups.get(&gid).and_then(|g| g.leader).expect("leader");
    nodes
        .iter()
        .position(|s| s.cluster_node().is_some_and(|c| c.node_id() == leader_id))
        .expect("leader idx")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn srv_clu_01_three_node_cluster_commands_and_redirects() {
    let specs = make_3node_specs(4);
    let nodes = start_cluster(&specs).await;

    let mut c0 = RespClient::connect(nodes[0].local_addr()).await;
    // CLUSTER KEYSLOT & MYID & NODES & SHARDS & SLOTS
    assert_eq!(
        c0.cmd(&[b"CLUSTER", b"KEYSLOT", b"{tag}:k1"]).await,
        RespValue::Integer(i64::from(key_slot(b"{tag}:k1")))
    );
    assert!(matches!(
        c0.cmd(&[b"CLUSTER", b"MYID"]).await,
        RespValue::BulkString(Some(ref b)) if b.len() == 40
    ));
    assert!(matches!(
        c0.cmd(&[b"CLUSTER", b"NODES"]).await,
        RespValue::BulkString(Some(ref b)) if String::from_utf8_lossy(b).contains("connected")
    ));
    assert!(matches!(
        c0.cmd(&[b"CLUSTER", b"SHARDS"]).await,
        RespValue::Array(Some(ref arr)) if arr.len() == 4
    ));
    assert!(matches!(
        c0.cmd(&[b"CLUSTER", b"SLOTS"]).await,
        RespValue::Array(Some(ref arr)) if arr.len() == 4
    ));

    // 向目标槽 Leader 写入普通命令, 同槽多键, Lua 与 ATOM.EXEC
    let key1 = b"{srvclu}:k1";
    let key2 = b"{srvclu}:k2";
    let slot = key_slot(key1);
    let l_idx = find_slot_leader_idx(&nodes, slot);
    let f_idx = (l_idx + 1) % nodes.len();

    let mut lc = RespClient::connect(nodes[l_idx].local_addr()).await;
    assert_eq!(
        lc.cmd(&[b"MSET", key1, b"v1", key2, b"v2"]).await,
        RespValue::SimpleString("OK".into())
    );
    assert_eq!(
        lc.cmd(&[b"EVAL", b"return redis.call('GET', KEYS[1])", b"1", key1])
            .await,
        RespValue::BulkString(Some(Bytes::from_static(b"v1")))
    );
    assert_eq!(
        lc.cmd(&[b"CLUSTER", b"COUNTKEYSINSLOT", slot.to_string().as_bytes()])
            .await,
        RespValue::Integer(2)
    );
    assert!(matches!(
        lc.cmd(&[
            b"CLUSTER",
            b"GETKEYSINSLOT",
            slot.to_string().as_bytes(),
            b"10"
        ])
        .await,
        RespValue::Array(Some(ref arr)) if arr.len() == 2
    ));

    // 跨槽拒绝 CROSSSLOT
    assert!(matches!(
        lc.cmd(&[b"MGET", b"{crossA}:1", b"{crossB}:2"]).await,
        RespValue::Error(ref msg) if msg.starts_with("CROSSSLOT ")
    ));

    // 非 Leader 节点返回 MOVED; READONLY 允许副本读
    let mut fc = RespClient::connect(nodes[f_idx].local_addr()).await;
    assert!(matches!(
        fc.cmd(&[b"GET", key1]).await,
        RespValue::Error(ref msg) if msg.starts_with(&format!("MOVED {slot} "))
    ));
    assert!(nodes[f_idx].metrics().snapshot().redirect_moved > 0);
    assert_eq!(
        fc.cmd(&[b"READONLY"]).await,
        RespValue::SimpleString("OK".into())
    );
    // 轮询等待 Follower apply 完成即可读到 v1
    let mut got_ro = false;
    for _ in 0..40 {
        if fc.cmd(&[b"GET", key1]).await == RespValue::BulkString(Some(Bytes::from_static(b"v1"))) {
            got_ro = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(
        got_ro,
        "READONLY replica read must observe replicated value"
    );

    // 校验集群模式下 INFO server / cluster / aidb (含 MultiRaft 与 RaftLogDB)
    let RespValue::BulkString(Some(clu_info_raw)) =
        lc.cmd(&[b"INFO", b"server", b"cluster", b"aidb"]).await
    else {
        panic!("expected bulk string for cluster INFO");
    };
    let clu_info = String::from_utf8_lossy(&clu_info_raw);
    for expected in [
        "redis_mode:cluster\r\n",
        "aikv_mode:cluster\r\n",
        "cluster_enabled:1\r\n",
        "cluster_node_id:",
        "route_version:",
        "meta_raft_role:",
        "raft_groups_total:4\r\n",
        "raft_leader_groups:",
        "raft_follower_groups:",
        "raft_migration_active:0\r\n",
        "raft_pending_membership_changes:0\r\n",
        "raft_batcher_flushes:",
        "raft_batcher_entries:",
        "raft_log_sst_bytes:",
        "raft_log_mem_tables:",
        "raft_log_num_files_at_level:",
        "raft_log_block_cache_usage:",
        "raft_log_write_buffer_used_bytes:",
        "raft_log_wal_written_bytes:",
        "raft_log_write_stall_count:",
    ] {
        assert!(
            clu_info.contains(expected),
            "cluster INFO missing {expected}"
        );
    }

    for s in nodes {
        s.shutdown().await.expect("shutdown");
    }
    drop(specs);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn srv_clu_02_failover_restart_and_cross_node_pubsub() {
    let specs = make_3node_specs(4);
    let mut nodes = start_cluster(&specs).await;

    // 跨节点 Pub/Sub
    let mut sub = RespClient::connect(nodes[1].local_addr()).await;
    let mut pub_cli = RespClient::connect(nodes[0].local_addr()).await;
    let _ack = sub.cmd(&[b"SUBSCRIBE", b"clu_ch"]).await;
    let _ = pub_cli.cmd(&[b"PUBLISH", b"clu_ch", b"msg1"]).await;
    let push = sub.read_reply().await;
    assert_eq!(
        push,
        RespValue::Array(Some(vec![
            RespValue::BulkString(Some(Bytes::from_static(b"message"))),
            RespValue::BulkString(Some(Bytes::from_static(b"clu_ch"))),
            RespValue::BulkString(Some(Bytes::from_static(b"msg1"))),
        ]))
    );
    drop(sub);
    drop(pub_cli);

    // 写入数据后停掉该槽当前 Leader
    let key = b"{failover}:k1";
    let slot = key_slot(key);
    let l_idx = find_slot_leader_idx(&nodes, slot);
    let stopped_spec_idx = specs
        .iter()
        .position(|s| {
            nodes[l_idx]
                .cluster_node()
                .is_some_and(|cn| cn.node_id() == u64::from(s.node_id))
        })
        .expect("spec idx");

    {
        let mut lc = RespClient::connect(nodes[l_idx].local_addr()).await;
        assert_eq!(
            lc.cmd(&[b"SET", key, b"before_failover"]).await,
            RespValue::SimpleString("OK".into())
        );
    }

    let downed = nodes.remove(l_idx);
    downed.shutdown().await.expect("shutdown leader");

    // 轮询剩余 2 节点自动选出新 Leader 并能继续读取和写入
    let mut recovered_write = false;
    for _ in 0..80 {
        for srv in &nodes {
            let mut c = RespClient::connect(srv.local_addr()).await;
            if c.cmd(&[b"GET", key]).await
                == RespValue::BulkString(Some(Bytes::from_static(b"before_failover")))
                && c.cmd(&[b"SET", b"{failover}:k2", b"after_failover"]).await
                    == RespValue::SimpleString("OK".into())
            {
                recovered_write = true;
                break;
            }
        }
        if recovered_write {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        recovered_write,
        "remaining nodes must elect new leader and serve"
    );

    // 重启原节点并验证追平新数据
    let restarted = AiKvServer::start(specs[stopped_spec_idx].cfg.clone())
        .await
        .expect("restart node");
    let mut rc = RespClient::connect(restarted.local_addr()).await;
    assert_eq!(
        rc.cmd(&[b"READONLY"]).await,
        RespValue::SimpleString("OK".into())
    );
    let mut synced = false;
    for _ in 0..80 {
        if rc.cmd(&[b"GET", b"{failover}:k2"]).await
            == RespValue::BulkString(Some(Bytes::from_static(b"after_failover")))
        {
            synced = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(synced, "restarted node must catch up replicated writes");

    restarted.shutdown().await.expect("shutdown restarted");
    for s in nodes {
        s.shutdown().await.expect("shutdown");
    }
}

async fn wait_slot_state<F>(node: &AiKvServer, slot: u16, pred: F)
where
    F: Fn(crate::cluster::SlotState) -> bool,
{
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        if node
            .cluster_node()
            .expect("cn")
            .route_snapshot()
            .slot_entry(slot)
            .is_some_and(|e| pred(e.state))
        {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "slot {slot} state sync timeout"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

async fn wait_balanced_leaders(nodes: &[AiKvServer]) -> (u16, u64, u64) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    loop {
        let rs = nodes[0].cluster_node().expect("cluster").route_snapshot();
        let all_have_leader =
            !rs.groups.is_empty() && rs.groups.values().all(|g| g.leader.is_some());
        if all_have_leader && !rs.nodes.is_empty() {
            let mut counts: std::collections::BTreeMap<u64, usize> =
                rs.nodes.keys().map(|&nid| (nid, 0usize)).collect();
            for g in rs.groups.values() {
                if let Some(lid) = g.leader {
                    *counts.entry(lid).or_default() += 1;
                }
            }
            let min_c = counts.values().copied().min().unwrap_or(0);
            let max_c = counts.values().copied().max().unwrap_or(0);
            let leaders: Vec<(u64, u64)> = rs
                .groups
                .iter()
                .filter_map(|(&gid, g)| g.leader.map(|lid| (gid, lid)))
                .collect();
            if max_c.saturating_sub(min_c) < 2
                && let Some(&(g1, l1)) = leaders.first()
                && let Some(&(g2, _)) = leaders.iter().find(|&&(_, lid)| lid != l1)
            {
                let slot = (0..crate::common::SLOT_COUNT)
                    .find(|&s| rs.slot_entry(s).is_some_and(|e| e.group_id == g1))
                    .expect("slot in g1");
                return (slot, g1, g2);
            }
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "leaders did not balance across nodes"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn write_with_cluster_retry(
    addrs: &[SocketAddr],
    key: &[u8],
    val: &[u8],
) -> Result<(), String> {
    let mut addr = addrs[0];
    let mut ask = false;
    for _ in 0..30 {
        let mut c = RespClient::connect(addr).await;
        if ask {
            let _ = c.cmd(&[b"ASKING"]).await;
            ask = false;
        }
        match c.cmd(&[b"SET", key, val]).await {
            RespValue::SimpleString(s) if s == "OK" => return Ok(()),
            RespValue::Error(msg) if msg.starts_with("MOVED ") => {
                if let Some(a) = msg.split_whitespace().nth(2).and_then(|s| s.parse().ok()) {
                    addr = a;
                }
            }
            RespValue::Error(msg) if msg.starts_with("ASK ") => {
                if let Some(a) = msg.split_whitespace().nth(2).and_then(|s| s.parse().ok()) {
                    addr = a;
                    ask = true;
                }
            }
            RespValue::Error(msg) if msg.starts_with("TRYAGAIN ") => {
                tokio::time::sleep(Duration::from_millis(15)).await;
            }
            other => return Err(format!("unexpected reply: {other:?}")),
        }
    }
    Err("retry exhausted".into())
}

async fn read_with_cluster_retry(addrs: &[SocketAddr], key: &[u8]) -> Result<RespValue, String> {
    let mut addr = addrs[0];
    for _ in 0..30 {
        let mut c = RespClient::connect(addr).await;
        match c.cmd(&[b"GET", key]).await {
            RespValue::Error(msg) if msg.starts_with("MOVED ") => {
                if let Some(a) = msg.split_whitespace().nth(2).and_then(|s| s.parse().ok()) {
                    addr = a;
                }
            }
            RespValue::Error(msg) if msg.starts_with("TRYAGAIN ") => {
                tokio::time::sleep(Duration::from_millis(15)).await;
            }
            other => return Ok(other),
        }
    }
    Err("read retry exhausted".into())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn srv_clu_03_online_slot_migration_under_concurrent_writes_and_restart() {
    let mut specs = make_3node_specs(4);
    for s in &mut specs {
        s.cfg.cluster.auto_balance_leaders = true;
    }
    let mut nodes = start_cluster(&specs).await;
    let addrs: Vec<SocketAddr> = nodes.iter().map(AiKvServer::local_addr).collect();
    let (slot, src_gid, dst_gid) = wait_balanced_leaders(&nodes).await;

    // 构造落在目标槽 S 的测试键与邻槽隔离键
    let tag_key = (0..10_000)
        .map(|i| format!("{{mig_{i}}}:base"))
        .find(|k| key_slot(k.as_bytes()) == slot)
        .expect("find key in slot");
    let prefix = tag_key.split(':').next().expect("prefix").to_string();
    let other_key = format!("{{other_{}}}:keep", slot + 1);
    let other_slot = key_slot(other_key.as_bytes());
    assert_ne!(other_slot, slot);

    let big_val = "B".repeat(6144);
    let src_idx = find_slot_leader_idx(&nodes, slot);
    let mut sc = RespClient::connect(nodes[src_idx].local_addr()).await;
    assert_eq!(
        sc.cmd(&[
            b"SET",
            format!("{prefix}:big").as_bytes(),
            big_val.as_bytes()
        ])
        .await,
        RespValue::SimpleString("OK".into())
    );
    assert_eq!(
        sc.cmd(&[b"HSET", format!("{prefix}:h").as_bytes(), b"f1", b"v1"])
            .await,
        RespValue::Integer(1)
    );
    assert_eq!(
        sc.cmd(&[b"ZADD", format!("{prefix}:z").as_bytes(), b"9.5", b"m1"])
            .await,
        RespValue::Integer(1)
    );
    assert_eq!(
        sc.cmd(&[
            b"EVAL",
            b"return redis.call('SET', KEYS[1], ARGV[1])",
            b"1",
            format!("{prefix}:lua").as_bytes(),
            b"luav"
        ])
        .await,
        RespValue::SimpleString("OK".into())
    );
    drop(sc);
    write_with_cluster_retry(&addrs, other_key.as_bytes(), b"isolated")
        .await
        .expect("write other");

    // 并发持续写入槽 S, 同时通过 RESP 发起 CLUSTER MIGRATE
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stop_w = std::sync::Arc::clone(&stop);
    let addrs_w = addrs.clone();
    let pfx_w = prefix.clone();
    let writer = tokio::spawn(async move {
        let mut confirmed = Vec::new();
        let mut seq = 0u64;
        while !stop_w.load(std::sync::atomic::Ordering::Relaxed) && seq < 40 {
            let k = format!("{pfx_w}:seq:{seq}");
            let v = format!("val_{seq}");
            write_with_cluster_retry(&addrs_w, k.as_bytes(), v.as_bytes())
                .await
                .expect("concurrent write");
            confirmed.push((k, v));
            seq += 1;
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        confirmed
    });

    tokio::time::sleep(Duration::from_millis(20)).await;
    let mut adm = RespClient::connect(addrs[0]).await;
    assert_eq!(
        adm.cmd(&[
            b"CLUSTER",
            b"MIGRATE",
            slot.to_string().as_bytes(),
            dst_gid.to_string().as_bytes(),
        ])
        .await,
        RespValue::SimpleString("OK".into())
    );
    assert!(matches!(
        adm.cmd(&[b"CLUSTER", b"MIGRATION", b"STATUS"]).await,
        RespValue::BulkString(Some(ref b)) if String::from_utf8_lossy(b).contains("migration_completed:1")
    ));
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    let confirmed = writer.await.expect("writer join");
    assert!(!confirmed.is_empty());

    // 校验新 Leader, 旧 Leader MOVED, 全量已确认并发写零丢失与多类型数据完整
    let new_idx = find_slot_leader_idx(&nodes, slot);
    assert_ne!(
        nodes[new_idx]
            .cluster_node()
            .expect("cn")
            .route_snapshot()
            .slot_entry(slot)
            .expect("s")
            .group_id,
        src_gid
    );
    if new_idx != src_idx {
        let mut old_c = RespClient::connect(nodes[src_idx].local_addr()).await;
        assert!(matches!(
            old_c.cmd(&[b"GET", format!("{prefix}:big").as_bytes()]).await,
            RespValue::Error(ref msg) if msg.starts_with(&format!("MOVED {slot} "))
        ));
    }
    let mut nc = RespClient::connect(nodes[new_idx].local_addr()).await;
    assert_eq!(
        nc.cmd(&[b"GET", format!("{prefix}:big").as_bytes()]).await,
        RespValue::BulkString(Some(Bytes::from(big_val)))
    );
    assert_eq!(
        nc.cmd(&[b"HGET", format!("{prefix}:h").as_bytes(), b"f1"])
            .await,
        RespValue::BulkString(Some(Bytes::from_static(b"v1")))
    );
    assert_eq!(
        nc.cmd(&[b"GET", format!("{prefix}:lua").as_bytes()]).await,
        RespValue::BulkString(Some(Bytes::from_static(b"luav")))
    );
    for (k, v) in &confirmed {
        assert_eq!(
            read_with_cluster_retry(&addrs, k.as_bytes())
                .await
                .expect("read confirmed"),
            RespValue::BulkString(Some(Bytes::from(v.clone())))
        );
    }
    drop(nc);

    // 验证 CLUSTER SETSLOT IMPORTING + ASKING -> STABLE
    let s2 = (slot + 1) % crate::common::SLOT_COUNT;
    let s2_key = (0..10_000)
        .map(|i| format!("{{s2_obj_{i}}}:k"))
        .find(|k| key_slot(k.as_bytes()) == s2)
        .expect("find key in s2");
    let s2_leader = find_slot_leader_idx(&nodes, s2);
    let mut s2c = RespClient::connect(nodes[s2_leader].local_addr()).await;
    assert_eq!(
        s2c.cmd(&[b"SET", s2_key.as_bytes(), b"v_s2"]).await,
        RespValue::SimpleString("OK".into())
    );
    let s2_gid = nodes[0]
        .cluster_node()
        .expect("cn")
        .route_snapshot()
        .slot_entry(s2)
        .expect("s2")
        .group_id;
    let s2_src = if s2_gid == 1 { 2 } else { 1 };
    assert_eq!(
        adm.cmd(&[
            b"CLUSTER",
            b"SETSLOT",
            s2.to_string().as_bytes(),
            b"IMPORTING",
            s2_src.to_string().as_bytes(),
        ])
        .await,
        RespValue::SimpleString("OK".into())
    );
    wait_slot_state(&nodes[s2_leader], s2, |st| {
        matches!(st, crate::cluster::SlotState::Importing { .. })
    })
    .await;
    assert!(matches!(
        s2c.cmd(&[b"OBJECT", b"ENCODING", s2_key.as_bytes()]).await,
        RespValue::Error(_)
    ));
    assert_eq!(
        s2c.cmd(&[b"ASKING"]).await,
        RespValue::SimpleString("OK".into())
    );
    assert_eq!(
        s2c.cmd(&[b"OBJECT", b"ENCODING", s2_key.as_bytes()]).await,
        RespValue::BulkString(Some(Bytes::from_static(b"String")))
    );
    assert!(matches!(
        s2c.cmd(&[b"OBJECT", b"ENCODING", s2_key.as_bytes()]).await,
        RespValue::Error(_)
    ));
    let s2_leader_nid = nodes[s2_leader].cluster_node().expect("cn").node_id();
    let s2_dst = nodes[0]
        .cluster_node()
        .expect("cn")
        .route_snapshot()
        .groups
        .iter()
        .find(|&(gid, g)| *gid != s2_gid && g.leader != Some(s2_leader_nid))
        .map(|(&gid, _)| gid)
        .expect("find remote target group");
    assert_eq!(
        adm.cmd(&[
            b"CLUSTER",
            b"SETSLOT",
            s2.to_string().as_bytes(),
            b"MIGRATING",
            s2_dst.to_string().as_bytes(),
        ])
        .await,
        RespValue::SimpleString("OK".into())
    );
    wait_slot_state(&nodes[s2_leader], s2, |st| {
        matches!(st, crate::cluster::SlotState::Migrating { .. })
    })
    .await;
    assert_eq!(
        s2c.cmd(&[b"ASKING"]).await,
        RespValue::SimpleString("OK".into())
    );
    assert!(matches!(
        s2c.cmd(&[b"GET", s2_key.as_bytes()]).await,
        RespValue::Error(ref msg) if msg.starts_with(&format!("ASK {s2} "))
    ));
    assert!(nodes[s2_leader].metrics().snapshot().redirect_ask > 0);
    assert_eq!(
        adm.cmd(&[b"CLUSTER", b"SETSLOT", s2.to_string().as_bytes(), b"STABLE"])
            .await,
        RespValue::SimpleString("OK".into())
    );
    drop(s2c);
    drop(adm);

    // 重启节点后槽归属与数据完整保留
    let restarted = nodes.remove(0);
    restarted.shutdown().await.expect("shutdown node0");
    let restarted = AiKvServer::start(specs[0].cfg.clone())
        .await
        .expect("restart node0");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        if restarted
            .cluster_node()
            .expect("cn")
            .route_snapshot()
            .slot_entry(slot)
            .is_some_and(|e| e.group_id == dst_gid)
        {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "restarted route sync"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    restarted.shutdown().await.expect("shutdown restarted");
    for s in nodes {
        s.shutdown().await.expect("shutdown");
    }
}

#[tokio::test]
async fn srv_clu_04_inline_hotpath_and_blocking_offload() {
    let specs = make_3node_specs(2);
    let mut nodes = Vec::with_capacity(3);
    for s in &specs {
        nodes.push(AiKvServer::start(s.cfg.clone()).await.expect("start"));
    }
    wait_cluster_ready(&nodes).await;

    let mut client = RespClient::connect(nodes[0].local_addr()).await;
    let key = b"{hotpath_s5}:k1";
    let slot = crate::common::key_slot(key);
    let gid = nodes[0]
        .cluster_node()
        .unwrap()
        .route_snapshot()
        .slot_entry(slot)
        .unwrap()
        .group_id;
    let leader_idx = nodes
        .iter()
        .position(|n| {
            n.cluster_node()
                .unwrap()
                .resolved_group_leader(&n.cluster_node().unwrap().route_snapshot(), gid)
                == Some(n.cluster_node().unwrap().node_id())
        })
        .expect("leader idx");
    let mut leader_cli = RespClient::connect(nodes[leader_idx].local_addr()).await;
    assert_eq!(
        leader_cli
            .cmd(&[b"SET" as &[u8], key.as_slice(), b"inline_ok"])
            .await,
        RespValue::SimpleString("OK".into())
    );
    assert_eq!(
        leader_cli.cmd(&[b"GET" as &[u8], key.as_slice()]).await,
        RespValue::BulkString(Some(Bytes::from_static(b"inline_ok")))
    );
    assert!(matches!(
        leader_cli.cmd(&[b"SCAN" as &[u8], b"0"]).await,
        RespValue::Array(Some(_))
    ));
    assert!(matches!(
        client.cmd(&[b"CLUSTER" as &[u8], b"SLOTS"]).await,
        RespValue::Array(Some(_))
    ));
    assert!(matches!(
        client.cmd(&[b"CLUSTER" as &[u8], b"NODES"]).await,
        RespValue::BulkString(Some(_))
    ));
    assert!(matches!(
        client
            .cmd(&[
                b"CLUSTER" as &[u8],
                b"ADDNODE",
                b"0",
                b"127.0.0.1:1",
                b"127.0.0.1:2"
            ])
            .await,
        RespValue::Error(_)
    ));
    assert!(matches!(
        client.cmd(&[b"CLUSTER" as &[u8], b"DELNODE", b"99"]).await,
        RespValue::Error(_)
    ));

    drop(leader_cli);
    drop(client);
    for s in nodes {
        s.shutdown().await.expect("shutdown");
    }
}
