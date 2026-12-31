//! `server` 组件端到端 TCP 白盒集成测试.

use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use tempfile::tempdir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

use super::*;
use crate::common::AiKvConfig;
use crate::protocol::{ParseLimits, ProtocolVersion, RespParser, RespValue, encode_bytes};

async fn start_test_server(dir: &std::path::Path, requirepass: Option<&str>) -> AiKvServer {
    let mut cfg = AiKvConfig::for_testing();
    cfg.server.bind = "127.0.0.1:0".into();
    cfg.server.storage_worker_threads = 2;
    cfg.server.script_worker_threads = 2;
    cfg.server.requirepass = requirepass.map(str::to_string);
    cfg.storage.data_dir = dir.to_string_lossy().into_owned();
    AiKvServer::start(cfg).await.expect("start test server")
}

struct TestRespClient {
    stream: TcpStream,
    parser: RespParser,
}

impl TestRespClient {
    async fn connect(addr: std::net::SocketAddr) -> Self {
        let stream = TcpStream::connect(addr).await.expect("connect");
        Self {
            stream,
            parser: RespParser::new(ParseLimits::default()),
        }
    }

    async fn send_cmd(&mut self, args: &[&[u8]]) -> RespValue {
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
            let n = tokio::time::timeout(Duration::from_secs(3), self.stream.read(&mut buf))
                .await
                .expect("read timeout")
                .expect("read io");
            assert!(n > 0, "unexpected EOF");
            self.parser.feed(&buf[..n]).expect("feed");
        }
    }
}

#[test]
fn srv_worker_01_resolve_threads_matrix_and_explicit_override() {
    for &(cpus, expected) in &[(1, 2), (2, 2), (4, 4), (8, 8), (16, 8)] {
        assert_eq!(
            resolve_worker_threads_for_cpus(0, false, cpus),
            expected,
            "standalone cpus={cpus}"
        );
    }
    for &(cpus, expected) in &[(1, 1), (2, 1), (4, 2), (8, 4), (16, 8), (32, 8)] {
        assert_eq!(
            resolve_worker_threads_for_cpus(0, true, cpus),
            expected,
            "cluster cpus={cpus}"
        );
    }
    assert_eq!(resolve_worker_threads_for_cpus(3, false, 8), 3);
    assert_eq!(resolve_worker_threads_for_cpus(5, true, 2), 5);

    let cpus = std::thread::available_parallelism().map_or(2, |n| n.get());
    assert_eq!(resolve_worker_threads(0, false), cpus.clamp(2, 8));
    assert_eq!(resolve_worker_threads(0, true), (cpus / 2).clamp(1, 8));
    assert_eq!(resolve_cluster_worker_threads(0), (cpus / 2).clamp(1, 8));
}

#[test]
fn srv_worker_02_port_zero_keeps_single_listener_in_both_modes() {
    for cluster_enabled in [false, true] {
        let cfg = crate::common::ServerConfig {
            bind: "127.0.0.1:0".into(),
            worker_threads: 4,
            ..Default::default()
        };
        let (addr, listeners) =
            prepare_worker_listeners(&cfg, cluster_enabled).expect("bind port 0");
        assert_eq!(listeners.len(), 1);
        assert_ne!(addr.port(), 0);
    }
}

