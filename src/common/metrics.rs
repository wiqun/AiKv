//! 实例级无锁原子监控指标 (`ServerMetrics`) 与只读快照 (`MetricsSnapshot`).

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use aidb::common::{AtomicHistogram, HistogramSnapshot};
use parking_lot::Mutex;

use crate::common::command_table::COMMAND_COUNT;

/// RESP 错误前缀分类 (固定 13 槽, 对齐 Redis `Errorstats`).
#[repr(usize)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorStatKind {
    Err = 0,
    WrongType = 1,
    CrossSlot = 2,
    Moved = 3,
    Ask = 4,
    TryAgain = 5,
    ClusterDown = 6,
    NoScript = 7,
    BusyKey = 8,
    NoAuth = 9,
    ReadOnly = 10,
    WrongPass = 11,
    NoProto = 12,
}

pub const NUM_ERROR_KINDS: usize = 13;

pub const ALL_ERROR_KINDS: [ErrorStatKind; NUM_ERROR_KINDS] = [
    ErrorStatKind::Err,
    ErrorStatKind::WrongType,
    ErrorStatKind::CrossSlot,
    ErrorStatKind::Moved,
    ErrorStatKind::Ask,
    ErrorStatKind::TryAgain,
    ErrorStatKind::ClusterDown,
    ErrorStatKind::NoScript,
    ErrorStatKind::BusyKey,
    ErrorStatKind::NoAuth,
    ErrorStatKind::ReadOnly,
    ErrorStatKind::WrongPass,
    ErrorStatKind::NoProto,
];

impl ErrorStatKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Err => "ERR",
            Self::WrongType => "WRONGTYPE",
            Self::CrossSlot => "CROSSSLOT",
            Self::Moved => "MOVED",
            Self::Ask => "ASK",
            Self::TryAgain => "TRYAGAIN",
            Self::ClusterDown => "CLUSTERDOWN",
            Self::NoScript => "NOSCRIPT",
            Self::BusyKey => "BUSYKEY",
            Self::NoAuth => "NOAUTH",
            Self::ReadOnly => "READONLY",
            Self::WrongPass => "WRONGPASS",
            Self::NoProto => "NOPROTO",
        }
    }

    pub fn from_resp_error(msg: &str) -> Self {
        let code = msg.split_ascii_whitespace().next().unwrap_or("");
        match code {
            "WRONGTYPE" => Self::WrongType,
            "CROSSSLOT" => Self::CrossSlot,
            "MOVED" => Self::Moved,
            "ASK" => Self::Ask,
            "TRYAGAIN" => Self::TryAgain,
            "CLUSTERDOWN" => Self::ClusterDown,
            "NOSCRIPT" => Self::NoScript,
            "BUSYKEY" => Self::BusyKey,
            "NOAUTH" => Self::NoAuth,
            "READONLY" => Self::ReadOnly,
            "WRONGPASS" => Self::WrongPass,
            "NOPROTO" => Self::NoProto,
            _ => Self::Err,
        }
    }
}

/// 单条命令的累计调用, 失败计数与微秒延迟分布快照.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CommandStatSnapshot {
    pub calls: u64,
    pub failed_calls: u64,
    pub duration: HistogramSnapshot,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct MetricsSnapshot {
    pub active_connections: u64,
    pub total_connections: u64,
    pub rejected_connections: u64,
    pub total_commands: u64,
    pub total_errors: u64,
    pub net_input_bytes: u64,
    pub net_output_bytes: u64,
    pub keyspace_hits: u64,
    pub keyspace_misses: u64,
    pub cross_slot_rejects: u64,
    pub redirect_moved: u64,
    pub redirect_ask: u64,
    pub eval_cache_hits: u64,
    pub eval_cache_misses: u64,
    pub script_key_warnings: u64,
    pub script_key_rejects: u64,
    pub pubsub_published: u64,
    pub instantaneous_ops_per_sec: u64,
    pub instantaneous_input_kbps: f64,
    pub instantaneous_output_kbps: f64,
    pub cmd_stats: Vec<CommandStatSnapshot>,
    pub error_counts: [u64; NUM_ERROR_KINDS],
}

#[repr(align(64))]
#[derive(Debug, Default)]
struct PaddedCmdStat {
    calls: AtomicU64,
    failed_calls: AtomicU64,
    duration: AtomicHistogram,
}

const INST_SAMPLES: usize = 16;

