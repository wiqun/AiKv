//! 轻量只读 HTTP `/metrics` (OpenMetrics/Prometheus 文本格式) 与 `/healthz` 端点.

use std::fmt::Write as _;
use std::net::{SocketAddr, ToSocketAddrs};
use std::sync::Arc;
use std::time::Duration;

use aidb::StorageMetrics;
use aidb::common::statistics::HISTOGRAM_BOUNDS_US;
use aidb::common::{DbOp, HistogramSnapshot, WriteStallKind};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;
use tracing::{error, info};

use crate::common::{ALL_ERROR_KINDS, Error, MetricsSnapshot, Result, all_commands};
use crate::server::dispatcher::ServerContext;
use crate::server::info::sys::{read_process_cpu_times, read_process_rss_bytes};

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
    write_jemalloc_stats(&mut out);
    out
}

fn write_jemalloc_stats(out: &mut String) {
    if tikv_jemalloc_ctl::epoch::advance().is_err() {
        return;
    }
    let read = |value: std::result::Result<usize, tikv_jemalloc_ctl::Error>| value.unwrap_or(0);
    let _ = write!(
        out,
        "# TYPE aikv_jemalloc_allocated_bytes gauge\n\
         aikv_jemalloc_allocated_bytes {}\n\
         # TYPE aikv_jemalloc_active_bytes gauge\n\
         aikv_jemalloc_active_bytes {}\n\
         # TYPE aikv_jemalloc_resident_bytes gauge\n\
         aikv_jemalloc_resident_bytes {}\n\
         # TYPE aikv_jemalloc_mapped_bytes gauge\n\
         aikv_jemalloc_mapped_bytes {}\n\
         # TYPE aikv_jemalloc_retained_bytes gauge\n\
         aikv_jemalloc_retained_bytes {}\n\
         # TYPE aikv_jemalloc_metadata_bytes gauge\n\
         aikv_jemalloc_metadata_bytes {}\n",
        read(tikv_jemalloc_ctl::stats::allocated::read()),
        read(tikv_jemalloc_ctl::stats::active::read()),
        read(tikv_jemalloc_ctl::stats::resident::read()),
        read(tikv_jemalloc_ctl::stats::mapped::read()),
        read(tikv_jemalloc_ctl::stats::retained::read()),
        read(tikv_jemalloc_ctl::stats::metadata::read()),
    );
}

