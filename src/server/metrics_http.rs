//! 轻量只读 HTTP `/metrics` (OpenMetrics/Prometheus 文本格式) 与 `/healthz` 端点.

use std::fmt::Write as _;
use std::net::{SocketAddr, ToSocketAddrs};
use std::sync::Arc;
use std::time::Duration;

use aidb::StorageMetrics;
use aidb::common::{DbOp, HistogramSnapshot, WriteStallKind};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;
use tracing::{error, info};

use crate::common::{ALL_ERROR_KINDS, Error, MetricsSnapshot, Result, all_commands};
use crate::server::dispatcher::ServerContext;
use crate::server::info::sys::read_process_rss_bytes;

const MAX_HTTP_REQ_BYTES: usize = 4096;
const READ_TIMEOUT: Duration = Duration::from_secs(5);

/// 启动独立线程运行只读 HTTP `/metrics` 服务, 随 `shutdown_rx` 优雅退出.
pub(crate) fn spawn_metrics_server(
    bind: &str,
    ctx: Arc<ServerContext>,
    mut shutdown_rx: watch::Receiver<bool>,
) -> Result<(SocketAddr, std::thread::JoinHandle<()>)> {
    let addr = bind
        .to_socket_addrs()?
        .next()
        .ok_or_else(|| Error::Config(format!("cannot resolve metrics_bind address: {bind}")))?;
    let std_listener = std::net::TcpListener::bind(addr)?;
    std_listener.set_nonblocking(true)?;
    let local_addr = std_listener.local_addr()?;

    let handle = std::thread::Builder::new()
        .name("aikv-metrics-http".into())
        .spawn(move || {
            let Ok(rt) = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            else {
                error!("failed to build metrics http runtime");
                return;
            };
            rt.block_on(async move {
                let Ok(listener) = TcpListener::from_std(std_listener) else {
                    error!("failed to wrap metrics TcpListener");
                    return;
                };
                info!(addr = %local_addr, "AiKv metrics HTTP endpoint listening");
                loop {
                    tokio::select! {
                        _ = shutdown_rx.changed() => break,
                        res = listener.accept() => {
                            let Ok((stream, _)) = res else { continue; };
                            let c = Arc::clone(&ctx);
                            tokio::spawn(handle_http_conn(stream, c));
                        }
                    }
                }
            });
        })
        .map_err(|e| Error::Io(std::io::Error::other(e)))?;

    Ok((local_addr, handle))
}

async fn handle_http_conn(mut stream: TcpStream, ctx: Arc<ServerContext>) {
    let mut buf = [0u8; MAX_HTTP_REQ_BYTES];
    let Ok(Ok(n)) = tokio::time::timeout(READ_TIMEOUT, stream.read(&mut buf)).await else {
        return;
    };
    if n == 0 {
        return;
    }
    let req_line = String::from_utf8_lossy(&buf[..n])
        .lines()
        .next()
        .unwrap_or("")
        .to_owned();
    let mut parts = req_line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let path = parts.next().unwrap_or("").split('?').next().unwrap_or("");

    let (status, content_type, body) = match (method, path) {
        ("GET", "/metrics") => (
            "200 OK",
            "text/plain; version=0.0.4; charset=utf-8",
            render_prometheus_metrics(&ctx),
        ),
        ("GET", "/healthz") => ("200 OK", "text/plain; charset=utf-8", "ok\n".to_owned()),
        _ => (
            "404 Not Found",
            "text/plain; charset=utf-8",
            "not found\n".to_owned(),
        ),
    };
    let header = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(header.as_bytes()).await;
    let _ = stream.write_all(body.as_bytes()).await;
}

/// 将进程指标, 命令耗时与 `AiDb` 存储指标渲染为 Prometheus 文本格式.
pub(crate) fn render_prometheus_metrics(ctx: &ServerContext) -> String {
    let snap = ctx.metrics.snapshot();
    let mut out = String::with_capacity(8192);
    write_server_and_traffic(&mut out, ctx, &snap);
    write_command_and_error_stats(&mut out, &snap);
    write_aidb_storage_metrics(&mut out, ctx);
    write_aidb_stalls_and_ops(&mut out, ctx);
    write_aidb_cf_metrics(&mut out, ctx);
    out
}

