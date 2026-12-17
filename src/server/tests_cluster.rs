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

pub(super) struct RespClient {
    stream: TcpStream,
    parser: RespParser,
}

impl RespClient {
    pub(super) async fn connect(addr: SocketAddr) -> Self {
        let stream = TcpStream::connect(addr).await.expect("connect");
        Self {
            stream,
            parser: RespParser::new(ParseLimits::default()),
        }
    }

    pub(super) async fn cmd(&mut self, args: &[&[u8]]) -> RespValue {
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

pub(super) struct NodeSpec {
    node_id: u16,
    _dir: TempDir,
    pub(super) cfg: AiKvConfig,
}

pub(super) fn make_3node_specs(group_count: u16) -> Vec<NodeSpec> {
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

pub(super) async fn start_cluster(specs: &[NodeSpec]) -> Vec<AiKvServer> {
    let mut out = Vec::with_capacity(specs.len());
    for s in specs {
        out.push(AiKvServer::start(s.cfg.clone()).await.expect("start node"));
    }
    wait_cluster_ready(&out).await;
    out
}

pub(super) async fn wait_cluster_ready(nodes: &[AiKvServer]) {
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

pub(super) fn find_slot_leader_idx(nodes: &[AiKvServer], slot: u16) -> usize {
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
        "raft_log_wal_bytes:",
        "raft_log_wal_files:",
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn srv_clu_04_six_node_bootstrap_enforces_rf3_and_meta_voter_cap() {
    let mut peers = Vec::new();
    let mut dirs = Vec::new();
    for nid in 1..=6u16 {
        peers.push(ClusterPeerConfig {
            node_id: nid,
            client_addr: alloc_addr(),
            raft_addr: alloc_addr(),
        });
        dirs.push(TempDir::new().expect("tempdir"));
    }
    let specs: Vec<NodeSpec> = peers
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
            cfg.cluster.data_group_count = 6;
            cfg.cluster.replication_factor = 3;
            cfg.cluster.meta_voter_cap = 3;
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
        .collect();

    let nodes = start_cluster(&specs).await;

    let cn0 = nodes[0].cluster_node().expect("cluster");
    assert_eq!(cn0.meta_voter_ids().len(), 3);
    assert_eq!(cn0.meta_learner_ids().len(), 3);

    let snap = cn0.route_snapshot();
    assert_eq!(snap.groups.len(), 6);
    assert!(snap.groups.values().all(|g| g.members.len() == 3));
    for srv in &nodes {
        let cn = srv.cluster_node().expect("cluster");
        // MetaRaft + 恰好 3 个 DataGroup = 4 个本地挂载组
        assert_eq!(cn.mounted_group_ids().len(), 4);
    }

    // 覆盖全部分组 (含 node 1 未承载的组), 验证写入与 HMGET 可跨路由正常读写
    for idx in 0..6u16 {
        let range = snap.group_slot_ranges(crate::cluster::data_group_id(idx))[0].0;
        let mut key_str = String::new();
        for n in 0..50_000u32 {
            let cand = format!("{{rf3_{idx}_{n}}}:k");
            if key_slot(cand.as_bytes()) == range {
                key_str = cand;
                break;
            }
        }
        assert!(!key_str.is_empty());
        let l_idx = find_slot_leader_idx(&nodes, range);
        let mut lc = RespClient::connect(nodes[l_idx].local_addr()).await;
        assert_eq!(
            lc.cmd(&[b"HSET", key_str.as_bytes(), b"f1", b"v1", b"f2", b"v2"])
                .await,
            RespValue::Integer(2)
        );
        assert_eq!(
            lc.cmd(&[b"HMGET", key_str.as_bytes(), b"f1", b"f2"]).await,
            RespValue::Array(Some(vec![
                RespValue::BulkString(Some(Bytes::from_static(b"v1"))),
                RespValue::BulkString(Some(Bytes::from_static(b"v2"))),
            ]))
        );
    }

    for s in nodes {
        s.shutdown().await.expect("shutdown");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn srv_clu_05_cluster_pipeline_and_hot_key_coalescer_linearizability() {
    let specs = make_3node_specs(4);
    let nodes = start_cluster(&specs).await;

    let hot_key = b"{hot_p2}:k";
    let slot = key_slot(hot_key);
    let l_idx = find_slot_leader_idx(&nodes, slot);
    let f_idx = (l_idx + 1) % nodes.len();
    let leader_addr = nodes[l_idx].local_addr();

    // 1. P=16 混合读写流水线 + 错型隔离 + 跨槽/非Leader精准报错
    {
        let mut lc = RespClient::connect(leader_addr).await;
        let mut frames: Vec<RespValue> = Vec::new();
        for i in 0..16 {
            let arg = format!("v{i}");
            frames.push(RespValue::Array(Some(vec![
                RespValue::BulkString(Some(Bytes::from_static(b"HSET"))),
                RespValue::BulkString(Some(Bytes::from_static(hot_key))),
                RespValue::BulkString(Some(Bytes::from(format!("f{i}")))),
                RespValue::BulkString(Some(Bytes::from(arg))),
            ])));
        }
        // 紧跟一条同键读取与一条错误命令 (INCR Hash 应报错而不污染前序 HSET)
        frames.push(RespValue::Array(Some(vec![
            RespValue::BulkString(Some(Bytes::from_static(b"HGET"))),
            RespValue::BulkString(Some(Bytes::from_static(hot_key))),
            RespValue::BulkString(Some(Bytes::from_static(b"f15"))),
        ])));
        frames.push(RespValue::Array(Some(vec![
            RespValue::BulkString(Some(Bytes::from_static(b"INCR"))),
            RespValue::BulkString(Some(Bytes::from_static(hot_key))),
        ])));
        frames.push(RespValue::Array(Some(vec![
            RespValue::BulkString(Some(Bytes::from_static(b"MSET"))),
            RespValue::BulkString(Some(Bytes::from_static(hot_key))),
            RespValue::BulkString(Some(Bytes::from_static(b"1"))),
            RespValue::BulkString(Some(Bytes::from_static(b"{other_slot_p2}:k"))),
            RespValue::BulkString(Some(Bytes::from_static(b"2"))),
        ])));

        let mut wire = Vec::new();
        for f in &frames {
            wire.extend_from_slice(&encode_bytes(f, ProtocolVersion::Resp2));
        }
        lc.stream.write_all(&wire).await.expect("write pipeline");
        for _ in 0..16 {
            assert_eq!(lc.read_reply().await, RespValue::Integer(1));
        }
        assert_eq!(
            lc.read_reply().await,
            RespValue::BulkString(Some(Bytes::from_static(b"v15")))
        );
        assert!(matches!(lc.read_reply().await, RespValue::Error(_)));
        assert!(matches!(
            lc.read_reply().await,
            RespValue::Error(ref msg) if msg.contains("CROSSSLOT")
        ));
    }

    // 2. 32 并发任务同时对同一热键执行 HINCRBY 与 ATOM.EXEC, 验证零丢失严格线性一致
    let cnt_key = b"{hot_p2}:cnt";
    let atom_key = b"{hot_p2}:atom";
    let atom_payload = format!(
        r#"[["INCR","{}"],["HSET","{}","last","ok"]]"#,
        std::str::from_utf8(atom_key).expect("utf8"),
        std::str::from_utf8(hot_key).expect("utf8"),
    );
    let mut tasks = Vec::new();
    for t in 0..32usize {
        let ap = atom_payload.clone();
        tasks.push(tokio::spawn(async move {
            let mut c = RespClient::connect(leader_addr).await;
            for _ in 0..10 {
                if t % 2 == 0 {
                    assert!(matches!(
                        c.cmd(&[b"HINCRBY", cnt_key, b"c", b"1"]).await,
                        RespValue::Integer(v) if v > 0
                    ));
                } else {
                    assert!(matches!(
                        c.cmd(&[b"ATOM.EXEC", ap.as_bytes()]).await,
                        RespValue::Array(Some(ref arr)) if arr.len() == 2
                    ));
                }
            }
        }));
    }
    for t in tasks {
        t.await.expect("join hot task");
    }

    let mut lc = RespClient::connect(leader_addr).await;
    assert_eq!(
        lc.cmd(&[b"HGET", cnt_key, b"c"]).await,
        RespValue::BulkString(Some(Bytes::from_static(b"160")))
    );
    assert_eq!(
        lc.cmd(&[b"GET", atom_key]).await,
        RespValue::BulkString(Some(Bytes::from_static(b"160")))
    );

    // 3. Follower 上发写请求仍精确返回 MOVED
    let mut fc = RespClient::connect(nodes[f_idx].local_addr()).await;
    assert!(matches!(
        fc.cmd(&[b"SET", cnt_key, b"x"]).await,
        RespValue::Error(ref msg) if msg.starts_with(&format!("MOVED {slot} "))
    ));

    for s in nodes {
        s.shutdown().await.expect("shutdown");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn srv_clu_06_cross_group_pipeline_parallel_execution_and_order() {
    let specs = make_3node_specs(4);
    let nodes = start_cluster(&specs).await;
    let snap = nodes[0].cluster_node().expect("cluster").route_snapshot();

    // 按鸽巢原理 4 个 DataGroup 在 3 个节点上至少有 2 个共享同一主节点
    let mut leader_keys: Vec<(usize, u16, String)> = Vec::new();
    for idx in 0..4u16 {
        let gid = crate::cluster::data_group_id(idx);
        let mut found: Option<(u16, String)> = None;
        for n in 0..10_000u32 {
            let cand = format!("{{pipe_g{idx}_{n}}}:k");
            let s = key_slot(cand.as_bytes());
            if snap.slot_entry(s).is_some_and(|e| e.group_id == gid) {
                found = Some((s, cand));
                break;
            }
        }
        let (target_slot, key_str) = found.expect("slot key for group");
        let l_idx = find_slot_leader_idx(&nodes, target_slot);
        leader_keys.push((l_idx, target_slot, key_str));
    }

    let mut pair: Option<(usize, String, String)> = None;
    'outer: for (i, a) in leader_keys.iter().enumerate() {
        for b in &leader_keys[i + 1..] {
            if a.0 == b.0 {
                pair = Some((a.0, a.2.clone(), b.2.clone()));
                break 'outer;
            }
        }
    }
    let (leader_idx, key_a, key_b) = pair.expect("pigeonhole two groups share a leader");
    let mut client = RespClient::connect(nodes[leader_idx].local_addr()).await;

    let frames = vec![
        RespValue::Array(Some(vec![
            RespValue::BulkString(Some(Bytes::from_static(b"SET"))),
            RespValue::BulkString(Some(Bytes::from(key_a.clone()))),
            RespValue::BulkString(Some(Bytes::from_static(b"va1"))),
        ])),
        RespValue::Array(Some(vec![
            RespValue::BulkString(Some(Bytes::from_static(b"SET"))),
            RespValue::BulkString(Some(Bytes::from(key_b.clone()))),
            RespValue::BulkString(Some(Bytes::from_static(b"vb1"))),
        ])),
        RespValue::Array(Some(vec![
            RespValue::BulkString(Some(Bytes::from_static(b"GET"))),
            RespValue::BulkString(Some(Bytes::from(key_a.clone()))),
        ])),
        RespValue::Array(Some(vec![
            RespValue::BulkString(Some(Bytes::from_static(b"GET"))),
            RespValue::BulkString(Some(Bytes::from(key_b.clone()))),
        ])),
        RespValue::Array(Some(vec![
            RespValue::BulkString(Some(Bytes::from_static(b"SET"))),
            RespValue::BulkString(Some(Bytes::from(key_a.clone()))),
            RespValue::BulkString(Some(Bytes::from_static(b"va2"))),
        ])),
        RespValue::Array(Some(vec![
            RespValue::BulkString(Some(Bytes::from_static(b"SET"))),
            RespValue::BulkString(Some(Bytes::from(key_b.clone()))),
            RespValue::BulkString(Some(Bytes::from_static(b"vb2"))),
        ])),
        RespValue::Array(Some(vec![
            RespValue::BulkString(Some(Bytes::from_static(b"GET"))),
            RespValue::BulkString(Some(Bytes::from(key_a.clone()))),
        ])),
        RespValue::Array(Some(vec![
            RespValue::BulkString(Some(Bytes::from_static(b"MGET"))),
            RespValue::BulkString(Some(Bytes::from(key_b.clone()))),
            RespValue::BulkString(Some(Bytes::from(format!("{key_b}:missing")))),
        ])),
    ];
    let mut wire = Vec::new();
    for f in &frames {
        wire.extend_from_slice(&encode_bytes(f, ProtocolVersion::Resp2));
    }
    client
        .stream
        .write_all(&wire)
        .await
        .expect("write cross-group pipeline");

    assert_eq!(
        client.read_reply().await,
        RespValue::SimpleString("OK".into())
    );
    assert_eq!(
        client.read_reply().await,
        RespValue::SimpleString("OK".into())
    );
    assert_eq!(
        client.read_reply().await,
        RespValue::BulkString(Some(Bytes::from_static(b"va1")))
    );
    assert_eq!(
        client.read_reply().await,
        RespValue::BulkString(Some(Bytes::from_static(b"vb1")))
    );
    assert_eq!(
        client.read_reply().await,
        RespValue::SimpleString("OK".into())
    );
    assert_eq!(
        client.read_reply().await,
        RespValue::SimpleString("OK".into())
    );
    assert_eq!(
        client.read_reply().await,
        RespValue::BulkString(Some(Bytes::from_static(b"va2")))
    );
    assert_eq!(
        client.read_reply().await,
        RespValue::Array(Some(vec![
            RespValue::BulkString(Some(Bytes::from_static(b"vb2"))),
            RespValue::BulkString(None),
        ]))
    );

    for s in nodes {
        s.shutdown().await.expect("shutdown");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn srv_clu_07_pipelined_evalsha_batch_and_error_isolation() {
    let specs = make_3node_specs(4);
    let nodes = start_cluster(&specs).await;
    let snap = nodes[0].cluster_node().expect("cluster").route_snapshot();

    let mut leader_keys: Vec<(usize, u16, String)> = Vec::new();
    for idx in 0..4u16 {
        let gid = crate::cluster::data_group_id(idx);
        let mut found: Option<(u16, String)> = None;
        for n in 0..10_000u32 {
            let cand = format!("{{lpipe_g{idx}_{n}}}:k");
            let s = key_slot(cand.as_bytes());
            if snap.slot_entry(s).is_some_and(|e| e.group_id == gid) {
                found = Some((s, cand));
                break;
            }
        }
        let (target_slot, key_str) = found.expect("slot key for group");
        let l_idx = find_slot_leader_idx(&nodes, target_slot);
        leader_keys.push((l_idx, target_slot, key_str));
    }

    let mut pair: Option<(usize, u16, String, u16, String)> = None;
    'outer: for (i, a) in leader_keys.iter().enumerate() {
        for b in &leader_keys[i + 1..] {
            if a.0 == b.0 {
                pair = Some((a.0, a.1, a.2.clone(), b.1, b.2.clone()));
                break 'outer;
            }
        }
    }
    let (leader_idx, _slot_a, key_a, slot_b, key_b) =
        pair.expect("pigeonhole two groups share a leader");
    let mut client = RespClient::connect(nodes[leader_idx].local_addr()).await;

    let RespValue::BulkString(Some(sha_incr)) = client
        .cmd(&[b"SCRIPT", b"LOAD", b"return redis.call('INCR', KEYS[1])"])
        .await
    else {
        panic!("expected sha_incr");
    };
    let RespValue::BulkString(Some(sha_fail)) = client
        .cmd(&[
            b"SCRIPT",
            b"LOAD",
            b"redis.call('SET', KEYS[1], 'bad'); error('boom')",
        ])
        .await
    else {
        panic!("expected sha_fail");
    };
    let RespValue::BulkString(Some(sha_ro)) = client
        .cmd(&[b"SCRIPT", b"LOAD", b"return redis.call('GET', KEYS[1])"])
        .await
    else {
        panic!("expected sha_ro");
    };

    let frames = vec![
        RespValue::Array(Some(vec![
            RespValue::BulkString(Some(Bytes::from_static(b"EVALSHA"))),
            RespValue::BulkString(Some(sha_incr.clone())),
            RespValue::BulkString(Some(Bytes::from_static(b"1"))),
            RespValue::BulkString(Some(Bytes::from(key_a.clone()))),
        ])),
        RespValue::Array(Some(vec![
            RespValue::BulkString(Some(Bytes::from_static(b"EVALSHA"))),
            RespValue::BulkString(Some(sha_incr.clone())),
            RespValue::BulkString(Some(Bytes::from_static(b"1"))),
            RespValue::BulkString(Some(Bytes::from(key_b.clone()))),
        ])),
        RespValue::Array(Some(vec![
            RespValue::BulkString(Some(Bytes::from_static(b"EVALSHA"))),
            RespValue::BulkString(Some(sha_fail)),
            RespValue::BulkString(Some(Bytes::from_static(b"1"))),
            RespValue::BulkString(Some(Bytes::from(key_a.clone()))),
        ])),
        RespValue::Array(Some(vec![
            RespValue::BulkString(Some(Bytes::from_static(b"EVAL"))),
            RespValue::BulkString(Some(Bytes::from_static(b"return 0"))),
            RespValue::BulkString(Some(Bytes::from_static(b"2"))),
            RespValue::BulkString(Some(Bytes::from(key_a.clone()))),
            RespValue::BulkString(Some(Bytes::from(key_b.clone()))),
        ])),
        RespValue::Array(Some(vec![
            RespValue::BulkString(Some(Bytes::from_static(b"EVALSHA"))),
            RespValue::BulkString(Some(sha_incr)),
            RespValue::BulkString(Some(Bytes::from_static(b"1"))),
            RespValue::BulkString(Some(Bytes::from(key_a.clone()))),
        ])),
        RespValue::Array(Some(vec![
            RespValue::BulkString(Some(Bytes::from_static(b"EVALSHA_RO"))),
            RespValue::BulkString(Some(sha_ro)),
            RespValue::BulkString(Some(Bytes::from_static(b"1"))),
            RespValue::BulkString(Some(Bytes::from(key_b.clone()))),
        ])),
    ];
    let mut wire = Vec::new();
    for f in &frames {
        wire.extend_from_slice(&encode_bytes(f, ProtocolVersion::Resp2));
    }
    client
        .stream
        .write_all(&wire)
        .await
        .expect("write lua cluster pipeline");

    assert_eq!(client.read_reply().await, RespValue::Integer(1));
    assert_eq!(client.read_reply().await, RespValue::Integer(1));
    assert!(matches!(client.read_reply().await, RespValue::Error(_)));
    assert!(matches!(
        client.read_reply().await,
        RespValue::Error(ref msg) if msg.starts_with("CROSSSLOT ")
    ));
    assert_eq!(client.read_reply().await, RespValue::Integer(2));
    assert_eq!(
        client.read_reply().await,
        RespValue::BulkString(Some(Bytes::from_static(b"1")))
    );

    assert_eq!(
        client.cmd(&[b"GET", key_a.as_bytes()]).await,
        RespValue::BulkString(Some(Bytes::from_static(b"2")))
    );

    let f_idx = (0..nodes.len())
        .find(|&i| i != find_slot_leader_idx(&nodes, slot_b))
        .expect("follower");
    let mut fc = RespClient::connect(nodes[f_idx].local_addr()).await;
    assert_eq!(
        fc.cmd(&[b"READONLY"]).await,
        RespValue::SimpleString("OK".into())
    );
    let mut replicated = false;
    for _ in 0..40 {
        if fc.cmd(&[b"GET", key_b.as_bytes()]).await
            == RespValue::BulkString(Some(Bytes::from_static(b"1")))
        {
            replicated = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(replicated, "follower replicated pipelined lua commit");

    for s in nodes {
        s.shutdown().await.expect("shutdown");
    }
}
