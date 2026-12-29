//! 12 个 Redis/Kvrocks 标准分段格式化.

use std::fmt::Write;
use std::sync::atomic::Ordering;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::common::{ALL_ERROR_KINDS, MetricsSnapshot, all_commands, is_bitfield_lsb_first};
use crate::server::dispatcher::ServerContext;
use crate::server::info::sys::{
    format_bytes_human, mem_allocator_name, multiplexing_api_name, read_cgroup_memory_bytes,
    read_executable_path, read_os_string, read_process_cpu_times, read_process_rss_bytes,
    read_process_rss_peak_bytes, read_total_system_memory_bytes,
};

const REDIS_COMPAT_VERSION: &str = "8.12.0";

pub(super) fn write_server_section(out: &mut String, ctx: &ServerContext) {
    let mode = if ctx.config.cluster.enabled && ctx.backend.is_cluster_enabled() {
        "cluster"
    } else {
        "standalone"
    };
    let lsb = if is_bitfield_lsb_first() {
        "lsb"
    } else {
        "msb"
    };
    let arch_bits = usize::BITS;
    let uptime_sec = ctx.runtime.start_instant.elapsed().as_secs();
    let uptime_days = uptime_sec / 86_400;
    let now_usec = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_micros() as u64);

    let _ = write!(
        out,
        "# Server\r\n\
         aikv_version:{}\r\n\
         redis_version:{REDIS_COMPAT_VERSION}\r\n\
         aidb_version:{}\r\n\
         aikv_git_sha1:{}\r\n\
         redis_mode:{mode}\r\n\
         aikv_mode:{mode}\r\n\
         bitfield_mode:{lsb}\r\n\
         os:{}\r\n\
         arch_bits:{arch_bits}\r\n\
         multiplexing_api:{}\r\n\
         process_id:{}\r\n\
         run_id:{}\r\n\
         tcp_port:{}\r\n\
         server_time_usec:{now_usec}\r\n\
         uptime_in_seconds:{uptime_sec}\r\n\
         uptime_in_days:{uptime_days}\r\n\
         executable:{}\r\n\
         config_file:{}\r\n",
        env!("CARGO_PKG_VERSION"),
        aidb::VERSION,
        env!("AIKV_GIT_SHA1"),
        read_os_string(),
        multiplexing_api_name(),
        std::process::id(),
        ctx.runtime.run_id,
        ctx.runtime.tcp_port,
        read_executable_path(),
        ctx.runtime.config_file,
    );
}

pub(super) fn write_clients_section(out: &mut String, ctx: &ServerContext, snap: &MetricsSnapshot) {
    let (_, _, pubsub_clients) = ctx.pubsub.info_stats();
    let _ = write!(
        out,
        "# Clients\r\n\
         connected_clients:{}\r\n\
         maxclients:{}\r\n\
         blocked_clients:0\r\n\
         pubsub_clients:{pubsub_clients}\r\n",
        snap.active_connections, ctx.config.server.max_clients,
    );
}

pub(super) fn write_memory_section(out: &mut String, ctx: &ServerContext) {
    let rss = read_process_rss_bytes();
    let peak = read_process_rss_peak_bytes()
        .max(rss)
        .max(ctx.runtime.peak_rss_bytes.load(Ordering::Relaxed));
    let lua_mem = ctx.scripts.used_memory_bytes() as u64;
    let cached_scripts = ctx.scripts.cached_script_count();
    let total_sys = read_total_system_memory_bytes();
    let cgroup_mem = read_cgroup_memory_bytes();

    let _ = write!(
        out,
        "# Memory\r\n\
         used_memory_rss:{rss}\r\n\
         used_memory_rss_human:{}\r\n\
         used_memory_peak:{peak}\r\n\
         used_memory_peak_human:{}\r\n\
         used_memory_startup:{}\r\n\
         used_memory_lua:{lua_mem}\r\n\
         used_memory_lua_human:{}\r\n\
         used_memory_cgroup:{cgroup_mem}\r\n\
         used_memory_cgroup_human:{}\r\n\
         number_of_cached_scripts:{cached_scripts}\r\n\
         total_system_memory:{total_sys}\r\n\
         total_system_memory_human:{}\r\n\
         mem_allocator:{}\r\n",
        format_bytes_human(rss),
        format_bytes_human(peak),
        ctx.runtime.startup_rss_bytes,
        format_bytes_human(lua_mem),
        format_bytes_human(cgroup_mem),
        format_bytes_human(total_sys),
        mem_allocator_name(),
    );
}