fn write_server_and_traffic(out: &mut String, ctx: &ServerContext, snap: &MetricsSnapshot) {
    let uptime = ctx.runtime.start_instant.elapsed().as_secs();
    let rss = read_process_rss_bytes();
    let lua_mem = ctx.scripts.used_memory_bytes();
    let cached_scripts = ctx.scripts.cached_script_count();
    let slowlog_len = ctx.slowlog.len();
    let cluster_enabled = u8::from(ctx.config.cluster.enabled && ctx.backend.is_cluster_enabled());

    let _ = write!(
        out,
        "# TYPE aikv_uptime_seconds gauge\n\
         aikv_uptime_seconds {uptime}\n\
         # TYPE aikv_cluster_enabled gauge\n\
         aikv_cluster_enabled {cluster_enabled}\n\
         # TYPE aikv_connected_clients gauge\n\
         aikv_connected_clients {}\n\
         # TYPE aikv_connections_received_total counter\n\
         aikv_connections_received_total {}\n\
         # TYPE aikv_connections_rejected_total counter\n\
         aikv_connections_rejected_total {}\n\
         # TYPE aikv_memory_rss_bytes gauge\n\
         aikv_memory_rss_bytes {rss}\n\
         # TYPE aikv_memory_lua_bytes gauge\n\
         aikv_memory_lua_bytes {lua_mem}\n\
         # TYPE aikv_cached_scripts gauge\n\
         aikv_cached_scripts {cached_scripts}\n\
         # TYPE aikv_commands_processed_total counter\n\
         aikv_commands_processed_total {}\n\
         # TYPE aikv_instantaneous_ops_per_sec gauge\n\
         aikv_instantaneous_ops_per_sec {}\n\
         # TYPE aikv_net_input_bytes_total counter\n\
         aikv_net_input_bytes_total {}\n\
         # TYPE aikv_net_output_bytes_total counter\n\
         aikv_net_output_bytes_total {}\n\
         # TYPE aikv_keyspace_hits_total counter\n\
         aikv_keyspace_hits_total {}\n\
         # TYPE aikv_keyspace_misses_total counter\n\
         aikv_keyspace_misses_total {}\n\
         # TYPE aikv_eval_cache_hits_total counter\n\
         aikv_eval_cache_hits_total {}\n\
         # TYPE aikv_eval_cache_misses_total counter\n\
         aikv_eval_cache_misses_total {}\n\
         # TYPE aikv_redirect_total counter\n\
         aikv_redirect_total{{type=\"moved\"}} {}\n\
         aikv_redirect_total{{type=\"ask\"}} {}\n\
         # TYPE aikv_cross_slot_rejects_total counter\n\
         aikv_cross_slot_rejects_total {}\n\
         # TYPE aikv_slowlog_entries gauge\n\
         aikv_slowlog_entries {slowlog_len}\n",
        snap.active_connections,
        snap.total_connections,
        snap.rejected_connections,
        snap.total_commands,
        snap.instantaneous_ops_per_sec,
        snap.net_input_bytes,
        snap.net_output_bytes,
        snap.keyspace_hits,
        snap.keyspace_misses,
        snap.eval_cache_hits,
        snap.eval_cache_misses,
        snap.redirect_moved,
        snap.redirect_ask,
        snap.cross_slot_rejects,
    );
}

fn write_command_and_error_stats(out: &mut String, snap: &MetricsSnapshot) {
    let _ = write!(
        out,
        "# TYPE aikv_cmd_calls_total counter\n\
         # TYPE aikv_cmd_failed_calls_total counter\n\
         # TYPE aikv_cmd_duration_us gauge\n"
    );
    for meta in all_commands() {
        let Some(cs) = snap.cmd_stats.get(meta.id as usize) else {
            continue;
        };
        if cs.calls == 0 {
            continue;
        }
        let cmd = meta.name.to_ascii_lowercase();
        let d = &cs.duration;
        let _ = write!(
            out,
            "aikv_cmd_calls_total{{cmd=\"{cmd}\"}} {}\n\
             aikv_cmd_failed_calls_total{{cmd=\"{cmd}\"}} {}\n\
             aikv_cmd_duration_us{{cmd=\"{cmd}\",quantile=\"0.5\"}} {}\n\
             aikv_cmd_duration_us{{cmd=\"{cmd}\",quantile=\"0.99\"}} {}\n\
             aikv_cmd_duration_us{{cmd=\"{cmd}\",quantile=\"0.999\"}} {}\n\
             aikv_cmd_duration_us{{cmd=\"{cmd}\",quantile=\"max\"}} {}\n",
            cs.calls,
            cs.failed_calls,
            d.percentile(50.0),
            d.percentile(99.0),
            d.percentile(99.9),
            d.max_us,
        );
    }
    let _ = writeln!(out, "# TYPE aikv_error_replies_total counter");
    for kind in ALL_ERROR_KINDS {
        let cnt = snap.error_counts[kind as usize];
        let _ = writeln!(
            out,
            "aikv_error_replies_total{{kind=\"{}\"}} {cnt}",
            kind.as_str()
        );
    }
}

