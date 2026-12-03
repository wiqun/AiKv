//! `INFO` 命令分段格式化, 汇总 `ServerMetrics` 延迟分位与 `DataDB` 存储引擎统计.

use std::fmt::Write;
use std::sync::Arc;

use aidb::common::{DbOp, HistogramSnapshot, WriteStallKind};
use bytes::Bytes;

use crate::common::{AiKvConfig, MetricOp, MetricsSnapshot, ServerMetrics, is_bitfield_lsb_first};
use crate::protocol::RespValue;
use crate::server::backend::ExecutionBackend;

#[derive(Default)]
struct InfoSections {
    server: bool,
    clients: bool,
    memory: bool,
    stats: bool,
    latency: bool,
    storage: bool,
    cluster: bool,
    keyspace: bool,
}

impl InfoSections {
    fn all() -> Self {
        Self {
            server: true,
            clients: true,
            memory: true,
            stats: true,
            latency: true,
            storage: true,
            cluster: true,
            keyspace: true,
        }
    }

    fn from_args(args: &[Bytes]) -> Self {
        if args.is_empty() {
            return Self::all();
        }
        let mut out = Self::default();
        for arg in args {
            let token = String::from_utf8_lossy(arg).to_ascii_lowercase();
            match token.as_str() {
                "all" | "default" | "everything" => return Self::all(),
                "server" => out.server = true,
                "clients" => out.clients = true,
                "memory" => out.memory = true,
                "stats" => out.stats = true,
                "latency" => out.latency = true,
                "storage" => out.storage = true,
                "cluster" => out.cluster = true,
                "keyspace" => out.keyspace = true,
                _ => {}
            }
        }
        out
    }
}

pub(crate) fn handle_info(
    cfg: &AiKvConfig,
    backend: &Arc<dyn ExecutionBackend>,
    metrics: &Arc<ServerMetrics>,
    args: &[Bytes],
) -> RespValue {
    let sec = InfoSections::from_args(args);
    let snap = metrics.snapshot();
    let mut out = String::with_capacity(2048);

    if sec.server {
        write_server_section(&mut out);
    }
    if sec.clients {
        write_clients_section(&mut out, &snap);
    }
    if sec.memory {
        write_memory_section(&mut out);
    }
    if sec.stats {
        write_stats_section(&mut out, backend, &snap);
    }
    if sec.latency {
        write_latency_section(&mut out, &snap);
    }
    if sec.storage {
        write_storage_section(&mut out, backend);
    }
    if sec.cluster {
        let enabled = u8::from(cfg.cluster.enabled && backend.is_cluster_enabled());
        let _ = write!(out, "# Cluster\r\ncluster_enabled:{enabled}\r\n");
    }
    if sec.keyspace {
        let _ = write!(out, "# Keyspace\r\ndb0:keys=0\r\n");
    }
    RespValue::BulkString(Some(Bytes::from(out)))
}

fn write_server_section(out: &mut String) {
    let lsb = if is_bitfield_lsb_first() {
        "lsb"
    } else {
        "msb"
    };
    let _ = write!(
        out,
        "# Server\r\naikv_version:{}\r\nbitfield_mode:{lsb}\r\n",
        env!("CARGO_PKG_VERSION"),
    );
}

fn write_clients_section(out: &mut String, snap: &MetricsSnapshot) {
    let _ = write!(
        out,
        "# Clients\r\nconnected_clients:{}\r\ntotal_connections_received:{}\r\n",
        snap.active_connections, snap.total_connections,
    );
}

fn write_memory_section(out: &mut String) {
    let rss = read_process_rss_bytes();
    let human = format_bytes_human(rss);
    let _ = write!(
        out,
        "# Memory\r\nused_memory_rss:{rss}\r\nused_memory_rss_human:{human}\r\n"
    );
}

fn read_process_rss_bytes() -> u64 {
    #[cfg(target_os = "linux")]
    {
        let Ok(status) = std::fs::read_to_string("/proc/self/status") else {
            return 0;
        };
        for line in status.lines() {
            if let Some(rest) = line.strip_prefix("VmRSS:") {
                let kb = rest
                    .split_whitespace()
                    .next()
                    .and_then(|s| s.parse::<u64>().ok())
                    .unwrap_or(0);
                return kb.saturating_mul(1024);
            }
        }
        0
    }
    #[cfg(not(target_os = "linux"))]
    {
        0
    }
}

fn format_bytes_human(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    let b = bytes as f64;
    if bytes < 1024 {
        format!("{bytes}B")
    } else if b < MIB {
        format!("{:.2}K", b / KIB)
    } else if b < GIB {
        format!("{:.2}M", b / MIB)
    } else {
        format!("{:.2}G", b / GIB)
    }
}

fn write_stats_section(
    out: &mut String,
    backend: &Arc<dyn ExecutionBackend>,
    snap: &MetricsSnapshot,
) {
    let cache = backend.data_db().block_cache_stats();
    let _ = write!(
        out,
        "# Stats\r\ntotal_commands_processed:{}\r\ntotal_errors:{}\r\n\
         read_commands:{}\r\nwrite_commands:{}\r\nscript_commands:{}\r\n\
         atom_exec_commands:{}\r\npubsub_commands:{}\r\ncluster_admin_commands:{}\r\n\
         eval_cache_hits:{}\r\neval_cache_misses:{}\r\n\
         block_cache_hits:{}\r\nblock_cache_misses:{}\r\n\
         cross_slot_rejects:{}\r\nredirect_moved:{}\r\nredirect_ask:{}\r\npubsub_published:{}\r\n",
        snap.total_commands,
        snap.total_errors,
        snap.op_counts[MetricOp::Read as usize],
        snap.op_counts[MetricOp::Write as usize],
        snap.op_counts[MetricOp::Script as usize],
        snap.op_counts[MetricOp::AtomExec as usize],
        snap.op_counts[MetricOp::PubSub as usize],
        snap.op_counts[MetricOp::ClusterAdmin as usize],
        snap.eval_cache_hits,
        snap.eval_cache_misses,
        cache.hits,
        cache.misses,
        snap.cross_slot_rejects,
        snap.redirect_moved,
        snap.redirect_ask,
        snap.pubsub_published,
    );
}

