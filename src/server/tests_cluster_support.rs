//! `server` 集群测试共用节点启动与 RESP 客户端辅助.

use std::net::{SocketAddr, TcpListener as StdTcpListener};
use std::time::Duration;

use bytes::Bytes;
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

use crate::common::{AiKvConfig, ClusterPeerConfig, ScriptKeyValidation};
use crate::protocol::{ParseLimits, ProtocolVersion, RespParser, RespValue, encode_bytes};
use crate::server::AiKvServer;

pub(super) fn alloc_addr() -> String {
    let l = StdTcpListener::bind("127.0.0.1:0").expect("bind ephemeral");
    l.local_addr().expect("local_addr").to_string()
}

pub(super) struct RespClient {
    pub(super) stream: TcpStream,
    pub(super) parser: RespParser,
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

    pub(super) async fn read_reply(&mut self) -> RespValue {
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
    pub(super) node_id: u16,
    pub(super) _dir: TempDir,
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

pub(super) fn make_3node_specs_with_validation(
    group_count: u16,
    validation: ScriptKeyValidation,
) -> Vec<NodeSpec> {
    let mut specs = make_3node_specs(group_count);
    for spec in &mut specs {
        spec.cfg.script.key_validation = validation;
    }
    specs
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
