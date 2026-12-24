use std::io::{Read as _, Write as _};

use tempfile::tempdir;

use super::HISTOGRAM_BOUNDS_US;
use crate::common::AiKvConfig;
use crate::server::AiKvServer;

fn http_get(addr: std::net::SocketAddr, path: &str) -> String {
    let mut s = std::net::TcpStream::connect(addr).expect("connect metrics http");
    let req = format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
    s.write_all(req.as_bytes()).expect("write request");
    let mut resp = String::new();
    s.read_to_string(&mut resp).expect("read response");
    resp
}

#[tokio::test]
async fn metrics_http_serves_healthz_metrics_and_404() {
    let dir = tempdir().expect("tempdir");
    let mut cfg = AiKvConfig::default();
    cfg.server.bind = "127.0.0.1:0".into();
    cfg.server.metrics_bind = Some("127.0.0.1:0".into());
    cfg.storage.data_dir = dir.path().to_string_lossy().into_owned();

    let server = AiKvServer::start(cfg).await.expect("start aikv");
    let resp_addr = server.local_addr();
    let metrics_addr = server.metrics_addr().expect("metrics_addr");

    // 执行一次 SET 写入产生命令与存储计数
    let mut cli = std::net::TcpStream::connect(resp_addr).expect("connect resp");
    cli.write_all(b"*3\r\n$3\r\nSET\r\n$2\r\nk1\r\n$2\r\nv1\r\n")
        .expect("send SET");
    let mut buf = [0u8; 64];
    let n = cli.read(&mut buf).expect("read SET reply");
    assert!(String::from_utf8_lossy(&buf[..n]).contains("+OK"));

    let health = http_get(metrics_addr, "/healthz");
    assert!(health.starts_with("HTTP/1.1 200 OK") && health.ends_with("\r\n\r\nok\n"));

    let metrics = http_get(metrics_addr, "/metrics");
    assert!(metrics.starts_with("HTTP/1.1 200 OK"));
    assert!(metrics.contains("aikv_commands_processed_total"));
    assert!(metrics.contains("aikv_cmd_calls_total{cmd=\"set\"} 1"));
    assert!(metrics.contains("# TYPE aikv_cmd_duration_us histogram"));
    assert!(metrics.contains("aikv_cmd_duration_us_bucket{cmd=\"set\",le=\"+Inf\"} 1"));
    assert!(metrics.contains("aikv_cmd_duration_us_count{cmd=\"set\"} 1"));
    assert!(metrics.contains("aikv_cmd_duration_us_sum{cmd=\"set\"}"));
    assert!(metrics.contains("aidb_db_op_duration_us_bucket{op=\"put\",le=\"+Inf\"}"));
    assert!(metrics.contains("aidb_write_stall_duration_us_bucket{kind=\"memtable\",le=\"+Inf\"}"));
    assert!(metrics.contains("aidb_logical_write_bytes_total"));
    assert!(metrics.contains("aidb_block_cache_hits_total"));
    assert!(metrics.contains("aikv_process_cpu_seconds_total{mode=\"sys\"}"));
    assert!(metrics.contains("aikv_process_cpu_seconds_total{mode=\"user\"}"));
    assert!(metrics.contains("aidb_block_cache_high_pri_hits_total"));
    assert!(metrics.contains("aidb_table_cache_entries"));
    assert!(metrics.contains("aidb_tombstone_compactions_total"));
    assert!(metrics.contains("aidb_periodic_compactions_total"));
    assert!(metrics.contains("aidb_cf_sst_bytes{cf="));
    assert!(metrics.contains("aidb_wal_bytes"));
    assert!(metrics.contains("aidb_wal_files"));

    let missing = http_get(metrics_addr, "/nope");
    assert!(missing.starts_with("HTTP/1.1 404 Not Found"));

    server.shutdown().await.expect("shutdown");
}

fn send_resp_cmd(stream: &mut std::net::TcpStream, args: &[&[u8]]) -> String {
    let mut req = format!("*{}\r\n", args.len()).into_bytes();
    for a in args {
        req.extend_from_slice(format!("${}\r\n", a.len()).as_bytes());
        req.extend_from_slice(a);
        req.extend_from_slice(b"\r\n");
    }
    stream.write_all(&req).expect("write resp cmd");
    read_resp_reply(stream)
}

