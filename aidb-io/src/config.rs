//! 适配器运行参数.

/// `DirectIoFs` / `IoUringFs` 配置.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IoConfig {
    /// io_uring 队列深度与批量提交上限.
    pub queue_depth: usize,
    /// Direct I/O 对齐字节数, `0` 表示按文件系统 `STATX_DIOALIGN` 自动探测.
    pub alignment: usize,
}

impl Default for IoConfig {
    fn default() -> Self {
        Self {
            queue_depth: 32,
            alignment: 0,
        }
    }
}

impl IoConfig {
    pub(crate) fn effective_queue_depth(&self) -> usize {
        self.queue_depth.clamp(1, 4096)
    }
}
