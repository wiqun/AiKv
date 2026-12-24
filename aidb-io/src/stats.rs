//! 无锁 I/O 适配器观测计数器与快照.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

/// 适配器内部原子计数器集合.
#[derive(Default)]
pub(crate) struct IoStatsInner {
    batch_read_calls: AtomicU64,
    batch_read_requests: AtomicU64,
    batch_read_max_spans: AtomicU64,
    direct_open_successes: AtomicU64,
    direct_open_fallbacks: AtomicU64,
    direct_read_fallbacks: AtomicU64,
    io_uring_fallbacks: AtomicU64,
    io_uring_batches: AtomicU64,
    io_uring_requests: AtomicU64,
    requested_bytes: AtomicU64,
    aligned_bytes: AtomicU64,
    buffers_reused: AtomicU64,
}

/// `aidb-io` 可克隆观测句柄.
#[derive(Clone)]
pub struct IoStatsHandle {
    inner: Arc<IoStatsInner>,
}

/// `aidb-io` 观测快照 (`INFO` / metrics 消费).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct IoStatsSnapshot {
    pub batch_read_calls: u64,
    pub batch_read_requests: u64,
    pub batch_read_max_spans: u64,
    pub direct_open_successes: u64,
    pub direct_open_fallbacks: u64,
    pub direct_read_fallbacks: u64,
    pub io_uring_fallbacks: u64,
    pub io_uring_batches: u64,
    pub io_uring_requests: u64,
    pub requested_bytes: u64,
    pub aligned_bytes: u64,
    pub buffers_reused: u64,
}

impl IoStatsHandle {
    pub(crate) fn new() -> Self {
        Self {
            inner: Arc::new(IoStatsInner::default()),
        }
    }

    /// 返回当前计数快照.
    pub fn snapshot(&self) -> IoStatsSnapshot {
        IoStatsSnapshot {
            batch_read_calls: self.inner.batch_read_calls.load(Ordering::Relaxed),
            batch_read_requests: self.inner.batch_read_requests.load(Ordering::Relaxed),
            batch_read_max_spans: self.inner.batch_read_max_spans.load(Ordering::Relaxed),
            direct_open_successes: self.inner.direct_open_successes.load(Ordering::Relaxed),
            direct_open_fallbacks: self.inner.direct_open_fallbacks.load(Ordering::Relaxed),
            direct_read_fallbacks: self.inner.direct_read_fallbacks.load(Ordering::Relaxed),
            io_uring_fallbacks: self.inner.io_uring_fallbacks.load(Ordering::Relaxed),
            io_uring_batches: self.inner.io_uring_batches.load(Ordering::Relaxed),
            io_uring_requests: self.inner.io_uring_requests.load(Ordering::Relaxed),
            requested_bytes: self.inner.requested_bytes.load(Ordering::Relaxed),
            aligned_bytes: self.inner.aligned_bytes.load(Ordering::Relaxed),
            buffers_reused: self.inner.buffers_reused.load(Ordering::Relaxed),
        }
    }

    pub(crate) fn record_batch(&self, spans: usize) {
        self.inner.batch_read_calls.fetch_add(1, Ordering::Relaxed);
        self.inner
            .batch_read_requests
            .fetch_add(spans as u64, Ordering::Relaxed);
        self.inner
            .batch_read_max_spans
            .fetch_max(spans as u64, Ordering::Relaxed);
    }

    pub(crate) fn record_direct_open_success(&self) {
        self.inner
            .direct_open_successes
            .fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn record_direct_open_fallback(&self) {
        self.inner
            .direct_open_fallbacks
            .fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn record_direct_read_fallback(&self) {
        self.inner
            .direct_read_fallbacks
            .fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn record_uring_fallback(&self) {
        self.inner
            .io_uring_fallbacks
            .fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn record_uring_batch(&self, requests: usize) {
        self.inner.io_uring_batches.fetch_add(1, Ordering::Relaxed);
        self.inner
            .io_uring_requests
            .fetch_add(requests as u64, Ordering::Relaxed);
    }

    pub(crate) fn record_direct_bytes(&self, requested: u64, aligned: u64) {
        self.inner
            .requested_bytes
            .fetch_add(requested, Ordering::Relaxed);
        self.inner
            .aligned_bytes
            .fetch_add(aligned, Ordering::Relaxed);
    }

    pub(crate) fn record_buffer_reuse(&self) {
        self.inner.buffers_reused.fetch_add(1, Ordering::Relaxed);
    }
}