#[tokio::test]
async fn srv_net_01_resp2_resp3_pipeline_and_large_1_5mib_payload() {
    let dir = tempdir().expect("tmp");
    let srv = start_test_server(dir.path(), None).await;
    let mut cli = TestRespClient::connect(srv.local_addr()).await;

    // HELLO 3 切换 RESP3
    let hello = cli.send_cmd(&[b"HELLO", b"3"]).await;
    assert!(matches!(hello, RespValue::Map(_)));
    assert!(
        cli.send_cmd(&[b"HELLO", b"2"])
            .await
            .into_command_args()
            .is_err()
    );

    // 单包流水线多命令
    let mut batch = Vec::new();
    for i in 0..5 {
        let f = RespValue::Array(Some(vec![
            RespValue::BulkString(Some(Bytes::from_static(b"SET"))),
            RespValue::BulkString(Some(Bytes::from(format!("pk{i}")))),
            RespValue::BulkString(Some(Bytes::from(format!("pv{i}")))),
        ]));
        batch.extend_from_slice(&encode_bytes(&f, ProtocolVersion::Resp2));
    }
    cli.stream.write_all(&batch).await.expect("pipeline write");
    for _ in 0..5 {
        assert_eq!(cli.read_reply().await, RespValue::SimpleString("OK".into()));
    }

    // 1.5 MiB 大包读写
    let big = vec![b'Z'; 1_572_864];
    assert_eq!(
        cli.send_cmd(&[b"SET", b"big_k", &big]).await,
        RespValue::SimpleString("OK".into())
    );
    assert_eq!(
        cli.send_cmd(&[b"GET", b"big_k"]).await,
        RespValue::BulkString(Some(Bytes::from(big)))
    );

    srv.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn srv_lock_01_concurrent_counters_abba_and_script_slot_mutex() {
    let dir = tempdir().expect("tmp");
    let srv = Arc::new(start_test_server(dir.path(), None).await);
    let addr = srv.local_addr();

    let mut tasks = Vec::new();
    for t in 0..8usize {
        tasks.push(tokio::spawn(async move {
            let mut c = TestRespClient::connect(addr).await;
            for r in 0..10usize {
                c.send_cmd(&[b"INCR", b"{c}:cnt"]).await;
                let m = if (t + r).is_multiple_of(2) {
                    c.send_cmd(&[b"MSET", b"{c}:a", b"1", b"{c}:b", b"2"]).await
                } else {
                    c.send_cmd(&[b"MSET", b"{c}:b", b"2", b"{c}:a", b"1"]).await
                };
                assert_eq!(m, RespValue::SimpleString("OK".into()));
            }
        }));
    }
    for t in tasks {
        t.await.expect("worker");
    }

    let mut check = TestRespClient::connect(addr).await;
    assert_eq!(
        check.send_cmd(&[b"GET", b"{c}:cnt"]).await,
        RespValue::BulkString(Some(Bytes::from_static(b"80")))
    );
    assert_eq!(
        check
            .send_cmd(&[
                b"EVAL_RO",
                b"return redis.call('GET', KEYS[1])",
                b"1",
                b"{c}:cnt"
            ])
            .await,
        RespValue::BulkString(Some(Bytes::from_static(b"80")))
    );

    let srv = Arc::try_unwrap(srv).ok().expect("unique arc");
    srv.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn srv_auth_01_auth_select_admin_and_cluster_disabled() {
    let dir = tempdir().expect("tmp");
    let srv = start_test_server(dir.path(), Some("s3cr3t")).await;
    let mut cli = TestRespClient::connect(srv.local_addr()).await;

    assert!(matches!(
        cli.send_cmd(&[b"PING"]).await,
        RespValue::Error(ref m) if m.starts_with("NOAUTH ")
    ));
    assert!(matches!(
        cli.send_cmd(&[b"AUTH", b"wrong"]).await,
        RespValue::Error(ref m) if m.starts_with("WRONGPASS ")
    ));
    assert_eq!(
        cli.send_cmd(&[b"AUTH", b"s3cr3t"]).await,
        RespValue::SimpleString("OK".into())
    );
    assert_eq!(
        cli.send_cmd(&[b"SELECT", b"0"]).await,
        RespValue::SimpleString("OK".into())
    );
    assert!(matches!(
        cli.send_cmd(&[b"SELECT", b"1"]).await,
        RespValue::Error(_)
    ));
    assert_eq!(
        cli.send_cmd(&[b"CLIENT", b"SETINFO", b"LIB-NAME", b"test"])
            .await,
        RespValue::SimpleString("OK".into())
    );
    assert_eq!(
        cli.send_cmd(&[b"CLIENT", b"SETNAME", b"alice"]).await,
        RespValue::SimpleString("OK".into())
    );
    assert_eq!(
        cli.send_cmd(&[b"CLIENT", b"GETNAME"]).await,
        RespValue::BulkString(Some(Bytes::from_static(b"alice")))
    );
    assert!(matches!(
        cli.send_cmd(&[b"CLUSTER", b"INFO"]).await,
        RespValue::Error(ref m) if m.contains("cluster support disabled")
    ));
    assert!(matches!(
        cli.send_cmd(&[b"INFO"]).await,
        RespValue::BulkString(Some(_))
    ));
    assert_eq!(
        cli.send_cmd(&[b"QUIT"]).await,
        RespValue::SimpleString("OK".into())
    );

    srv.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn srv_pubsub_01_realtime_subscribe_publish_and_unsubscribe() {
    let dir = tempdir().expect("tmp");
    let srv = start_test_server(dir.path(), None).await;
    let mut sub = TestRespClient::connect(srv.local_addr()).await;
    let mut pub_cli = TestRespClient::connect(srv.local_addr()).await;

    let ack = sub.send_cmd(&[b"SUBSCRIBE", b"events"]).await;
    assert_eq!(
        ack,
        RespValue::Array(Some(vec![
            RespValue::BulkString(Some(Bytes::from_static(b"subscribe"))),
            RespValue::BulkString(Some(Bytes::from_static(b"events"))),
            RespValue::Integer(1),
        ]))
    );

    let delivered = pub_cli
        .send_cmd(&[b"PUBLISH", b"events", b"hello-world"])
        .await;
    assert_eq!(delivered, RespValue::Integer(1));

    let msg = sub.read_reply().await;
    assert_eq!(
        msg,
        RespValue::Array(Some(vec![
            RespValue::BulkString(Some(Bytes::from_static(b"message"))),
            RespValue::BulkString(Some(Bytes::from_static(b"events"))),
            RespValue::BulkString(Some(Bytes::from_static(b"hello-world"))),
        ]))
    );

    let unsub = sub.send_cmd(&[b"UNSUBSCRIBE", b"events"]).await;
    assert_eq!(
        unsub,
        RespValue::Array(Some(vec![
            RespValue::BulkString(Some(Bytes::from_static(b"unsubscribe"))),
            RespValue::BulkString(Some(Bytes::from_static(b"events"))),
            RespValue::Integer(0),
        ]))
    );
    assert_eq!(
        sub.send_cmd(&[b"PING"]).await,
        RespValue::SimpleString("PONG".into())
    );

    srv.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn srv_life_01_config_loader_and_restart_persistence() {
    let dir = tempdir().expect("tmp");
    let toml_path = dir.path().join("aikv.toml");
    std::fs::write(
        &toml_path,
        format!(
            "[server]\nbind = \"127.0.0.1:0\"\n[storage]\ndata_dir = \"{}\"\n",
            dir.path().join("db").display()
        ),
    )
    .expect("write toml");
    let cfg = load_config_file(&toml_path).expect("load toml");

    let srv1 = AiKvServer::start(cfg.clone()).await.expect("start1");
    assert_eq!(srv1.state(), ServerState::Running);
    let mut c1 = TestRespClient::connect(srv1.local_addr()).await;
    c1.send_cmd(&[b"SET", b"persist_k", b"persist_v"]).await;
    assert_eq!(
        c1.send_cmd(&[b"SAVE"]).await,
        RespValue::SimpleString("OK".into())
    );
    srv1.shutdown().await.expect("shutdown1");

    let srv2 = AiKvServer::start(cfg).await.expect("start2");
    let mut c2 = TestRespClient::connect(srv2.local_addr()).await;
    assert_eq!(
        c2.send_cmd(&[b"GET", b"persist_k"]).await,
        RespValue::BulkString(Some(Bytes::from_static(b"persist_v")))
    );
    srv2.shutdown().await.expect("shutdown2");
}

#[tokio::test]
async fn object_respects_lazy_expiry_over_tcp() {
    let dir = tempdir().expect("tmp");
    let srv = start_test_server(dir.path(), None).await;
    let mut cli = TestRespClient::connect(srv.local_addr()).await;

    assert_eq!(
        cli.send_cmd(&[b"SET", b"obj_exp", b"v", b"EX", b"1"]).await,
        RespValue::SimpleString("OK".into())
    );
    assert_eq!(
        cli.send_cmd(&[b"OBJECT", b"ENCODING", b"obj_exp"]).await,
        RespValue::BulkString(Some(Bytes::from_static(b"String")))
    );

    tokio::time::sleep(Duration::from_millis(1100)).await;

    assert_eq!(
        cli.send_cmd(&[b"EXISTS", b"obj_exp"]).await,
        RespValue::Integer(0)
    );
    assert_eq!(
        cli.send_cmd(&[b"OBJECT", b"ENCODING", b"obj_exp"]).await,
        RespValue::BulkString(None)
    );
    assert_eq!(
        cli.send_cmd(&[b"OBJECT", b"REFCOUNT", b"obj_exp"]).await,
        RespValue::BulkString(None)
    );

    srv.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn srv_info_01_default_all_13_sections_and_filtering() {
    let dir = tempdir().expect("tmp");
    let srv = start_test_server(dir.path(), None).await;
    let mut cli = TestRespClient::connect(srv.local_addr()).await;

    assert_eq!(
        cli.send_cmd(&[b"SET", b"info_k1", b"info_v1"]).await,
        RespValue::SimpleString("OK".into())
    );
    assert_eq!(
        cli.send_cmd(&[b"SAVE"]).await,
        RespValue::SimpleString("OK".into())
    );
    assert_eq!(
        cli.send_cmd(&[b"GET", b"info_k1"]).await,
        RespValue::BulkString(Some(Bytes::from_static(b"info_v1")))
    );
    assert_eq!(
        cli.send_cmd(&[b"GET", b"missing_k"]).await,
        RespValue::BulkString(None)
    );
    assert_eq!(cli.send_cmd(&[b"DBSIZE"]).await, RespValue::Integer(1));
    let RespValue::Error(err_msg) = cli.send_cmd(&[b"HGET", b"info_k1", b"f"]).await else {
        panic!("expected WRONGTYPE error");
    };
    assert!(err_msg.starts_with("WRONGTYPE"));

    // 1. INFO (default): 11 段, 含 # AiDb 与空行分隔, 不含 Commandstats / Latencystats / Storage / Latency
    let RespValue::BulkString(Some(def_raw)) = cli.send_cmd(&[b"INFO"]).await else {
        panic!("expected bulk string for INFO");
    };
    let def_txt = String::from_utf8_lossy(&def_raw);
    for hdr in [
        "# Server",
        "# Clients",
        "# Memory",
        "# Persistence",
        "# Stats",
        "# Replication",
        "# CPU",
        "# Errorstats",
        "# Cluster",
        "# Keyspace",
        "# AiDb",
    ] {
        assert!(def_txt.contains(hdr), "missing default section {hdr}");
    }
    for omitted in ["# Commandstats", "# Latencystats", "# Storage", "# Latency"] {
        assert!(!def_txt.contains(omitted), "unexpected section {omitted}");
    }
    assert!(def_txt.contains("\r\n\r\n# Clients\r\n"));
    assert!(def_txt.contains("redis_version:8.12.0\r\n"));
    assert!(def_txt.contains("aikv_version:"));
    assert!(def_txt.contains("redis_mode:standalone\r\n"));
    assert!(def_txt.contains("role:master\r\nconnected_slaves:0\r\n"));
    assert!(def_txt.contains("used_memory_rss:"));
    assert!(def_txt.contains("used_memory_rss_human:"));
    assert!(def_txt.contains("used_memory_peak:"));
    assert!(def_txt.contains("used_memory_startup:"));
    assert!(def_txt.contains("used_memory_lua:"));
    assert!(def_txt.contains("number_of_cached_scripts:"));
    assert!(def_txt.contains("total_system_memory:"));
    assert!(def_txt.contains("mem_allocator:"));
    assert!(def_txt.contains("last_bgsave_status:ok\r\n"));
    assert!(def_txt.contains("total_connections_received:"));
    assert!(def_txt.contains("keyspace_hits:2\r\n"));
    assert!(def_txt.contains("keyspace_misses:1\r\n"));
    assert!(def_txt.contains("errorstat_WRONGTYPE:count=1\r\n"));
    assert!(def_txt.contains("db0:keys=1,expires=0,avg_ttl=0\r\n"));
    assert!(def_txt.contains("num_files_at_level[default]:"));
    assert!(def_txt.contains("estimate_keys[default]:"));

    // 2. INFO all: 13 段完整输出含 Commandstats & Latencystats
    let RespValue::BulkString(Some(all_raw)) = cli.send_cmd(&[b"INFO", b"all"]).await else {
        panic!("expected bulk string for INFO all");
    };
    let all_txt = String::from_utf8_lossy(&all_raw);
    assert!(all_txt.contains("# Commandstats\r\n"));
    assert!(all_txt.contains("cmdstat_get:calls=2,"));
    assert!(all_txt.contains("cmdstat_hget:calls=1,"));
    assert!(all_txt.contains("failed_calls=1\r\n"));
    assert!(all_txt.contains("# Latencystats\r\n"));
    assert!(all_txt.contains("latency_percentiles_usec_get:p50="));

    // 3. 按段过滤与旧别名清理
    let RespValue::BulkString(Some(aidb_raw)) = cli.send_cmd(&[b"INFO", b"aidb"]).await else {
        panic!("expected bulk string for INFO aidb");
    };
    let aidb_txt = String::from_utf8_lossy(&aidb_raw);
    assert!(aidb_txt.contains("# AiDb"));
    assert!(!aidb_txt.contains("# Server"));
    assert!(aidb_txt.contains("io_backend:posix\r\n"));
    assert!(aidb_txt.contains("io_effective_backend:posix\r\n"));
    assert!(aidb_txt.contains("io_queue_depth:32\r\n"));
    assert!(aidb_txt.contains("io_read_amplification:0.000\r\n"));

    let RespValue::BulkString(Some(multi_raw)) = cli
        .send_cmd(&[b"INFO", b"COMMANDSTATS", b"errorstats"])
        .await
    else {
        panic!("expected bulk string for INFO COMMANDSTATS errorstats");
    };
    let multi_txt = String::from_utf8_lossy(&multi_raw);
    assert!(multi_txt.contains("# Commandstats"));
    assert!(multi_txt.contains("# Errorstats"));
    assert!(!multi_txt.contains("# AiDb"));

    assert_eq!(
        cli.send_cmd(&[b"INFO", b"storage"]).await,
        RespValue::BulkString(Some(Bytes::new()))
    );
    assert_eq!(
        cli.send_cmd(&[b"INFO", b"unknown_section"]).await,
        RespValue::BulkString(Some(Bytes::new()))
    );

    srv.shutdown().await.expect("shutdown");
}

fn encode_cmd(args: &[&[u8]]) -> Vec<u8> {
    let frame = RespValue::Array(Some(
        args.iter()
            .map(|a| RespValue::BulkString(Some(Bytes::copy_from_slice(a))))
            .collect(),
    ));
    encode_bytes(&frame, ProtocolVersion::Resp2).to_vec()
}

#[tokio::test]
async fn srv_pipe_01_mixed_batch_error_isolation_and_read_your_writes() {
    let dir = tempdir().expect("tmp");
    let srv = start_test_server(dir.path(), None).await;
    let mut cli = TestRespClient::connect(srv.local_addr()).await;

    let mut packet = Vec::new();
    let cmds: &[&[&[u8]]] = &[
        &[b"SET", b"p1", b"v1"],
        &[b"GET", b"p1"],
        &[b"INCR", b"p1"],
        &[b"SET", b"p2", b"v2"],
        &[b"HSET", b"ph", b"f1", b"a"],
        &[b"HSET", b"ph", b"f2", b"b"],
        &[b"HLEN", b"ph"],
        &[b"GET", b"p2"],
    ];
    for c in cmds {
        packet.extend_from_slice(&encode_cmd(c));
    }
    cli.stream.write_all(&packet).await.expect("write");

    assert_eq!(cli.read_reply().await, RespValue::SimpleString("OK".into()));
    assert_eq!(
        cli.read_reply().await,
        RespValue::BulkString(Some(Bytes::from_static(b"v1")))
    );
    assert!(matches!(cli.read_reply().await, RespValue::Error(_)));
    assert_eq!(cli.read_reply().await, RespValue::SimpleString("OK".into()));
    assert_eq!(cli.read_reply().await, RespValue::Integer(1));
    assert_eq!(cli.read_reply().await, RespValue::Integer(1));
    assert_eq!(cli.read_reply().await, RespValue::Integer(2));
    assert_eq!(
        cli.read_reply().await,
        RespValue::BulkString(Some(Bytes::from_static(b"v2")))
    );

    srv.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn srv_coalesce_01_hot_key_concurrent_hset_zadd_incr_and_lua_mutex() {
    let dir = tempdir().expect("tmp");
    let srv = Arc::new(start_test_server(dir.path(), None).await);
    let addr = srv.local_addr();

    let mut tasks = Vec::new();
    for tid in 0..16usize {
        tasks.push(tokio::spawn(async move {
            let mut c = TestRespClient::connect(addr).await;
            for r in 0..10usize {
                assert!(matches!(
                    c.send_cmd(&[b"INCR", b"{hot}:cnt"]).await,
                    RespValue::Integer(_)
                ));
                let f = format!("f_{tid}_{r}");
                assert_eq!(
                    c.send_cmd(&[b"HSET", b"{hot}:h", f.as_bytes(), b"v"]).await,
                    RespValue::Integer(1)
                );
                let s = (tid * 10 + r).to_string();
                assert_eq!(
                    c.send_cmd(&[b"ZADD", b"{hot}:z", s.as_bytes(), f.as_bytes()])
                        .await,
                    RespValue::Integer(1)
                );
                if r == 5 {
                    let _ = c
                        .send_cmd(&[
                            b"EVAL",
                            b"return redis.call('INCR', KEYS[1])",
                            b"1",
                            b"{hot}:cnt",
                        ])
                        .await;
                    assert!(matches!(
                        c.send_cmd(&[b"INCR", b"{hot}:str"]).await,
                        RespValue::Integer(_)
                    ));
                }
            }
        }));
    }
    // Pre-seed non-integer to test error isolation concurrently
    let mut seed = TestRespClient::connect(addr).await;
    assert_eq!(
        seed.send_cmd(&[b"SET", b"{hot}:bad", b"not_int"]).await,
        RespValue::SimpleString("OK".into())
    );
    let bad_task = tokio::spawn(async move {
        for _ in 0..10 {
            assert!(matches!(
                seed.send_cmd(&[b"INCR", b"{hot}:bad"]).await,
                RespValue::Error(_)
            ));
        }
    });

    bad_task.await.expect("bad_task");
    for t in tasks {
        t.await.expect("worker");
    }

    let mut chk = TestRespClient::connect(addr).await;
    assert_eq!(
        chk.send_cmd(&[b"GET", b"{hot}:cnt"]).await,
        RespValue::BulkString(Some(Bytes::from_static(b"176")))
    );
    assert_eq!(
        chk.send_cmd(&[b"HLEN", b"{hot}:h"]).await,
        RespValue::Integer(160)
    );
    assert_eq!(
        chk.send_cmd(&[b"ZCARD", b"{hot}:z"]).await,
        RespValue::Integer(160)
    );

    let srv = Arc::try_unwrap(srv).ok().expect("unique");
    srv.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn srv_set_01_blind_set_overwrites_collection_and_preserves_options() {
    let dir = tempdir().expect("tmp");
    let srv = start_test_server(dir.path(), None).await;
    let mut cli = TestRespClient::connect(srv.local_addr()).await;

    assert_eq!(
        cli.send_cmd(&[b"HSET", b"k_ov", b"f1", b"v1"]).await,
        RespValue::Integer(1)
    );
    assert_eq!(
        cli.send_cmd(&[b"SET", b"k_ov", b"plain_val"]).await,
        RespValue::SimpleString("OK".into())
    );
    assert_eq!(
        cli.send_cmd(&[b"GET", b"k_ov"]).await,
        RespValue::BulkString(Some(Bytes::from_static(b"plain_val")))
    );
    assert_eq!(
        cli.send_cmd(&[b"SET", b"k_ttl", b"v1", b"EX", b"100"])
            .await,
        RespValue::SimpleString("OK".into())
    );
    assert!(matches!(
        cli.send_cmd(&[b"TTL", b"k_ttl"]).await,
        RespValue::Integer(t) if t > 0
    ));
    assert_eq!(
        cli.send_cmd(&[b"SET", b"k_ttl", b"v2"]).await,
        RespValue::SimpleString("OK".into())
    );
    assert_eq!(
        cli.send_cmd(&[b"TTL", b"k_ttl"]).await,
        RespValue::Integer(-1)
    );
    assert_eq!(
        cli.send_cmd(&[b"SET", b"k_ttl", b"v3", b"NX"]).await,
        RespValue::BulkString(None)
    );
    assert_eq!(
        cli.send_cmd(&[b"SET", b"k_ttl", b"v4", b"XX", b"GET"])
            .await,
        RespValue::BulkString(Some(Bytes::from_static(b"v2")))
    );
    assert_eq!(
        cli.send_cmd(&[b"SET", b"k_keep", b"a", b"EX", b"100"])
            .await,
        RespValue::SimpleString("OK".into())
    );
    assert_eq!(
        cli.send_cmd(&[b"SET", b"k_keep", b"b", b"KEEPTTL"]).await,
        RespValue::SimpleString("OK".into())
    );
    assert!(matches!(
        cli.send_cmd(&[b"TTL", b"k_keep"]).await,
        RespValue::Integer(t) if t > 0
    ));

    srv.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn srv_script_01_standalone_evalsha_single_hop_commit_and_rollback() {
    let dir = tempdir().expect("tmp");
    let srv = start_test_server(dir.path(), None).await;
    let mut cli = TestRespClient::connect(srv.local_addr()).await;

    let ok_lua = b"local k = KEYS[1]\nlocal v = redis.call('HINCRBY', k, 'c', 1)\nredis.call('HSET', k, 'last', tostring(v))\nif v == 1 then redis.call('EXPIRE', k, 3600) end\nreturn v";
    let RespValue::BulkString(Some(sha_ok)) = cli.send_cmd(&[b"SCRIPT", b"LOAD", ok_lua]).await
    else {
        panic!("expected sha1");
    };
    assert_eq!(
        cli.send_cmd(&[b"EVALSHA", &sha_ok, b"1", b"{v1l:1}"]).await,
        RespValue::Integer(1)
    );
    assert_eq!(
        cli.send_cmd(&[b"EVALSHA", &sha_ok, b"1", b"{v1l:1}"]).await,
        RespValue::Integer(2)
    );
    assert_eq!(
        cli.send_cmd(&[b"HGET", b"{v1l:1}", b"last"]).await,
        RespValue::BulkString(Some(Bytes::from_static(b"2")))
    );
    assert!(matches!(
        cli.send_cmd(&[b"TTL", b"{v1l:1}"]).await,
        RespValue::Integer(t) if t > 0
    ));

    let err_lua = b"redis.call('SET', KEYS[1], 'bad')\nerror('boom')";
    let RespValue::BulkString(Some(sha_err)) = cli.send_cmd(&[b"SCRIPT", b"LOAD", err_lua]).await
    else {
        panic!("expected err sha1");
    };
    assert!(matches!(
        cli.send_cmd(&[b"EVALSHA", &sha_err, b"1", b"{v1l:rb}"])
            .await,
        RespValue::Error(_)
    ));
    assert_eq!(
        cli.send_cmd(&[b"GET", b"{v1l:rb}"]).await,
        RespValue::BulkString(None)
    );

    srv.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn round3_fast_paths_and_coalescer_correctness() {
    let dir = tempdir().expect("tmp");
    let srv = start_test_server(dir.path(), None).await;
    let addr = srv.local_addr();
    let mut cli = TestRespClient::connect(addr).await;

    // 1. Inline / Chunked GET & MGET + WRONGTYPE
    let big = vec![b'x'; 256 * 1024];
    assert_eq!(
        cli.send_cmd(&[b"SET", b"s1", b"v1"]).await,
        RespValue::SimpleString("OK".into())
    );
    assert_eq!(
        cli.send_cmd(&[b"SET", b"s_big", &big]).await,
        RespValue::SimpleString("OK".into())
    );
    assert_eq!(
        cli.send_cmd(&[b"HSET", b"hk", b"f1", b"hv1", b"f2", b"hv2"])
            .await,
        RespValue::Integer(2)
    );
    assert_eq!(
        cli.send_cmd(&[b"GET", b"s1"]).await,
        RespValue::BulkString(Some(Bytes::from_static(b"v1")))
    );
    assert_eq!(
        cli.send_cmd(&[b"GET", b"s_big"]).await,
        RespValue::BulkString(Some(Bytes::from(big)))
    );
    assert!(matches!(
        cli.send_cmd(&[b"GET", b"hk"]).await,
        RespValue::Error(_)
    ));
    assert_eq!(
        cli.send_cmd(&[b"MGET", b"s1", b"hk", b"missing"]).await,
        RespValue::Array(Some(vec![
            RespValue::BulkString(Some(Bytes::from_static(b"v1"))),
            RespValue::BulkString(None),
            RespValue::BulkString(None),
        ]))
    );

    // 2. HMGET & HGETALL
    assert_eq!(
        cli.send_cmd(&[b"HMGET", b"hk", b"f1", b"nope", b"f2"])
            .await,
        RespValue::Array(Some(vec![
            RespValue::BulkString(Some(Bytes::from_static(b"hv1"))),
            RespValue::BulkString(None),
            RespValue::BulkString(Some(Bytes::from_static(b"hv2"))),
        ]))
    );
    assert_eq!(
        cli.send_cmd(&[b"HGETALL", b"hk"]).await,
        RespValue::Array(Some(vec![
            RespValue::BulkString(Some(Bytes::from_static(b"f1"))),
            RespValue::BulkString(Some(Bytes::from_static(b"hv1"))),
            RespValue::BulkString(Some(Bytes::from_static(b"f2"))),
            RespValue::BulkString(Some(Bytes::from_static(b"hv2"))),
        ]))
    );

    // 3. Concurrent contended writes on same key through StandaloneCoalescer
    let mut handles = Vec::new();
    for i in 0..16 {
        handles.push(tokio::spawn(async move {
            let mut c = TestRespClient::connect(addr).await;
            let field = format!("cf_{i}");
            assert_eq!(
                c.send_cmd(&[b"HSET", b"hot_coalesce", field.as_bytes(), b"1"])
                    .await,
                RespValue::Integer(1)
            );
        }));
    }
    for h in handles {
        h.await.expect("join");
    }
    assert_eq!(
        cli.send_cmd(&[b"HLEN", b"hot_coalesce"]).await,
        RespValue::Integer(16)
    );

    srv.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn srv_reuseport_multi_worker_direct_writes_and_lua_exclusion() {
    let probe = std::net::TcpListener::bind("127.0.0.1:0").expect("probe port");
    let port = probe.local_addr().expect("addr").port();
    drop(probe);

    let dir = tempdir().expect("tmp");
    let mut cfg = AiKvConfig::for_testing();
    cfg.server.bind = format!("127.0.0.1:{port}");
    cfg.server.worker_threads = 3;
    cfg.storage.data_dir = dir.path().to_string_lossy().into_owned();
    let srv = AiKvServer::start(cfg).await.expect("start reuseport");
    let addr = srv.local_addr();

    let mut handles = Vec::new();
    for i in 0..12u32 {
        handles.push(tokio::spawn(async move {
            let mut c = TestRespClient::connect(addr).await;
            let key = format!("{{slot}}:k{i}");
            assert_eq!(
                c.send_cmd(&[b"SET", key.as_bytes(), b"v"]).await,
                RespValue::SimpleString("OK".into())
            );
            assert_eq!(
                c.send_cmd(&[b"GET", key.as_bytes()]).await,
                RespValue::BulkString(Some(Bytes::from_static(b"v")))
            );
            let lua = "return redis.call('INCR', KEYS[1])";
            assert!(matches!(
                c.send_cmd(&[b"EVAL", lua.as_bytes(), b"1", b"{slot}:cnt"])
                    .await,
                RespValue::Integer(_)
            ));
        }));
    }
    for h in handles {
        h.await.expect("join");
    }

    let mut cli = TestRespClient::connect(addr).await;
    assert_eq!(
        cli.send_cmd(&[b"GET", b"{slot}:cnt"]).await,
        RespValue::BulkString(Some(Bytes::from_static(b"12")))
    );
    srv.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn srv_slowlog_record_get_len_reset_and_truncation() {
    let dir = tempdir().expect("tmp");
    let mut cfg = AiKvConfig::for_testing();
    cfg.server.bind = "127.0.0.1:0".into();
    cfg.server.slowlog_log_slower_than = 0;
    cfg.server.slowlog_max_len = 2;
    cfg.storage.data_dir = dir.path().to_string_lossy().into_owned();
    let srv = AiKvServer::start(cfg).await.expect("start");
    let mut cli = TestRespClient::connect(srv.local_addr()).await;

    assert_eq!(
        cli.send_cmd(&[b"CLIENT", b"SETNAME", b"slow-cli"]).await,
        RespValue::SimpleString("OK".into())
    );
    let long_val = vec![b'x'; 200];
    assert_eq!(
        cli.send_cmd(&[b"SET", b"k1", &long_val]).await,
        RespValue::SimpleString("OK".into())
    );
    assert_eq!(
        cli.send_cmd(&[b"GET", b"k1"]).await,
        RespValue::BulkString(Some(Bytes::from(long_val)))
    );

    // max_len = 2, 此时应仅保留最近 2 条 (GET k1 与 SET k1 ...)
    assert_eq!(
        cli.send_cmd(&[b"SLOWLOG", b"LEN"]).await,
        RespValue::Integer(2)
    );

    let RespValue::Array(Some(entries)) = cli.send_cmd(&[b"SLOWLOG", b"GET", b"1"]).await else {
        panic!("expected array from SLOWLOG GET");
    };
    assert_eq!(entries.len(), 1);
    let RespValue::Array(Some(fields)) = &entries[0] else {
        panic!("expected entry array");
    };
    assert_eq!(fields.len(), 6);
    assert!(matches!(fields[0], RespValue::Integer(_)));
    assert!(matches!(fields[1], RespValue::Integer(ts) if ts > 0));
    assert!(matches!(fields[2], RespValue::Integer(us) if us >= 0));
    assert_eq!(
        fields[3],
        RespValue::Array(Some(vec![
            RespValue::BulkString(Some(Bytes::from_static(b"GET"))),
            RespValue::BulkString(Some(Bytes::from_static(b"k1"))),
        ]))
    );
    assert!(matches!(
        &fields[4],
        RespValue::BulkString(Some(addr)) if !addr.is_empty()
    ));
    assert_eq!(
        fields[5],
        RespValue::BulkString(Some(Bytes::from_static(b"slow-cli")))
    );

    // 验证超长参数截断 (200 字节 -> 128 字节 + "... (72 more bytes)")
    let RespValue::Array(Some(all_entries)) = cli.send_cmd(&[b"SLOWLOG", b"GET"]).await else {
        panic!("expected array from SLOWLOG GET");
    };
    assert_eq!(all_entries.len(), 2);
    let RespValue::Array(Some(set_fields)) = &all_entries[1] else {
        panic!("expected entry array");
    };
    let RespValue::Array(Some(set_argv)) = &set_fields[3] else {
        panic!("expected argv array");
    };
    let RespValue::BulkString(Some(arg_val)) = &set_argv[2] else {
        panic!("expected truncated bulk arg");
    };
    let arg_text = String::from_utf8_lossy(arg_val);
    assert!(arg_text.ends_with("... (72 more bytes)"), "got {arg_text}");

    assert_eq!(
        cli.send_cmd(&[b"SLOWLOG", b"RESET"]).await,
        RespValue::SimpleString("OK".into())
    );
    assert_eq!(
        cli.send_cmd(&[b"SLOWLOG", b"LEN"]).await,
        RespValue::Integer(0)
    );
    srv.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn srv_slowlog_dynamic_config_get_set_and_disable() {
    let dir = tempdir().expect("tmp");
    let mut cfg = AiKvConfig::for_testing();
    cfg.server.bind = "127.0.0.1:0".into();
    cfg.storage.data_dir = dir.path().to_string_lossy().into_owned();
    let srv = AiKvServer::start(cfg).await.expect("start");
    let mut cli = TestRespClient::connect(srv.local_addr()).await;

    assert_eq!(
        cli.send_cmd(&[b"CONFIG", b"GET", b"slowlog-*"]).await,
        RespValue::Array(Some(vec![
            RespValue::BulkString(Some(Bytes::from_static(b"slowlog-log-slower-than"))),
            RespValue::BulkString(Some(Bytes::from_static(b"5000"))),
            RespValue::BulkString(Some(Bytes::from_static(b"slowlog-max-len"))),
            RespValue::BulkString(Some(Bytes::from_static(b"2048"))),
        ]))
    );

    assert_eq!(
        cli.send_cmd(&[b"CONFIG", b"SET", b"slowlog-log-slower-than", b"0"])
            .await,
        RespValue::SimpleString("OK".into())
    );
    assert_eq!(
        cli.send_cmd(&[b"SET", b"k1", b"v1"]).await,
        RespValue::SimpleString("OK".into())
    );
    assert_eq!(
        cli.send_cmd(&[b"EVAL", b"return redis.call('GET', KEYS[1])", b"1", b"k1"])
            .await,
        RespValue::BulkString(Some(Bytes::from_static(b"v1")))
    );
    // CONFIG SET slowlog-log-slower-than 0 本身也会被记录, 共 3 条
    assert_eq!(
        cli.send_cmd(&[b"SLOWLOG", b"LEN"]).await,
        RespValue::Integer(3)
    );

    assert_eq!(
        cli.send_cmd(&[b"CONFIG", b"SET", b"slowlog-max-len", b"1"])
            .await,
        RespValue::SimpleString("OK".into())
    );
    assert_eq!(
        cli.send_cmd(&[b"SLOWLOG", b"LEN"]).await,
        RespValue::Integer(1)
    );

    assert_eq!(
        cli.send_cmd(&[b"CONFIG", b"SET", b"slowlog-log-slower-than", b"-1"])
            .await,
        RespValue::SimpleString("OK".into())
    );
    assert_eq!(
        cli.send_cmd(&[b"SET", b"k2", b"v2"]).await,
        RespValue::SimpleString("OK".into())
    );
    assert_eq!(
        cli.send_cmd(&[b"SLOWLOG", b"LEN"]).await,
        RespValue::Integer(1)
    );

    assert!(matches!(
        cli.send_cmd(&[b"CONFIG", b"SET", b"slowlog-max-len", b"-1"])
            .await,
        RespValue::Error(_)
    ));
    assert!(matches!(
        cli.send_cmd(&[b"CONFIG", b"SET", b"bind", b"0.0.0.0:6379"])
            .await,
        RespValue::Error(_)
    ));
    srv.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn srv_lua_pipeline_batch_and_error_isolation() {
    let dir = tempdir().expect("tmp");
    let srv = start_test_server(dir.path(), None).await;
    let mut cli = TestRespClient::connect(srv.local_addr()).await;

    let RespValue::BulkString(Some(sha_incr)) = cli
        .send_cmd(&[
            b"SCRIPT",
            b"LOAD",
            b"redis.call('INCR', KEYS[1]); return redis.call('GET', KEYS[1])",
        ])
        .await
    else {
        panic!("expected sha_incr");
    };
    let RespValue::BulkString(Some(sha_fail)) = cli
        .send_cmd(&[
            b"SCRIPT",
            b"LOAD",
            b"redis.call('SET', KEYS[1], 'corrupt'); error('boom')",
        ])
        .await
    else {
        panic!("expected sha_fail");
    };
    let RespValue::BulkString(Some(sha_ro)) = cli
        .send_cmd(&[b"SCRIPT", b"LOAD", b"return redis.call('GET', KEYS[1])"])
        .await
    else {
        panic!("expected sha_ro");
    };

    let frames = vec![
        RespValue::Array(Some(vec![
            RespValue::BulkString(Some(Bytes::from_static(b"EVALSHA"))),
            RespValue::BulkString(Some(sha_incr.clone())),
            RespValue::BulkString(Some(Bytes::from_static(b"1"))),
            RespValue::BulkString(Some(Bytes::from_static(b"{lp}:k1"))),
        ])),
        RespValue::Array(Some(vec![
            RespValue::BulkString(Some(Bytes::from_static(b"EVALSHA"))),
            RespValue::BulkString(Some(sha_fail)),
            RespValue::BulkString(Some(Bytes::from_static(b"1"))),
            RespValue::BulkString(Some(Bytes::from_static(b"{lp}:k1"))),
        ])),
        RespValue::Array(Some(vec![
            RespValue::BulkString(Some(Bytes::from_static(b"EVALSHA"))),
            RespValue::BulkString(Some(Bytes::from_static(
                b"0000000000000000000000000000000000000000",
            ))),
            RespValue::BulkString(Some(Bytes::from_static(b"1"))),
            RespValue::BulkString(Some(Bytes::from_static(b"{lp}:k1"))),
        ])),
        RespValue::Array(Some(vec![
            RespValue::BulkString(Some(Bytes::from_static(b"EVALSHA"))),
            RespValue::BulkString(Some(sha_incr)),
            RespValue::BulkString(Some(Bytes::from_static(b"1"))),
            RespValue::BulkString(Some(Bytes::from_static(b"{lp}:k1"))),
        ])),
        RespValue::Array(Some(vec![
            RespValue::BulkString(Some(Bytes::from_static(b"EVALSHA_RO"))),
            RespValue::BulkString(Some(sha_ro)),
            RespValue::BulkString(Some(Bytes::from_static(b"1"))),
            RespValue::BulkString(Some(Bytes::from_static(b"{lp}:k1"))),
        ])),
        RespValue::Array(Some(vec![
            RespValue::BulkString(Some(Bytes::from_static(b"EVAL"))),
            RespValue::BulkString(Some(Bytes::from_static(
                b"return redis.call('INCRBY', KEYS[1], ARGV[1])",
            ))),
            RespValue::BulkString(Some(Bytes::from_static(b"1"))),
            RespValue::BulkString(Some(Bytes::from_static(b"{lp}:k1"))),
            RespValue::BulkString(Some(Bytes::from_static(b"10"))),
        ])),
    ];
    let mut wire = Vec::new();
    for f in &frames {
        wire.extend_from_slice(&encode_bytes(f, ProtocolVersion::Resp2));
    }
    cli.stream
        .write_all(&wire)
        .await
        .expect("write lua pipeline");

    assert_eq!(
        cli.read_reply().await,
        RespValue::BulkString(Some(Bytes::from_static(b"1")))
    );
    assert!(matches!(cli.read_reply().await, RespValue::Error(_)));
    assert!(matches!(
        cli.read_reply().await,
        RespValue::Error(ref msg) if msg.starts_with("NOSCRIPT ")
    ));
    assert_eq!(
        cli.read_reply().await,
        RespValue::BulkString(Some(Bytes::from_static(b"2")))
    );
    assert_eq!(
        cli.read_reply().await,
        RespValue::BulkString(Some(Bytes::from_static(b"2")))
    );
    assert_eq!(cli.read_reply().await, RespValue::Integer(12));

    assert_eq!(
        cli.send_cmd(&[b"GET", b"{lp}:k1"]).await,
        RespValue::BulkString(Some(Bytes::from_static(b"12")))
    );
    srv.shutdown().await.expect("shutdown");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn srv_script_02_strict_standalone_lua_and_normal_write_share_key_locks() {
    let dir = tempdir().expect("tmp");
    let mut cfg = AiKvConfig::for_testing();
    cfg.server.bind = "127.0.0.1:0".into();
    cfg.server.storage_worker_threads = 2;
    cfg.server.script_worker_threads = 2;
    cfg.storage.data_dir = dir.path().to_string_lossy().into_owned();
    cfg.script.key_validation = crate::common::ScriptKeyValidation::Reject;
    let srv = AiKvServer::start(cfg)
        .await
        .expect("start strict standalone");
    let addr = srv.local_addr();
    let key = b"{lua_lock}:counter";
    let script = b"local v = tonumber(redis.call('GET', KEYS[1]) or '0'); local n = v + 1; redis.call('SET', KEYS[1], tostring(n)); return n";

    let mut tasks = Vec::new();
    for tid in 0..16 {
        tasks.push(tokio::spawn(async move {
            let mut c = TestRespClient::connect(addr).await;
            for round in 0..10 {
                let resp = if (tid + round) % 2 == 0 {
                    c.send_cmd(&[b"EVAL", script, b"1", key]).await
                } else {
                    c.send_cmd(&[b"INCR", key]).await
                };
                assert!(matches!(resp, RespValue::Integer(_)), "unexpected {resp:?}");
            }
        }));
    }
    for t in tasks {
        t.await.expect("task");
    }
    let mut c = TestRespClient::connect(addr).await;
    assert_eq!(
        c.send_cmd(&[b"GET", key]).await,
        RespValue::BulkString(Some(Bytes::from_static(b"160")))
    );
    assert!(matches!(
        c.send_cmd(&[b"EVAL", b"return redis.call('SET', 'undeclared', '1')", b"0"])
            .await,
        RespValue::Error(ref msg) if msg.contains("undeclared key")
    ));
    assert_eq!(
        c.send_cmd(&[b"GET", b"undeclared"]).await,
        RespValue::BulkString(None)
    );

    srv.shutdown().await.expect("shutdown");
}