#[derive(Debug, Clone, Copy, Default)]
struct RateSample {
    ts_ms: u64,
    commands: u64,
    net_in: u64,
    net_out: u64,
}

#[derive(Debug)]
struct InstantaneousTracker {
    idx: usize,
    filled: usize,
    samples: [RateSample; INST_SAMPLES],
}

impl Default for InstantaneousTracker {
    fn default() -> Self {
        Self {
            idx: 0,
            filled: 0,
            samples: [RateSample::default(); INST_SAMPLES],
        }
    }
}

impl InstantaneousTracker {
    fn push(&mut self, sample: RateSample) {
        self.samples[self.idx] = sample;
        self.idx = (self.idx + 1) % INST_SAMPLES;
        if self.filled < INST_SAMPLES {
            self.filled += 1;
        }
    }

    fn rates(&self) -> (u64, f64, f64) {
        if self.filled < 2 {
            return (0, 0.0, 0.0);
        }
        let latest = self.samples[(self.idx + INST_SAMPLES - 1) % INST_SAMPLES];
        let oldest_idx = if self.filled < INST_SAMPLES {
            0
        } else {
            self.idx
        };
        let oldest = self.samples[oldest_idx];
        let elapsed_ms = latest.ts_ms.saturating_sub(oldest.ts_ms);
        if elapsed_ms == 0 {
            return (0, 0.0, 0.0);
        }
        let secs = (elapsed_ms as f64) / 1000.0;
        let ops = ((latest.commands.saturating_sub(oldest.commands) as f64) / secs).round() as u64;
        let in_kbps = ((latest.net_in.saturating_sub(oldest.net_in) as f64) / 1024.0) / secs;
        let out_kbps = ((latest.net_out.saturating_sub(oldest.net_out) as f64) / 1024.0) / secs;
        (ops, in_kbps, out_kbps)
    }
}

#[derive(Debug)]
pub struct ServerMetrics {
    active_connections: AtomicU64,
    total_connections: AtomicU64,
    rejected_connections: AtomicU64,
    total_commands: AtomicU64,
    total_errors: AtomicU64,
    net_input_bytes: AtomicU64,
    net_output_bytes: AtomicU64,
    keyspace_hits: AtomicU64,
    keyspace_misses: AtomicU64,
    cross_slot_rejects: AtomicU64,
    redirect_moved: AtomicU64,
    redirect_ask: AtomicU64,
    eval_cache_hits: AtomicU64,
    eval_cache_misses: AtomicU64,
    script_key_warnings: AtomicU64,
    script_key_rejects: AtomicU64,
    pubsub_published: AtomicU64,
    cmd_stats: Box<[PaddedCmdStat; COMMAND_COUNT]>,
    error_counts: [AtomicU64; NUM_ERROR_KINDS],
    inst: Mutex<InstantaneousTracker>,
}

impl Default for ServerMetrics {
    fn default() -> Self {
        Self::new()
    }
}

impl ServerMetrics {
    pub fn new() -> Self {
        let cmd_vec: Vec<PaddedCmdStat> = (0..COMMAND_COUNT)
            .map(|_| PaddedCmdStat::default())
            .collect();
        let cmd_stats: Box<[PaddedCmdStat; COMMAND_COUNT]> =
            cmd_vec.into_boxed_slice().try_into().unwrap_or_else(|_| {
                std::process::abort();
            });
        Self {
            active_connections: AtomicU64::new(0),
            total_connections: AtomicU64::new(0),
            rejected_connections: AtomicU64::new(0),
            total_commands: AtomicU64::new(0),
            total_errors: AtomicU64::new(0),
            net_input_bytes: AtomicU64::new(0),
            net_output_bytes: AtomicU64::new(0),
            keyspace_hits: AtomicU64::new(0),
            keyspace_misses: AtomicU64::new(0),
            cross_slot_rejects: AtomicU64::new(0),
            redirect_moved: AtomicU64::new(0),
            redirect_ask: AtomicU64::new(0),
            eval_cache_hits: AtomicU64::new(0),
            eval_cache_misses: AtomicU64::new(0),
            script_key_warnings: AtomicU64::new(0),
            script_key_rejects: AtomicU64::new(0),
            pubsub_published: AtomicU64::new(0),
            cmd_stats,
            error_counts: std::array::from_fn(|_| AtomicU64::new(0)),
            inst: Mutex::new(InstantaneousTracker::default()),
        }
    }

    pub fn connection_opened(&self) {
        self.active_connections.fetch_add(1, Ordering::Relaxed);
        self.total_connections.fetch_add(1, Ordering::Relaxed);
    }