fn write_server_and_traffic(out: &mut String, ctx: &ServerContext, snap: &MetricsSnapshot) {
    let uptime = ctx.runtime.start_instant.elapsed().as_secs();
    let rss = read_process_rss_bytes();
    let cpu = read_process_cpu_times();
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
         # TYPE aikv_process_cpu_seconds_total counter\n\
         aikv_process_cpu_seconds_total{{mode=\"sys\"}} {:.6}\n\
         aikv_process_cpu_seconds_total{{mode=\"user\"}} {:.6}\n\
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
        cpu.sys,
        cpu.user,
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

fn write_histogram(out: &mut String, name: &str, label_prefix: &str, h: &HistogramSnapshot) {
    let mut acc = 0u64;
    for (i, &bound) in HISTOGRAM_BOUNDS_US.iter().enumerate() {
        acc = acc.saturating_add(h.buckets[i]);
        let _ = writeln!(out, "{name}_bucket{{{label_prefix}le=\"{bound}\"}} {acc}");
    }
    let trimmed = label_prefix.trim_end_matches(',');
    let _ = write!(
        out,
        "{name}_bucket{{{label_prefix}le=\"+Inf\"}} {}\n\
         {name}_sum{{{trimmed}}} {}\n\
         {name}_count{{{trimmed}}} {}\n",
        h.count, h.sum_us, h.count,
    );
}

fn write_command_and_error_stats(out: &mut String, snap: &MetricsSnapshot) {
    let _ = write!(
        out,
        "# TYPE aikv_cmd_calls_total counter\n\
         # TYPE aikv_cmd_failed_calls_total counter\n\
         # TYPE aikv_cmd_duration_us histogram\n"
    );
    for meta in all_commands() {
        let Some(cs) = snap.cmd_stats.get(meta.id as usize) else {
            continue;
        };
        if cs.calls == 0 {
            continue;
        }
        let cmd = meta.name.to_ascii_lowercase();
        let _ = write!(
            out,
            "aikv_cmd_calls_total{{cmd=\"{cmd}\"}} {}\n\
             aikv_cmd_failed_calls_total{{cmd=\"{cmd}\"}} {}\n",
            cs.calls, cs.failed_calls,
        );
        write_histogram(
            out,
            "aikv_cmd_duration_us",
            &format!("cmd=\"{cmd}\","),
            &cs.duration,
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
         # TYPE aidb_wal_bytes gauge\n\
         aidb_wal_bytes {}\n\
         # TYPE aidb_wal_files gauge\n\
         aidb_wal_files {}\n\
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
         # TYPE aidb_block_cache_high_pri_hits_total counter\n\
         aidb_block_cache_high_pri_hits_total {}\n\
         # TYPE aidb_block_cache_high_pri_misses_total counter\n\
         aidb_block_cache_high_pri_misses_total {}\n\
         # TYPE aidb_block_cache_data_hits_total counter\n\
         aidb_block_cache_data_hits_total {}\n\
         # TYPE aidb_block_cache_data_misses_total counter\n\
         aidb_block_cache_data_misses_total {}\n\
         # TYPE aidb_table_cache_hits_total counter\n\
         aidb_table_cache_hits_total {}\n\
         # TYPE aidb_table_cache_misses_total counter\n\
         aidb_table_cache_misses_total {}\n\
         # TYPE aidb_table_cache_entries gauge\n\
         aidb_table_cache_entries {}\n\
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
         # TYPE aidb_tombstone_compactions_total counter\n\
         aidb_tombstone_compactions_total {}\n\
         # TYPE aidb_periodic_compactions_total counter\n\
         aidb_periodic_compactions_total {}\n\
         # TYPE aidb_trivial_moves_total counter\n\
         aidb_trivial_moves_total {}\n\
         # TYPE aidb_background_errors gauge\n\
         aidb_background_errors {}\n\
         # TYPE aidb_snapshots gauge\n\
         aidb_snapshots {}\n",
        st.logical_write_bytes,
        st.wal_written_bytes,
        sm.total_wal_bytes,
        sm.wal_file_count,
        st.flush_written_bytes,
        st.compaction_written_bytes,
        st.compaction_read_bytes,
        db.block_cache_usage_bytes(),
        bc.hits,
        bc.misses,
        st.block_cache_evictions,
        st.block_cache_high_pri_hits,
        st.block_cache_high_pri_misses,
        st.block_cache_data_hits,
        st.block_cache_data_misses,
        tc.hits,
        tc.misses,
        db.table_cache_entries(),
        st.bloom_useful,
        st.bloom_false_positive,
        db.write_buffer_manager_used_bytes(),
        sm.num_running_flushes,
        sm.num_running_compactions,
        sm.flush_count,
        sm.compaction_count,
        st.tombstone_compactions,
        st.periodic_compactions,
        st.trivial_moves,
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
         # TYPE aidb_write_stall_duration_us histogram\n"
    );
    for (kind, name) in STALL_KINDS {
        let idx = kind as usize;
        let _ = writeln!(
            out,
            "aidb_write_stall_count_total{{kind=\"{name}\"}} {}",
            st.write_stall_counts[idx],
        );
        write_histogram(
            out,
            "aidb_write_stall_duration_us",
            &format!("kind=\"{name}\","),
            &st.write_stall_durations[idx],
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

    const DB_OPS: [(DbOp, &str); 10] = [
        (DbOp::Get, "get"),
        (DbOp::MultiGet, "multi_get"),
        (DbOp::KeyExists, "key_exists"),
        (DbOp::Put, "put"),
        (DbOp::Delete, "delete"),
        (DbOp::DeleteRange, "delete_range"),
        (DbOp::Merge, "merge"),
        (DbOp::WriteBatch, "write_batch"),
        (DbOp::Snapshot, "snapshot"),
        (DbOp::Iter, "iter"),
    ];
    let _ = write!(
        out,
        "# TYPE aidb_db_op_count_total counter\n\
         # TYPE aidb_db_op_duration_us histogram\n"
    );
    for (op, name) in DB_OPS {
        let idx = op as usize;
        let _ = writeln!(
            out,
            "aidb_db_op_count_total{{op=\"{name}\"}} {}",
            st.op_counts[idx],
        );
        write_histogram(
            out,
            "aidb_db_op_duration_us",
            &format!("op=\"{name}\","),
            &st.op_durations[idx],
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
        let is_leader = u8::from(summary.meta_raft_role.eq_ignore_ascii_case("leader"));
        let queue = ctx.backend.cluster_write_queue_stats();
        let _ = write!(
            out,
            "# TYPE aikv_cluster_route_version gauge\n\
             aikv_cluster_route_version {}\n\
             # TYPE aikv_cluster_meta_raft_is_leader gauge\n\
             aikv_cluster_meta_raft_is_leader {is_leader}\n\
             # TYPE aikv_cluster_groups gauge\n\
             aikv_cluster_groups{{role=\"total\"}} {}\n\
             aikv_cluster_groups{{role=\"leader\"}} {}\n\
             aikv_cluster_groups{{role=\"follower\"}} {}\n\
             # TYPE aikv_cluster_migration_active gauge\n\
             aikv_cluster_migration_active {}\n\
             # TYPE aikv_cluster_pending_membership_changes gauge\n\
             aikv_cluster_pending_membership_changes {}\n\
             # TYPE aikv_cluster_write_queue_depth gauge\n\
             aikv_cluster_write_queue_depth {}\n\
             # TYPE aikv_cluster_write_queue_bytes gauge\n\
             aikv_cluster_write_queue_bytes {}\n\
             # TYPE aikv_cluster_write_queue_in_flight gauge\n\
             aikv_cluster_write_queue_in_flight {}\n\
             # TYPE aikv_cluster_batcher_flushes_total counter\n\
             aikv_cluster_batcher_flushes_total {}\n\
             # TYPE aikv_cluster_batcher_entries_total counter\n\
             aikv_cluster_batcher_entries_total {}\n\
             # TYPE aidb_raft_log_sst_bytes gauge\n\
             aidb_raft_log_sst_bytes {}\n\
             # TYPE aidb_raft_log_memtable_bytes gauge\n\
             aidb_raft_log_memtable_bytes {raft_mem}\n\
             # TYPE aidb_raft_log_block_cache_usage_bytes gauge\n\
             aidb_raft_log_block_cache_usage_bytes {}\n\
             # TYPE aidb_raft_log_write_buffer_used_bytes gauge\n\
             aidb_raft_log_write_buffer_used_bytes {}\n\
             # TYPE aidb_raft_log_wal_written_bytes_total counter\n\
             aidb_raft_log_wal_written_bytes_total {}\n\
             # TYPE aidb_raft_log_wal_bytes gauge\n\
             aidb_raft_log_wal_bytes {}\n\
             # TYPE aidb_raft_log_wal_files gauge\n\
             aidb_raft_log_wal_files {}\n\
             # TYPE aidb_raft_log_write_stall_count_total counter\n\
             aidb_raft_log_write_stall_count_total {}\n\
             # TYPE aikv_raft_log_group_cache_entries gauge\n\
             aikv_raft_log_group_cache_entries {}\n\
             # TYPE aikv_raft_log_group_cache_bytes gauge\n\
             aikv_raft_log_group_cache_bytes {}\n",
            summary.route_version,
            summary.groups_total,
            summary.leader_groups,
            summary.follower_groups,
            u8::from(summary.migration_active),
            summary.pending_membership_changes,
            queue.map_or(0, |q| q.depth),
            queue.map_or(0, |q| q.bytes),
            queue.map_or(0, |q| q.in_flight),
            summary.batcher_flushes,
            summary.batcher_entries,
            summary.raft_log.storage.total_sst_bytes,
            summary.raft_log.block_cache_usage_bytes,
            summary.raft_log.write_buffer_manager_used_bytes,
            summary.raft_log.wal_written_bytes,
            summary.raft_log.storage.total_wal_bytes,
            summary.raft_log.storage.wal_file_count,
            summary.raft_log.write_stall_count,
            summary.raft_log.group_cache_entries,
            summary.raft_log.group_cache_bytes,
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
        assert!(
            metrics.contains("aidb_write_stall_duration_us_bucket{kind=\"memtable\",le=\"+Inf\"}")
        );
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
}