fn read_resp_reply(stream: &mut std::net::TcpStream) -> String {
    use std::io::BufRead as _;
    let mut reader = std::io::BufReader::new(stream);
    let mut line = String::new();
    reader.read_line(&mut line).expect("read resp line");
    if let Some(rest) = line.strip_prefix('$') {
        let n: isize = rest.trim().parse().expect("bulk len");
        if n < 0 {
            return String::new();
        }
        let mut buf = vec![0u8; (n as usize) + 2];
        reader.read_exact(&mut buf).expect("read bulk body");
        return String::from_utf8_lossy(&buf[..n as usize]).into_owned();
    }
    line
}

fn parse_kv_lines(body: &str, sep: char) -> std::collections::HashMap<String, String> {
    let mut map = std::collections::HashMap::new();
    for line in body.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if let Some((k, v)) = trimmed.split_once(sep) {
            map.insert(k.trim().to_owned(), v.trim().to_owned());
        }
    }
    map
}

fn get_u64(map: &std::collections::HashMap<String, String>, key: &str) -> u64 {
    map.get(key)
        .unwrap_or_else(|| panic!("missing key {key}"))
        .parse::<u64>()
        .unwrap_or_else(|e| panic!("non-u64 for {key}: {e}"))
}

fn drive_observability_workload(cli: &mut std::net::TcpStream) {
    let payload = vec![b'x'; 4096];
    for i in 0..60u32 {
        let k = format!("k_{i:03}");
        assert!(send_resp_cmd(cli, &[b"SET", k.as_bytes(), &payload]).starts_with("+OK"));
    }
    assert!(send_resp_cmd(cli, &[b"SAVE"]).starts_with("+OK"));
    for _ in 0..2 {
        for i in 0..60u32 {
            let k = format!("k_{i:03}");
            assert_eq!(send_resp_cmd(cli, &[b"GET", k.as_bytes()]).len(), 4096);
        }
    }
    for i in 0..30u32 {
        let k = format!("miss_{i:03}");
        assert!(send_resp_cmd(cli, &[b"GET", k.as_bytes()]).is_empty());
    }
    let sha = send_resp_cmd(cli, &[b"SCRIPT", b"LOAD", b"return 7"]);
    for _ in 0..3 {
        assert!(send_resp_cmd(cli, &[b"EVALSHA", sha.as_bytes(), b"0"]).starts_with(":7"));
    }
    let bad_sha = b"0000000000000000000000000000000000000000";
    assert!(send_resp_cmd(cli, &[b"EVALSHA", bad_sha, b"0"]).contains("NOSCRIPT"));
    assert!(send_resp_cmd(cli, &[b"HGET", b"k_000", b"f"]).contains("WRONGTYPE"));
}

fn assert_storage_and_invariants(prom: &std::collections::HashMap<String, String>) {
    assert!(get_u64(prom, "aidb_flushes_total") >= 1);
    assert!(get_u64(prom, "aidb_flush_written_bytes_total") > 0);
    assert!(get_u64(prom, "aidb_logical_write_bytes_total") > 0);
    assert!(
        get_u64(prom, "aidb_wal_written_bytes_total")
            >= get_u64(prom, "aidb_logical_write_bytes_total")
    );
    assert!(
        get_u64(prom, "aidb_block_cache_hits_total")
            + get_u64(prom, "aidb_block_cache_misses_total")
            > 0
    );
    assert!(
        get_u64(prom, "aidb_table_cache_hits_total")
            + get_u64(prom, "aidb_table_cache_misses_total")
            > 0
    );
    assert!(get_u64(prom, "aidb_table_cache_entries") >= 1);
    assert!(get_u64(prom, "aidb_bloom_useful_total") > 0);
    assert!(
        get_u64(prom, "aidb_cf_sst_bytes{cf=\"default\"}")
            + get_u64(prom, "aidb_cf_sst_bytes{cf=\"subkey\"}")
            > 0
    );
    assert!(get_u64(prom, "aikv_memory_rss_bytes") > 0);
    assert_eq!(
        get_u64(prom, "aidb_block_cache_hits_total"),
        get_u64(prom, "aidb_block_cache_high_pri_hits_total")
            + get_u64(prom, "aidb_block_cache_data_hits_total")
    );
    assert_eq!(
        get_u64(prom, "aidb_block_cache_misses_total"),
        get_u64(prom, "aidb_block_cache_high_pri_misses_total")
            + get_u64(prom, "aidb_block_cache_data_misses_total")
    );
    let mut prev = 0u64;
    for b in HISTOGRAM_BOUNDS_US {
        let v = get_u64(
            prom,
            &format!("aikv_cmd_duration_us_bucket{{cmd=\"set\",le=\"{b}\"}}"),
        );
        assert!(v >= prev);
        prev = v;
    }
    assert_eq!(
        get_u64(prom, "aikv_cmd_duration_us_bucket{cmd=\"set\",le=\"+Inf\"}"),
        60
    );
}