    pub fn connection_closed(&self) {
        let mut cur = self.active_connections.load(Ordering::Relaxed);
        while cur > 0 {
            match self.active_connections.compare_exchange_weak(
                cur,
                cur - 1,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => break,
                Err(next) => cur = next,
            }
        }
    }

    pub fn record_rejected_connection(&self) {
        self.rejected_connections.fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_command(&self, cmd_id: u16, duration_us: u64, failed: bool) {
        self.total_commands.fetch_add(1, Ordering::Relaxed);
        if let Some(slot) = self.cmd_stats.get(cmd_id as usize) {
            slot.calls.fetch_add(1, Ordering::Relaxed);
            if failed {
                slot.failed_calls.fetch_add(1, Ordering::Relaxed);
            }
            slot.duration.record(duration_us);
        }
    }

    pub fn record_error_kind(&self, kind: ErrorStatKind) {
        self.total_errors.fetch_add(1, Ordering::Relaxed);
        self.error_counts[kind as usize].fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_error_resp(&self, msg: &str) {
        self.record_error_kind(ErrorStatKind::from_resp_error(msg));
    }

    pub fn record_net_input_bytes(&self, bytes: u64) {
        self.net_input_bytes.fetch_add(bytes, Ordering::Relaxed);
    }

    pub fn record_net_output_bytes(&self, bytes: u64) {
        self.net_output_bytes.fetch_add(bytes, Ordering::Relaxed);
    }

    pub fn record_keyspace_hit(&self) {
        self.keyspace_hits.fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_keyspace_miss(&self) {
        self.keyspace_misses.fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_cross_slot_reject(&self) {
        self.cross_slot_rejects.fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_redirect_moved(&self) {
        self.redirect_moved.fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_redirect_ask(&self) {
        self.redirect_ask.fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_eval_cache_hit(&self) {
        self.eval_cache_hits.fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_eval_cache_miss(&self) {
        self.eval_cache_misses.fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_script_key_warning(&self) {
        self.script_key_warnings.fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_script_key_reject(&self) {
        self.script_key_rejects.fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_pubsub_published(&self) {
        self.pubsub_published.fetch_add(1, Ordering::Relaxed);
    }

    pub fn sample_tick(&self) {
        let now_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_millis() as u64);
        self.sample_tick_at(now_ms);
    }

    pub fn sample_tick_at(&self, now_ms: u64) {
        let sample = RateSample {
            ts_ms: now_ms,
            commands: self.total_commands.load(Ordering::Relaxed),
            net_in: self.net_input_bytes.load(Ordering::Relaxed),
            net_out: self.net_output_bytes.load(Ordering::Relaxed),
        };
        self.inst.lock().push(sample);
    }

    pub fn snapshot(&self) -> MetricsSnapshot {
        let mut cmd_stats = Vec::with_capacity(COMMAND_COUNT);
        for slot in self.cmd_stats.iter() {
            cmd_stats.push(CommandStatSnapshot {
                calls: slot.calls.load(Ordering::Relaxed),
                failed_calls: slot.failed_calls.load(Ordering::Relaxed),
                duration: slot.duration.snapshot(),
            });
        }
        let error_counts = std::array::from_fn(|i| self.error_counts[i].load(Ordering::Relaxed));
        let (instantaneous_ops_per_sec, instantaneous_input_kbps, instantaneous_output_kbps) =
            self.inst.lock().rates();

        MetricsSnapshot {
            active_connections: self.active_connections.load(Ordering::Relaxed),
            total_connections: self.total_connections.load(Ordering::Relaxed),
            rejected_connections: self.rejected_connections.load(Ordering::Relaxed),
            total_commands: self.total_commands.load(Ordering::Relaxed),
            total_errors: self.total_errors.load(Ordering::Relaxed),
            net_input_bytes: self.net_input_bytes.load(Ordering::Relaxed),
            net_output_bytes: self.net_output_bytes.load(Ordering::Relaxed),
            keyspace_hits: self.keyspace_hits.load(Ordering::Relaxed),
            keyspace_misses: self.keyspace_misses.load(Ordering::Relaxed),
            cross_slot_rejects: self.cross_slot_rejects.load(Ordering::Relaxed),
            redirect_moved: self.redirect_moved.load(Ordering::Relaxed),
            redirect_ask: self.redirect_ask.load(Ordering::Relaxed),
            eval_cache_hits: self.eval_cache_hits.load(Ordering::Relaxed),
            eval_cache_misses: self.eval_cache_misses.load(Ordering::Relaxed),
            script_key_warnings: self.script_key_warnings.load(Ordering::Relaxed),
            script_key_rejects: self.script_key_rejects.load(Ordering::Relaxed),
            pubsub_published: self.pubsub_published.load(Ordering::Relaxed),
            instantaneous_ops_per_sec,
            instantaneous_input_kbps,
            instantaneous_output_kbps,
            cmd_stats,
            error_counts,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::thread;

    use super::*;

    #[test]
    fn metrics_instances_isolated_and_close_saturates_at_zero() {
        let a = ServerMetrics::new();
        let b = ServerMetrics::new();

        a.connection_opened();
        a.connection_closed();
        a.connection_closed();
        a.record_command(0, 15, false);
        a.record_command(1, 250, true);
        a.record_error_resp("WRONGTYPE Operation against a key");
        a.record_error_resp("WRONGPASS invalid password");
        a.record_error_resp("ERR unknown command");
        a.record_cross_slot_reject();
        a.record_redirect_moved();
        a.record_redirect_ask();
        a.record_eval_cache_hit();
        a.record_eval_cache_miss();
        a.record_pubsub_published();
        a.record_net_input_bytes(4096);
        a.record_net_output_bytes(2048);
        a.record_rejected_connection();
        a.record_keyspace_hit();
        a.record_keyspace_miss();

        let snap_a = a.snapshot();
        assert_eq!(snap_a.active_connections, 0);
        assert_eq!(snap_a.total_connections, 1);
        assert_eq!(snap_a.total_commands, 2);
        assert_eq!(snap_a.total_errors, 3);
        assert_eq!(snap_a.cmd_stats[0].calls, 1);
        assert_eq!(snap_a.cmd_stats[0].failed_calls, 0);
        assert_eq!(snap_a.cmd_stats[1].calls, 1);
        assert_eq!(snap_a.cmd_stats[1].failed_calls, 1);
        assert_eq!(snap_a.error_counts[ErrorStatKind::WrongType as usize], 1);
        assert_eq!(snap_a.error_counts[ErrorStatKind::WrongPass as usize], 1);
        assert_eq!(snap_a.error_counts[ErrorStatKind::Err as usize], 1);
        assert_eq!(snap_a.net_input_bytes, 4096);
        assert_eq!(snap_a.net_output_bytes, 2048);
        assert_eq!(snap_a.rejected_connections, 1);
        assert_eq!(snap_a.keyspace_hits, 1);
        assert_eq!(snap_a.keyspace_misses, 1);
        assert_eq!(snap_a.cross_slot_rejects, 1);
        assert_eq!(snap_a.redirect_moved, 1);
        assert_eq!(snap_a.redirect_ask, 1);
        assert_eq!(snap_a.eval_cache_hits, 1);
        assert_eq!(snap_a.eval_cache_misses, 1);
        assert_eq!(snap_a.pubsub_published, 1);

        let snap_b = b.snapshot();
        assert_eq!(snap_b.total_commands, 0);
        assert_eq!(snap_b.net_input_bytes, 0);
    }

    #[test]
    fn metrics_concurrent_recording_and_instantaneous_rates() {
        let metrics = Arc::new(ServerMetrics::new());
        metrics.sample_tick_at(1_000);
        let mut handles = Vec::new();
        for tid in 0..4u64 {
            let m = Arc::clone(&metrics);
            handles.push(thread::spawn(move || {
                for i in 0..100u64 {
                    m.record_command(2, (tid + 1) * 10 + i, false);
                }
            }));
        }
        for h in handles {
            h.join().expect("join");
        }
        metrics.record_net_input_bytes(10_240);
        metrics.record_net_output_bytes(20_480);
        metrics.sample_tick_at(2_000);

        let snap = metrics.snapshot();
        assert_eq!(snap.total_commands, 400);
        let cs = &snap.cmd_stats[2];
        assert_eq!(cs.calls, 400);
        assert!(cs.duration.percentile(50.0) <= cs.duration.percentile(99.0));
        assert!(cs.duration.percentile(99.0) <= cs.duration.percentile(99.9));
        assert_eq!(snap.instantaneous_ops_per_sec, 400);
        assert!((snap.instantaneous_input_kbps - 10.0).abs() < 0.01);
        assert!((snap.instantaneous_output_kbps - 20.0).abs() < 0.01);
    }
}