fn write_latency_section(out: &mut String, snap: &MetricsSnapshot) {
    const OPS: [(MetricOp, &str); 6] = [
        (MetricOp::Read, "read"),
        (MetricOp::Write, "write"),
        (MetricOp::Script, "script"),
        (MetricOp::AtomExec, "atom_exec"),
        (MetricOp::PubSub, "pubsub"),
        (MetricOp::ClusterAdmin, "cluster_admin"),
    ];
    let _ = write!(out, "# Latency\r\n");
    for (op, name) in OPS {
        let h = &snap.op_durations[op as usize];
        let avg = h.sum_us.checked_div(h.count).unwrap_or(0);
        let _ = write!(
            out,
            "cmd_latency_{name}:count={},avg_us={avg},p50_us={},p95_us={},p99_us={},max_us={}\r\n",
            h.count,
            h.percentile(50.0),
            h.percentile(95.0),
            h.percentile(99.0),
            h.max_us,
        );
    }
}

fn write_storage_section(out: &mut String, backend: &Arc<dyn ExecutionBackend>) {
    let db = backend.data_db();
    let st = db.statistics_snapshot();
    let tc = db.table_cache_stats();
    let _ = write!(
        out,
        "# Storage\r\n\
         block_cache_high_pri_hits:{}\r\nblock_cache_high_pri_misses:{}\r\n\
         block_cache_data_hits:{}\r\nblock_cache_data_misses:{}\r\nblock_cache_evictions:{}\r\n\
         block_cache_usage_bytes:{}\r\nwrite_buffer_manager_used_bytes:{}\r\n\
         table_cache_hits:{}\r\ntable_cache_misses:{}\r\ntable_cache_entries:{}\r\n\
         bloom_useful:{}\r\nbloom_false_positive:{}\r\n\
         logical_write_bytes:{}\r\nwal_written_bytes:{}\r\nflush_written_bytes:{}\r\n\
         compaction_read_bytes:{}\r\ncompaction_written_bytes:{}\r\n\
         tombstone_compactions:{}\r\nperiodic_compactions:{}\r\ntrivial_moves:{}\r\n\
         write_stall_delayed_bytes:{}\r\nwrite_stall_no_slowdown_rejects:{}\r\n\
         recovery_wal_replay_duration_us:{}\r\nrecovery_wal_replayed_bytes:{}\r\n\
         recovery_manifest_duration_us:{}\r\n",
        st.block_cache_high_pri_hits,
        st.block_cache_high_pri_misses,
        st.block_cache_data_hits,
        st.block_cache_data_misses,
        st.block_cache_evictions,
        db.block_cache_usage_bytes(),
        db.write_buffer_manager_used_bytes(),
        tc.hits,
        tc.misses,
        db.table_cache_entries(),
        st.bloom_useful,
        st.bloom_false_positive,
        st.logical_write_bytes,
        st.wal_written_bytes,
        st.flush_written_bytes,
        st.compaction_read_bytes,
        st.compaction_written_bytes,
        st.tombstone_compactions,
        st.periodic_compactions,
        st.trivial_moves,
        st.write_stall_delayed_bytes,
        st.write_stall_no_slowdown_rejects,
        st.recovery_wal_replay_duration_us,
        st.recovery_wal_replayed_bytes,
        st.recovery_manifest_duration_us,
    );
    write_write_stalls(out, &st.write_stall_counts, &st.write_stall_durations);
    write_db_ops(out, &st.op_counts, &st.op_durations);
}

fn write_write_stalls(out: &mut String, counts: &[u64; 4], durs: &[HistogramSnapshot; 4]) {
    const KINDS: [(WriteStallKind, &str); 4] = [
        (WriteStallKind::MemTable, "memtable"),
        (WriteStallKind::L0Files, "l0_files"),
        (
            WriteStallKind::PendingCompactionBytes,
            "pending_compaction_bytes",
        ),
        (WriteStallKind::WriteBufferManager, "write_buffer_manager"),
    ];
    for (kind, name) in KINDS {
        let idx = kind as usize;
        let h = &durs[idx];
        let avg = h.sum_us.checked_div(h.count).unwrap_or(0);
        let _ = write!(
            out,
            "write_stall_{name}:count={},avg_us={avg},p99_us={},max_us={}\r\n",
            counts[idx],
            h.percentile(99.0),
            h.max_us,
        );
    }
}

fn write_db_ops(out: &mut String, counts: &[u64; 9], durs: &[HistogramSnapshot; 9]) {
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
    for (op, name) in DB_OPS {
        let idx = op as usize;
        let h = &durs[idx];
        let avg = h.sum_us.checked_div(h.count).unwrap_or(0);
        let _ = write!(
            out,
            "db_op_{name}:count={},avg_us={avg},p50_us={},p99_us={},max_us={}\r\n",
            counts[idx],
            h.percentile(50.0),
            h.percentile(99.0),
            h.max_us,
        );
    }
}