pub(super) fn write_persistence_section(out: &mut String, ctx: &ServerContext) {
    let p = &ctx.runtime.persistence;
    let in_prog = u8::from(p.in_progress.load(Ordering::Acquire));
    let last_time = p.last_time_sec.load(Ordering::Relaxed);
    let last_status = if p.last_status_ok.load(Ordering::Relaxed) {
        "ok"
    } else {
        "err"
    };
    let last_dur = p.last_duration_sec.load(Ordering::Relaxed);
    let sync_wal = u8::from(ctx.config.storage.sync_wal);

    let _ = write!(
        out,
        "# Persistence\r\n\
         loading:0\r\n\
         bgsave_in_progress:{in_prog}\r\n\
         last_bgsave_time:{last_time}\r\n\
         last_bgsave_status:{last_status}\r\n\
         last_bgsave_time_sec:{last_dur}\r\n\
         sync_wal:{sync_wal}\r\n",
    );
}

pub(super) fn write_stats_section(out: &mut String, ctx: &ServerContext, snap: &MetricsSnapshot) {
    let (channels, patterns, _) = ctx.pubsub.info_stats();
    let _ = write!(
        out,
        "# Stats\r\n\
         total_connections_received:{}\r\n\
         total_commands_processed:{}\r\n\
         instantaneous_ops_per_sec:{}\r\n\
         total_net_input_bytes:{}\r\n\
         total_net_output_bytes:{}\r\n\
         instantaneous_input_kbps:{:.2}\r\n\
         instantaneous_output_kbps:{:.2}\r\n\
         rejected_connections:{}\r\n\
         keyspace_hits:{}\r\n\
         keyspace_misses:{}\r\n\
         pubsub_channels:{channels}\r\n\
         pubsub_patterns:{patterns}\r\n\
         pubsub_published:{}\r\n\
         total_error_replies:{}\r\n\
         eval_cache_hits:{}\r\n\
         eval_cache_misses:{}\r\n\
         script_key_warnings:{}\r\n\
         script_key_rejects:{}\r\n\
         cross_slot_rejects:{}\r\n\
         redirect_moved:{}\r\n\
         redirect_ask:{}\r\n",
        snap.total_connections,
        snap.total_commands,
        snap.instantaneous_ops_per_sec,
        snap.net_input_bytes,
        snap.net_output_bytes,
        snap.instantaneous_input_kbps,
        snap.instantaneous_output_kbps,
        snap.rejected_connections,
        snap.keyspace_hits,
        snap.keyspace_misses,
        snap.pubsub_published,
        snap.total_errors,
        snap.eval_cache_hits,
        snap.eval_cache_misses,
        snap.script_key_warnings,
        snap.script_key_rejects,
        snap.cross_slot_rejects,
        snap.redirect_moved,
        snap.redirect_ask,
    );
}

pub(super) fn write_replication_section(out: &mut String) {
    let _ = write!(
        out,
        "# Replication\r\nrole:master\r\nconnected_slaves:0\r\n"
    );
}

pub(super) fn write_cpu_section(out: &mut String) {
    let c = read_process_cpu_times();
    let _ = write!(
        out,
        "# CPU\r\n\
         used_cpu_sys:{:.6}\r\n\
         used_cpu_user:{:.6}\r\n\
         used_cpu_sys_children:{:.6}\r\n\
         used_cpu_user_children:{:.6}\r\n",
        c.sys, c.user, c.sys_children, c.user_children,
    );
}