#[tokio::test]
async fn metrics_http_and_info_exact_values_invariants_and_storage_triggers() {
    let dir = tempdir().expect("tempdir");
    let mut cfg = AiKvConfig::default();
    cfg.server.bind = "127.0.0.1:0".into();
    cfg.server.metrics_bind = Some("127.0.0.1:0".into());
    cfg.server.max_clients = 3;
    cfg.server.slowlog_log_slower_than = 10_000;
    cfg.storage.data_dir = dir.path().to_string_lossy().into_owned();
    cfg.storage.meta_cf_write_buffer_bytes = 64 * 1024;
    cfg.storage.subkey_cf_write_buffer_bytes = 64 * 1024;
    cfg.storage.block_cache_bytes = 1024 * 1024;

    let server = AiKvServer::start(cfg).await.expect("start aikv");
    let mut cli = std::net::TcpStream::connect(server.local_addr()).expect("connect resp");
    drive_observability_workload(&mut cli);

    let info_all = send_resp_cmd(&mut cli, &[b"INFO", b"all"]);
    let raw_http = http_get(server.metrics_addr().expect("metrics_addr"), "/metrics");
    let prom_body = raw_http.split("\r\n\r\n").nth(1).expect("http body");
    let info = parse_kv_lines(&info_all, ':');
    let prom = parse_kv_lines(prom_body, ' ');

    assert_eq!(get_u64(&prom, "aikv_eval_cache_hits_total"), 3);
    assert_eq!(get_u64(&prom, "aikv_eval_cache_misses_total"), 1);
    assert_eq!(
        get_u64(&prom, "aikv_error_replies_total{kind=\"WRONGTYPE\"}"),
        1
    );
    assert_eq!(
        get_u64(&prom, "aikv_error_replies_total{kind=\"NOSCRIPT\"}"),
        1
    );
    assert_eq!(get_u64(&prom, "aikv_cmd_calls_total{cmd=\"set\"}"), 60);
    assert_eq!(
        get_u64(&prom, "aikv_cmd_duration_us_count{cmd=\"set\"}"),
        60
    );
    assert!(get_u64(&prom, "aikv_cmd_duration_us_sum{cmd=\"set\"}") > 0);
    // 120 次 GET 命中 + 1 次 HGET 命中键后报 WRONGTYPE
    assert_eq!(get_u64(&prom, "aikv_keyspace_hits_total"), 121);
    assert_eq!(get_u64(&prom, "aikv_keyspace_misses_total"), 30);

    assert_storage_and_invariants(&prom);
    assert!(get_u64(&prom, "aidb_wal_files") >= 1);

    for (ik, pk) in [
        ("total_commands_processed", "aikv_commands_processed_total"),
        ("keyspace_hits", "aikv_keyspace_hits_total"),
        ("keyspace_misses", "aikv_keyspace_misses_total"),
        ("eval_cache_hits", "aikv_eval_cache_hits_total"),
        ("eval_cache_misses", "aikv_eval_cache_misses_total"),
        ("logical_write_bytes", "aidb_logical_write_bytes_total"),
        ("wal_written_bytes", "aidb_wal_written_bytes_total"),
        ("wal_bytes", "aidb_wal_bytes"),
        ("wal_files", "aidb_wal_files"),
        ("flush_written_bytes", "aidb_flush_written_bytes_total"),
        ("block_cache_hits", "aidb_block_cache_hits_total"),
        ("block_cache_misses", "aidb_block_cache_misses_total"),
        ("table_cache_hits", "aidb_table_cache_hits_total"),
        ("table_cache_misses", "aidb_table_cache_misses_total"),
        ("table_cache_entries", "aidb_table_cache_entries"),
        ("bloom_useful", "aidb_bloom_useful_total"),
        ("sst_bytes[default]", "aidb_cf_sst_bytes{cf=\"default\"}"),
        ("sst_bytes[subkey]", "aidb_cf_sst_bytes{cf=\"subkey\"}"),
    ] {
        assert!(
            get_u64(&prom, pk) >= get_u64(&info, ik),
            "mismatch {ik} vs {pk}"
        );
    }
    server.shutdown().await.expect("shutdown");
}
