//! `# AiDb` 引擎专属分段格式化 (对齐 Kvrocks `# RocksDB` 并支持集群 `RaftLogDB`).

use std::fmt::Write;

use aidb::StorageMetrics;
use aidb::common::{DbOp, HistogramSnapshot, WriteStallKind};

use crate::server::dispatcher::ServerContext;

pub(super) fn write_aidb_section(out: &mut String, ctx: &ServerContext) {
    let db = ctx.backend.data_db();
    let st = db.statistics_snapshot();
    let sm = db.storage_metrics();
    let bc = db.block_cache_stats();
    let tc = db.table_cache_stats();
    let hc = db.hot_cache_stats();
    let io = db.io_runtime();
    let ios = io.stats();
    let io_ratio = if ios.requested_bytes > 0 {
        ios.aligned_bytes as f64 / ios.requested_bytes as f64
    } else {
        0.0
    };
    let (all_mem_tables, cur_mem_tables, num_immutable_tables) = sum_memtable_stats(&sm);

    let _ = write!(
        out,
        "# AiDb\r\n\
         block_cache_usage_bytes:{}\r\n\
         block_cache_hits:{}\r\n\
         block_cache_misses:{}\r\n\
         block_cache_high_pri_hits:{}\r\n\
         block_cache_high_pri_misses:{}\r\n\
         block_cache_data_hits:{}\r\n\
         block_cache_data_misses:{}\r\n\
         block_cache_evictions:{}\r\n\
         write_buffer_manager_used_bytes:{}\r\n\
         table_cache_hits:{}\r\n\
         table_cache_misses:{}\r\n\
         table_cache_entries:{}\r\n\
         hot_cache_bytes:{}\r\n\
         hot_cache_entries:{}\r\n\
         hot_cache_hits:{}\r\n\
         hot_cache_misses:{}\r\n\
         hot_cache_evictions:{}\r\n\
         hot_cache_invalidations:{}\r\n\
         hot_cache_skipped_large:{}\r\n\
         hot_cache_skipped_epoch:{}\r\n\
         hot_cache_skipped_admission:{}\r\n\
         io_backend:{}\r\n\
         io_effective_backend:{}\r\n\
         io_queue_depth:{}\r\n\
         io_batch_read_calls:{}\r\n\
         io_batch_read_requests:{}\r\n\
         io_batch_read_max_spans:{}\r\n\
         io_direct_open_successes:{}\r\n\
         io_direct_open_fallbacks:{}\r\n\
         io_direct_read_fallbacks:{}\r\n\
         io_uring_fallbacks:{}\r\n\
         io_uring_batches:{}\r\n\
         io_uring_requests:{}\r\n\
         io_read_requested_bytes:{}\r\n\
         io_read_aligned_bytes:{}\r\n\
         io_read_amplification:{io_ratio:.3}\r\n\
         all_mem_tables:{all_mem_tables}\r\n\
         cur_mem_tables:{cur_mem_tables}\r\n\
         num_immutable_tables:{num_immutable_tables}\r\n\
         snapshots:{}\r\n\
         num_running_flushes:{}\r\n\
         num_running_compactions:{}\r\n\
         flush_count:{}\r\n\
         compaction_count:{}\r\n\
         num_background_errors:{}\r\n\
         bloom_useful:{}\r\n\
         bloom_false_positive:{}\r\n\
         logical_write_bytes:{}\r\n\
         wal_written_bytes:{}\r\n\
         wal_bytes:{}\r\n\
         wal_files:{}\r\n\
         flush_written_bytes:{}\r\n\
         compaction_read_bytes:{}\r\n\
         compaction_written_bytes:{}\r\n\
         tombstone_compactions:{}\r\n\
         periodic_compactions:{}\r\n\
         trivial_moves:{}\r\n\
         write_stall_delayed_bytes:{}\r\n\
         write_stall_no_slowdown_rejects:{}\r\n\
         recovery_wal_replay_duration_us:{}\r\n\
         recovery_wal_replayed_bytes:{}\r\n\
         recovery_manifest_duration_us:{}\r\n",
        db.block_cache_usage_bytes(),
        bc.hits,
        bc.misses,
        st.block_cache_high_pri_hits,
        st.block_cache_high_pri_misses,
        st.block_cache_data_hits,
        st.block_cache_data_misses,
        st.block_cache_evictions,
        db.write_buffer_manager_used_bytes(),
        tc.hits,
        tc.misses,
        db.table_cache_entries(),
        hc.bytes,
        hc.entries,
        hc.hits,
        hc.misses,
        hc.evictions,
        hc.invalidations,
        hc.skipped_large,
        hc.skipped_epoch,
        hc.skipped_admission,
        io.backend_name(),
        io.effective_name(),
        io.queue_depth(),
        ios.batch_read_calls,
        ios.batch_read_requests,
        ios.batch_read_max_spans,
        ios.direct_open_successes,
        ios.direct_open_fallbacks,
        ios.direct_read_fallbacks,
        ios.io_uring_fallbacks,
        ios.io_uring_batches,
        ios.io_uring_requests,
        ios.requested_bytes,
        ios.aligned_bytes,
        sm.num_snapshots,
        sm.num_running_flushes,
        sm.num_running_compactions,
        sm.flush_count,
        sm.compaction_count,
        u8::from(sm.has_background_error),
        st.bloom_useful,
        st.bloom_false_positive,
        st.logical_write_bytes,
        st.wal_written_bytes,
        sm.total_wal_bytes,
        sm.wal_file_count,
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

    write_cf_metrics(out, &sm);
    write_write_stalls(out, &st.write_stall_counts, &st.write_stall_durations);
    write_db_ops(out, &st.op_counts, &st.op_durations);

    if let Some(summary) = ctx.backend.cluster_info_summary() {
        write_raft_log_metrics(out, &summary.raft_log);
    }
}

fn sum_memtable_stats(sm: &StorageMetrics) -> (u64, u64, usize) {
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

fn write_cf_metrics(out: &mut String, sm: &StorageMetrics) {
    for cf in &sm.column_families {
        let levels = format_levels_array(&cf.levels);
        let _ = write!(
            out,
            "estimate_keys[{}]:{}\r\n\
             num_files_at_level[{}]:{levels}\r\n\
             sst_bytes[{}]:{}\r\n\
             estimate_pending_compaction_bytes[{}]:{}\r\n",
            cf.name,
            cf.estimate_num_keys,
            cf.name,
            cf.name,
            cf.total_sst_bytes,
            cf.name,
            cf.pending_compaction_bytes,
        );
    }
}

fn format_levels_array(levels: &[aidb::CfLevelMetrics]) -> String {
    let mut s = String::from("[");
    for (idx, l) in levels.iter().enumerate() {
        if idx > 0 {
            s.push(',');
        }
        let _ = write!(s, "{}", l.file_count);
    }
    s.push(']');
    s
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

fn write_db_ops(out: &mut String, counts: &[u64; 10], durs: &[HistogramSnapshot; 10]) {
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

fn write_raft_log_metrics(out: &mut String, rl: &crate::cluster::RaftLogMetrics) {
    let (mem_bytes, _, _) = sum_memtable_stats(&rl.storage);
    let levels = rl
        .storage
        .column_families
        .first()
        .map_or_else(|| "[]".to_string(), |cf| format_levels_array(&cf.levels));
    let _ = write!(
        out,
        "raft_log_sst_bytes:{}\r\n\
         raft_log_mem_tables:{mem_bytes}\r\n\
         raft_log_num_files_at_level:{levels}\r\n\
         raft_log_block_cache_usage:{}\r\n\
         raft_log_write_buffer_used_bytes:{}\r\n\
         raft_log_wal_written_bytes:{}\r\n\
         raft_log_wal_bytes:{}\r\n\
         raft_log_wal_files:{}\r\n\
         raft_log_write_stall_count:{}\r\n\
         raft_durable_flush_batches:{}\r\n\
         raft_durable_flush_failures:{}\r\n\
         raft_durable_pending_purges:{}\r\n\
         raft_durable_applied_lag_max:{}\r\n\
         raft_sync_log:{}\r\n\
         raft_log_async_sync_interval_ms:{}\r\n\
         raft_log_meta_forced_syncs:{}\r\n\
         raft_log_unsynced_append_batches:{}\r\n\
         raft_log_async_sync_count:{}\r\n\
         raft_log_async_sync_failures:{}\r\n",
        rl.storage.total_sst_bytes,
        rl.block_cache_usage_bytes,
        rl.write_buffer_manager_used_bytes,
        rl.wal_written_bytes,
        rl.storage.total_wal_bytes,
        rl.storage.wal_file_count,
        rl.write_stall_count,
        rl.barrier_flush_batches,
        rl.barrier_flush_failures,
        rl.barrier_pending_purges,
        rl.barrier_max_applied_durable_lag,
        u8::from(rl.raft_sync_log),
        rl.raft_log_async_sync_interval_ms,
        rl.meta_forced_syncs,
        rl.unsynced_append_batches,
        rl.async_sync_count,
        rl.async_sync_failures,
    );
}