pub(super) fn write_commandstats_section(out: &mut String, snap: &MetricsSnapshot) {
    let _ = write!(out, "# Commandstats\r\n");
    for meta in all_commands() {
        let Some(cs) = snap.cmd_stats.get(meta.id as usize) else {
            continue;
        };
        if cs.calls == 0 {
            continue;
        }
        let avg = (cs.duration.sum_us as f64) / (cs.calls as f64);
        let lower = meta.name.to_ascii_lowercase();
        let _ = write!(
            out,
            "cmdstat_{lower}:calls={},usec={},usec_per_call={avg:.2},failed_calls={}\r\n",
            cs.calls, cs.duration.sum_us, cs.failed_calls,
        );
    }
}

pub(super) fn write_latencystats_section(out: &mut String, snap: &MetricsSnapshot) {
    let _ = write!(out, "# Latencystats\r\n");
    for meta in all_commands() {
        let Some(cs) = snap.cmd_stats.get(meta.id as usize) else {
            continue;
        };
        if cs.calls == 0 {
            continue;
        }
        let lower = meta.name.to_ascii_lowercase();
        let d = &cs.duration;
        let _ = write!(
            out,
            "latency_percentiles_usec_{lower}:p50={},p95={},p99={},p99.9={},max={}\r\n",
            d.percentile(50.0),
            d.percentile(95.0),
            d.percentile(99.0),
            d.percentile(99.9),
            d.max_us,
        );
    }
}

pub(super) fn write_errorstats_section(out: &mut String, snap: &MetricsSnapshot) {
    let _ = write!(out, "# Errorstats\r\n");
    for kind in ALL_ERROR_KINDS {
        let cnt = snap.error_counts[kind as usize];
        if cnt > 0 {
            let _ = write!(out, "errorstat_{}:count={cnt}\r\n", kind.as_str());
        }
    }
}

pub(super) fn write_cluster_section(out: &mut String, ctx: &ServerContext) {
    let enabled = u8::from(ctx.config.cluster.enabled && ctx.backend.is_cluster_enabled());
    let _ = write!(out, "# Cluster\r\ncluster_enabled:{enabled}\r\n");
    if let Some(s) = ctx.backend.cluster_info_summary() {
        let _ = write!(
            out,
            "cluster_node_id:{}\r\n\
             route_version:{}\r\n\
             meta_raft_role:{}\r\n\
             raft_groups_total:{}\r\n\
             raft_leader_groups:{}\r\n\
             raft_follower_groups:{}\r\n\
             raft_witness_groups:{}\r\n\
             raft_migration_active:{}\r\n\
             raft_pending_membership_changes:{}\r\n\
             raft_batcher_flushes:{}\r\n\
             raft_batcher_entries:{}\r\n",
            s.node_id,
            s.route_version,
            s.meta_raft_role,
            s.groups_total,
            s.leader_groups,
            s.follower_groups,
            s.witness_groups,
            u8::from(s.migration_active),
            s.pending_membership_changes,
            s.batcher_flushes,
            s.batcher_entries,
        );
    }
}

pub(super) fn write_keyspace_section(out: &mut String, ctx: &ServerContext) {
    let ks = ctx.engine.keyspace_scan_snapshot();
    let sm = ctx.backend.data_db().storage_metrics();
    let _ = write!(
        out,
        "# Keyspace\r\n\
         last_dbsize_scan_timestamp:{}\r\n\
         db0:keys={},expires={},avg_ttl={}\r\n\
         sequence:{}\r\n\
         used_db_size:{}\r\n",
        ks.scanned_at_sec,
        ks.keys,
        ks.expires,
        ks.avg_ttl_ms,
        sm.latest_sequence,
        sm.total_sst_bytes,
    );
}
