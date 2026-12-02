//! 实例级无锁原子监控指标 (`ServerMetrics`) 与只读快照 (`MetricsSnapshot`).

use std::sync::atomic::{AtomicU64, Ordering};

use aidb::common::{AtomicHistogram, HistogramSnapshot};

#[repr(usize)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MetricOp {
    Read = 0,
    Write = 1,
    Script = 2,
    AtomExec = 3,
    PubSub = 4,
    ClusterAdmin = 5,
}

pub const NUM_METRIC_OPS: usize = 6;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MetricsSnapshot {
    pub active_connections: u64,
    pub total_connections: u64,
    pub total_commands: u64,
    pub total_errors: u64,
    pub cross_slot_rejects: u64,
    pub redirect_moved: u64,
    pub redirect_ask: u64,
    pub eval_cache_hits: u64,
    pub eval_cache_misses: u64,
    pub pubsub_published: u64,
    pub op_counts: [u64; NUM_METRIC_OPS],
    pub op_durations: [HistogramSnapshot; NUM_METRIC_OPS],
}

#[repr(align(64))]
#[derive(Debug, Default)]
struct PaddedCounter(AtomicU64);

#[repr(align(64))]
#[derive(Debug, Default)]
struct PaddedHistogram(AtomicHistogram);

#[derive(Debug, Default)]
pub struct ServerMetrics {
    active_connections: AtomicU64,
    total_connections: AtomicU64,
    total_commands: PaddedCounter,
    total_errors: AtomicU64,
    cross_slot_rejects: AtomicU64,
    redirect_moved: AtomicU64,
    redirect_ask: AtomicU64,
    eval_cache_hits: AtomicU64,
    eval_cache_misses: AtomicU64,
    pubsub_published: AtomicU64,
    op_counts: [PaddedCounter; NUM_METRIC_OPS],
    op_durations: [PaddedHistogram; NUM_METRIC_OPS],
}

impl ServerMetrics {
    pub fn new() -> Self {
        Self::default()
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

    pub fn record_op(&self, op: MetricOp, duration_us: u64) {
        let idx = op as usize;
        self.total_commands.0.fetch_add(1, Ordering::Relaxed);
        self.op_counts[idx].0.fetch_add(1, Ordering::Relaxed);
        self.op_durations[idx].0.record(duration_us);
    }

    pub fn record_error(&self) {
        self.total_errors.fetch_add(1, Ordering::Relaxed);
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

    pub fn record_pubsub_published(&self) {
        self.pubsub_published.fetch_add(1, Ordering::Relaxed);
    }

    pub fn snapshot(&self) -> MetricsSnapshot {
        let mut op_counts = [0u64; NUM_METRIC_OPS];
        let mut op_durations: [HistogramSnapshot; NUM_METRIC_OPS] = Default::default();
        for idx in 0..NUM_METRIC_OPS {
            op_counts[idx] = self.op_counts[idx].0.load(Ordering::Relaxed);
            op_durations[idx] = self.op_durations[idx].0.snapshot();
        }
        MetricsSnapshot {
            active_connections: self.active_connections.load(Ordering::Relaxed),
            total_connections: self.total_connections.load(Ordering::Relaxed),
            total_commands: self.total_commands.0.load(Ordering::Relaxed),
            total_errors: self.total_errors.load(Ordering::Relaxed),
            cross_slot_rejects: self.cross_slot_rejects.load(Ordering::Relaxed),
            redirect_moved: self.redirect_moved.load(Ordering::Relaxed),
            redirect_ask: self.redirect_ask.load(Ordering::Relaxed),
            eval_cache_hits: self.eval_cache_hits.load(Ordering::Relaxed),
            eval_cache_misses: self.eval_cache_misses.load(Ordering::Relaxed),
            pubsub_published: self.pubsub_published.load(Ordering::Relaxed),
            op_counts,
            op_durations,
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
        a.record_op(MetricOp::Read, 15);
        a.record_error();
        a.record_cross_slot_reject();
        a.record_redirect_moved();
        a.record_redirect_ask();
        a.record_eval_cache_hit();
        a.record_eval_cache_miss();
        a.record_pubsub_published();

        let snap_a = a.snapshot();
        assert_eq!(snap_a.active_connections, 0);
        assert_eq!(snap_a.total_connections, 1);
        assert_eq!(snap_a.total_commands, 1);
        assert_eq!(snap_a.total_errors, 1);
        assert_eq!(snap_a.cross_slot_rejects, 1);
        assert_eq!(snap_a.redirect_moved, 1);
        assert_eq!(snap_a.redirect_ask, 1);
        assert_eq!(snap_a.eval_cache_hits, 1);
        assert_eq!(snap_a.eval_cache_misses, 1);
        assert_eq!(snap_a.pubsub_published, 1);
        assert_eq!(snap_a.op_counts[MetricOp::Read as usize], 1);

        assert_eq!(b.snapshot(), MetricsSnapshot::default());
    }

    #[test]
    fn metrics_concurrent_recording_and_histograms() {
        let metrics = Arc::new(ServerMetrics::new());
        let mut handles = Vec::new();
        for tid in 0..4u64 {
            let m = Arc::clone(&metrics);
            handles.push(thread::spawn(move || {
                for i in 0..100u64 {
                    m.record_op(MetricOp::Write, (tid + 1) * 10 + i);
                }
            }));
        }
        for h in handles {
            h.join().expect("join");
        }

        let snap = metrics.snapshot();
        assert_eq!(snap.total_commands, 400);
        assert_eq!(snap.op_counts[MetricOp::Write as usize], 400);
        let hist = &snap.op_durations[MetricOp::Write as usize];
        assert_eq!(hist.count, 400);
        assert!(hist.percentile(50.0) <= hist.percentile(99.0));
        assert!(hist.percentile(99.0) > 0);
    }
}