fn write_aidb_storage_metrics(out: &mut String, ctx: &ServerContext) {
    let db = ctx.backend.data_db();
    let st = db.statistics_snapshot();
    let sm = db.storage_metrics();
    let bc = db.block_cache_stats();
    let tc = db.table_cache_stats();
    let (all_mem, cur_mem, imm_cnt) = sum_memtable(&sm);

    let _ = write!(
        out,
        "# TYPE aidb_logical_write_bytes_total counter\n\
         aidb_logical_write_bytes_total {}\n\
         # TYPE aidb_wal_written_bytes_total counter\n\
         aidb_wal_written_bytes_total {}\n\
         # TYPE aidb_flush_written_bytes_total counter\n\
         aidb_flush_written_bytes_total {}\n\
         # TYPE aidb_compaction_written_bytes_total counter\n\
         aidb_compaction_written_bytes_total {}\n\
         # TYPE aidb_compaction_read_bytes_total counter\n\
         aidb_compaction_read_bytes_total {}\n\
         # TYPE aidb_block_cache_usage_bytes gauge\n\
         aidb_block_cache_usage_bytes {}\n\
         # TYPE aidb_block_cache_hits_total counter\n\
         aidb_block_cache_hits_total {}\n\
         # TYPE aidb_block_cache_misses_total counter\n\
         aidb_block_cache_misses_total {}\n\
         # TYPE aidb_block_cache_evictions_total counter\n\
         aidb_block_cache_evictions_total {}\n\
         # TYPE aidb_table_cache_hits_total counter\n\
         aidb_table_cache_hits_total {}\n\
         # TYPE aidb_table_cache_misses_total counter\n\
         aidb_table_cache_misses_total {}\n\
         # TYPE aidb_bloom_useful_total counter\n\
         aidb_bloom_useful_total {}\n\
         # TYPE aidb_bloom_false_positive_total counter\n\
         aidb_bloom_false_positive_total {}\n\
         # TYPE aidb_write_buffer_manager_used_bytes gauge\n\
         aidb_write_buffer_manager_used_bytes {}\n\
         # TYPE aidb_memtable_bytes gauge\n\
         aidb_memtable_bytes{{kind=\"all\"}} {all_mem}\n\
         aidb_memtable_bytes{{kind=\"active\"}} {cur_mem}\n\
         # TYPE aidb_immutable_memtables gauge\n\
         aidb_immutable_memtables {imm_cnt}\n\
         # TYPE aidb_running_flushes gauge\n\
         aidb_running_flushes {}\n\
         # TYPE aidb_running_compactions gauge\n\
         aidb_running_compactions {}\n\
         # TYPE aidb_flushes_total counter\n\
         aidb_flushes_total {}\n\
         # TYPE aidb_compactions_total counter\n\
         aidb_compactions_total {}\n\
         # TYPE aidb_background_errors gauge\n\
         aidb_background_errors {}\n\
         # TYPE aidb_snapshots gauge\n\
         aidb_snapshots {}\n",
        st.logical_write_bytes,
        st.wal_written_bytes,
        st.flush_written_bytes,
        st.compaction_written_bytes,
        st.compaction_read_bytes,
        db.block_cache_usage_bytes(),
        bc.hits,
        bc.misses,
        st.block_cache_evictions,
        tc.hits,
        tc.misses,
        st.bloom_useful,
        st.bloom_false_positive,
        db.write_buffer_manager_used_bytes(),
        sm.num_running_flushes,
        sm.num_running_compactions,
        sm.flush_count,
        sm.compaction_count,
        u8::from(sm.has_background_error),
        sm.num_snapshots,
    );
}

