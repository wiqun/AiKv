//! 存储 I/O 后端装配与观测 (`PosixFs` / `DirectIoFs` / `IoUringFs`).

use std::sync::Arc;

use aidb::FileSystem;
use aidb_io::{DirectIoFs, IoConfig, IoStatsHandle, IoStatsSnapshot, IoUringFs};

use crate::common::{IoBackend, StorageConfig};

pub(crate) struct IoRuntime {
    backend: IoBackend,
    effective: &'static str,
    queue_depth: usize,
    stats: Option<IoStatsHandle>,
}

impl IoRuntime {
    pub(crate) fn build(cfg: &StorageConfig) -> (Arc<dyn FileSystem>, Self) {
        match cfg.io_backend {
            IoBackend::Posix => {
                let fs: Arc<dyn FileSystem> = Arc::new(aidb::PosixFs::new());
                (
                    fs,
                    Self {
                        backend: IoBackend::Posix,
                        effective: "posix",
                        queue_depth: cfg.io_queue_depth,
                        stats: None,
                    },
                )
            }
            IoBackend::Direct => {
                let options = IoConfig {
                    queue_depth: cfg.io_queue_depth,
                    alignment: cfg.io_alignment_bytes,
                };
                let fs = Arc::new(DirectIoFs::with_config(options));
                let stats = fs.stats_handle();
                let dyn_fs: Arc<dyn FileSystem> = fs;
                (
                    dyn_fs,
                    Self {
                        backend: IoBackend::Direct,
                        effective: "direct",
                        queue_depth: options.queue_depth.clamp(1, 4096),
                        stats: Some(stats),
                    },
                )
            }
            IoBackend::IoUring => {
                let options = IoConfig {
                    queue_depth: cfg.io_queue_depth,
                    alignment: cfg.io_alignment_bytes,
                };
                let fs = Arc::new(IoUringFs::with_config(options));
                let stats = fs.stats_handle();
                let effective = if fs.uring_available() {
                    "io_uring"
                } else {
                    "direct_sync"
                };
                let dyn_fs: Arc<dyn FileSystem> = fs;
                (
                    dyn_fs,
                    Self {
                        backend: IoBackend::IoUring,
                        effective,
                        queue_depth: options.queue_depth.clamp(1, 4096),
                        stats: Some(stats),
                    },
                )
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn backend(&self) -> IoBackend {
        self.backend
    }

    pub(crate) fn backend_name(&self) -> &'static str {
        self.backend.as_str()
    }

    pub(crate) fn effective_name(&self) -> &'static str {
        self.effective
    }

    pub(crate) fn queue_depth(&self) -> usize {
        self.queue_depth
    }

    pub(crate) fn stats(&self) -> IoStatsSnapshot {
        self.stats
            .as_ref()
            .map_or_else(IoStatsSnapshot::default, IoStatsHandle::snapshot)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_defaults_to_posix_and_exposes_configured_backends() {
        let mut cfg = StorageConfig::default();
        let (_fs, runtime) = IoRuntime::build(&cfg);
        assert_eq!(runtime.backend(), IoBackend::Posix);
        assert_eq!(runtime.backend_name(), "posix");
        assert_eq!(runtime.effective_name(), "posix");
        assert_eq!(runtime.stats().batch_read_calls, 0);

        cfg.io_backend = IoBackend::Direct;
        cfg.io_queue_depth = 8;
        let (_fs, runtime) = IoRuntime::build(&cfg);
        assert_eq!(runtime.backend(), IoBackend::Direct);
        assert_eq!(runtime.backend_name(), "direct");
        assert_eq!(runtime.effective_name(), "direct");
        assert_eq!(runtime.queue_depth(), 8);

        cfg.io_backend = IoBackend::IoUring;
        let (_fs, runtime) = IoRuntime::build(&cfg);
        assert_eq!(runtime.backend(), IoBackend::IoUring);
        assert_eq!(runtime.backend_name(), "io_uring");
        assert!(
            runtime.effective_name() == "io_uring" || runtime.effective_name() == "direct_sync"
        );
    }
}