fn write_aidb_stalls_and_ops(out: &mut String, ctx: &ServerContext) {
    let st = ctx.backend.data_db().statistics_snapshot();
    const STALL_KINDS: [(WriteStallKind, &str); 4] = [
        (WriteStallKind::MemTable, "memtable"),
        (WriteStallKind::L0Files, "l0_files"),
        (
            WriteStallKind::PendingCompactionBytes,
            "pending_compaction_bytes",
        ),
        (WriteStallKind::WriteBufferManager, "write_buffer_manager"),
    ];
    let _ = write!(
        out,
        "# TYPE aidb_write_stall_count_total counter\n\
         # TYPE aidb_write_stall_duration_us gauge\n"
    );
    for (kind, name) in STALL_KINDS {
        let idx = kind as usize;
        let h: &HistogramSnapshot = &st.write_stall_durations[idx];
        let _ = write!(
            out,
            "aidb_write_stall_count_total{{kind=\"{name}\"}} {}\n\
             aidb_write_stall_duration_us{{kind=\"{name}\",quantile=\"0.99\"}} {}\n\
             aidb_write_stall_duration_us{{kind=\"{name}\",quantile=\"max\"}} {}\n",
            st.write_stall_counts[idx],
            h.percentile(99.0),
            h.max_us,
        );
    }
    let _ = write!(
        out,
        "# TYPE aidb_write_stall_delayed_bytes_total counter\n\
         aidb_write_stall_delayed_bytes_total {}\n\
         # TYPE aidb_write_stall_no_slowdown_rejects_total counter\n\
         aidb_write_stall_no_slowdown_rejects_total {}\n",
        st.write_stall_delayed_bytes, st.write_stall_no_slowdown_rejects,
    );

    const DB_OPS: [(DbOp, &str); 9] = [
        (DbOp::Get, "get"),
        (DbOp::MultiGet, "multi_get"),
        (DbOp::KeyExists, "key_exists"),
        (DbOp::Put, "put"),
        (DbOp::Delete, "delete"),
        (DbOp::DeleteRange, "delete_range"),
        (DbOp::Merge, "merge"),
        (DbOp::WriteBatch, "write_batch"),
        (DbOp::Snapshot, "snapshot"),
    ];
    let _ = write!(
        out,
        "# TYPE aidb_db_op_count_total counter\n\
         # TYPE aidb_db_op_duration_us gauge\n"
    );
    for (op, name) in DB_OPS {
        let idx = op as usize;
        let h = &st.op_durations[idx];
        let _ = write!(
            out,
            "aidb_db_op_count_total{{op=\"{name}\"}} {}\n\
             aidb_db_op_duration_us{{op=\"{name}\",quantile=\"0.5\"}} {}\n\
             aidb_db_op_duration_us{{op=\"{name}\",quantile=\"0.99\"}} {}\n\
             aidb_db_op_duration_us{{op=\"{name}\",quantile=\"max\"}} {}\n",
            st.op_counts[idx],
            h.percentile(50.0),
            h.percentile(99.0),
            h.max_us,
        );
    }
}

fn write_aidb_cf_metrics(out: &mut String, ctx: &ServerContext) {
    let sm = ctx.backend.data_db().storage_metrics();
    let _ = write!(
        out,
        "# TYPE aidb_cf_sst_bytes gauge\n\
         # TYPE aidb_cf_pending_compaction_bytes gauge\n\
         # TYPE aidb_cf_estimate_keys gauge\n\
         # TYPE aidb_cf_level_files gauge\n"
    );
    for cf in &sm.column_families {
        let _ = write!(
            out,
            "aidb_cf_sst_bytes{{cf=\"{}\"}} {}\n\
             aidb_cf_pending_compaction_bytes{{cf=\"{}\"}} {}\n\
             aidb_cf_estimate_keys{{cf=\"{}\"}} {}\n",
            cf.name,
            cf.total_sst_bytes,
            cf.name,
            cf.pending_compaction_bytes,
            cf.name,
            cf.estimate_num_keys,
        );
        for (lvl, info) in cf.levels.iter().enumerate() {
            let _ = writeln!(
                out,
                "aidb_cf_level_files{{cf=\"{}\",level=\"L{lvl}\"}} {}",
                cf.name, info.file_count
            );
        }
    }
    if let Some(summary) = ctx.backend.cluster_info_summary() {
        let (raft_mem, _, _) = sum_memtable(&summary.raft_log.storage);
        let _ = write!(
            out,
            "# TYPE aidb_raft_log_sst_bytes gauge\n\
             aidb_raft_log_sst_bytes {}\n\
             # TYPE aidb_raft_log_memtable_bytes gauge\n\
             aidb_raft_log_memtable_bytes {raft_mem}\n",
            summary.raft_log.storage.total_sst_bytes,
        );
    }
}

fn sum_memtable(sm: &StorageMetrics) -> (u64, u64, usize) {
    let mut all_bytes = 0u64;
    let mut cur_bytes = 0u64;
    let mut imm_count = 0usize;
    for cf in &sm.column_families {
        cur_bytes = cur_bytes.saturating_add(cf.active_memtable_bytes);
        all_bytes = all_bytes
            .saturating_add(cf.active_memtable_bytes)
            .saturating_add(cf.immutable_memtable_bytes);
        imm_count = imm_count.saturating_add(cf.immutable_memtable_count);
    }
    (all_bytes, cur_bytes, imm_count)
}

#[cfg(test)]
mod tests {
    use std::io::{Read as _, Write as _};

    use tempfile::tempdir;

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
        assert!(metrics.contains("aidb_logical_write_bytes_total"));
        assert!(metrics.contains("aidb_block_cache_hits_total"));
        assert!(metrics.contains("aidb_cf_sst_bytes{cf="));

        let missing = http_get(metrics_addr, "/nope");
        assert!(missing.starts_with("HTTP/1.1 404 Not Found"));

        server.shutdown().await.expect("shutdown");
    }
}
