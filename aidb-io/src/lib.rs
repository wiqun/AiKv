//! `AiDb` 外置平台 I/O 适配器: `DirectIoFs` 与 `IoUringFs`.
//!
//! 适配器只替换 `FileSystem::open_random_access` 下的 `.sst` 只读文件句柄,
//! WAL/Manifest/目录操作继续透传 `PosixFs`; `O_DIRECT` 或 `io_uring` 不可用时
//! 按文件或进程粒度降级到缓冲读路径, 不改变上层 CRC 与持久化语义.

mod align;
mod config;
mod file;
mod ring;
mod stats;

use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use aidb::common::{FileLock, RandomAccessFile, SequentialFile, WritableFile};
use aidb::{Error, FileReadRequest, FileSystem, PosixFs, ReadSpan, Result};
use bytes::Bytes;
use parking_lot::Mutex;

use crate::align::{AlignedBuf, BufferPool, direct_error_is_unsupported};
use crate::file::{IoRandomAccessFile, IoRegistry, OpenFile};
use crate::ring::{IoUringRing, PlannedGroup, UringRead, plan_file_groups};

pub use crate::config::IoConfig;
pub use crate::stats::{IoStatsHandle, IoStatsSnapshot};

fn pool_for(config: IoConfig, stats: &IoStatsHandle) -> Arc<BufferPool> {
    let max_cached = config
        .effective_queue_depth()
        .saturating_mul(2)
        .saturating_add(8);
    BufferPool::new(max_cached, stats.clone())
}

/// 对齐 `O_DIRECT` 只读文件系统适配器, 不支持时逐文件降级缓冲读.
pub struct DirectIoFs {
    inner: PosixFs,
    config: IoConfig,
    stats: IoStatsHandle,
    pool: Arc<BufferPool>,
}

impl DirectIoFs {
    pub fn new() -> Self {
        Self::with_config(IoConfig::default())
    }

    pub fn with_config(config: IoConfig) -> Self {
        let stats = IoStatsHandle::new();
        let pool = pool_for(config, &stats);
        Self {
            inner: PosixFs::new(),
            config,
            stats,
            pool,
        }
    }

    pub fn stats_handle(&self) -> IoStatsHandle {
        self.stats.clone()
    }

    pub fn stats(&self) -> IoStatsSnapshot {
        self.stats.snapshot()
    }

    pub fn config(&self) -> IoConfig {
        self.config
    }
}

impl Default for DirectIoFs {
    fn default() -> Self {
        Self::new()
    }
}

impl FileSystem for DirectIoFs {
    fn open_random_access(&self, path: &Path) -> Result<Arc<dyn RandomAccessFile>> {
        let state = OpenFile::open(
            path,
            true,
            self.config,
            self.stats.clone(),
            Arc::clone(&self.pool),
        )?;
        Ok(Arc::new(IoRandomAccessFile::new(state)))
    }

    fn open_sequential(&self, path: &Path) -> Result<Box<dyn SequentialFile>> {
        self.inner.open_sequential(path)
    }

    fn create_writable(&self, path: &Path) -> Result<Box<dyn WritableFile>> {
        self.inner.create_writable(path)
    }

    fn open_append(&self, path: &Path) -> Result<Box<dyn WritableFile>> {
        self.inner.open_append(path)
    }

    fn rename(&self, from: &Path, to: &Path) -> Result<()> {
        self.inner.rename(from, to)
    }

    fn remove_file(&self, path: &Path) -> Result<()> {
        self.inner.remove_file(path)
    }

    fn remove_dir_all(&self, path: &Path) -> Result<()> {
        self.inner.remove_dir_all(path)
    }

    fn create_dir_all(&self, path: &Path) -> Result<()> {
        self.inner.create_dir_all(path)
    }

    fn exists(&self, path: &Path) -> bool {
        self.inner.exists(path)
    }

    fn metadata_len(&self, path: &Path) -> Result<u64> {
        self.inner.metadata_len(path)
    }

    fn read_dir(&self, path: &Path) -> Result<Vec<PathBuf>> {
        self.inner.read_dir(path)
    }

    fn hard_link(&self, src: &Path, dst: &Path) -> Result<()> {
        self.inner.hard_link(src, dst)
    }

    fn sync_dir(&self, path: &Path) -> Result<()> {
        self.inner.sync_dir(path)
    }

    fn lock_exclusive(&self, path: &Path) -> Result<Box<dyn FileLock>> {
        self.inner.lock_exclusive(path)
    }
}

/// `O_DIRECT` + `io_uring` 批量读文件系统适配器.
///
/// io_uring 初始化失败时自动退化为同步 Direct I/O/缓冲读, 并通过
/// `io_uring_fallbacks` 计数观测.
pub struct IoUringFs {
    inner: PosixFs,
    config: IoConfig,
    stats: IoStatsHandle,
    pool: Arc<BufferPool>,
    registry: Arc<IoRegistry>,
    ring: Option<Arc<Mutex<IoUringRing>>>,
}

impl IoUringFs {
    pub fn new() -> Self {
        Self::with_config(IoConfig::default())
    }

    pub fn with_config(config: IoConfig) -> Self {
        let stats = IoStatsHandle::new();
        let pool = pool_for(config, &stats);
        let ring = match IoUringRing::new(config.effective_queue_depth()) {
            Ok(ring) => Some(Arc::new(Mutex::new(ring))),
            Err(_) => {
                stats.record_uring_fallback();
                None
            }
        };
        Self {
            inner: PosixFs::new(),
            config,
            stats,
            pool,
            registry: IoRegistry::new(),
            ring,
        }
    }

    pub fn stats_handle(&self) -> IoStatsHandle {
        self.stats.clone()
    }

    pub fn stats(&self) -> IoStatsSnapshot {
        self.stats.snapshot()
    }

    pub fn config(&self) -> IoConfig {
        self.config
    }

    pub fn uring_available(&self) -> bool {
        self.ring.is_some()
    }

    fn finalize(out: Vec<Option<Result<Bytes>>>) -> Vec<Result<Bytes>> {
        out.into_iter()
            .map(|slot| {
                slot.unwrap_or_else(|| {
                    Err(Error::InvalidState("missing io_uring batch result".into()))
                })
            })
            .collect()
    }

    fn fallback_grouped_read(
        &self,
        requests: &[FileReadRequest<'_>],
        mut out: Vec<Option<Result<Bytes>>>,
    ) -> Vec<Result<Bytes>> {
        let mut groups: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
        for (idx, req) in requests.iter().enumerate() {
            if out[idx].is_some() {
                continue;
            }
            groups.entry(request_key(req)).or_default().push(idx);
        }
        for indices in groups.into_values() {
            let Some(&first_idx) = indices.first() else {
                continue;
            };
            let spans: Vec<ReadSpan> = indices.iter().map(|&idx| requests[idx].span).collect();
            let key = request_key(&requests[first_idx]);
            let results = if let Some(file) = self.registry.get(key) {
                file.read_multi_at(&spans)
            } else {
                requests[first_idx].file.read_multi_at(&spans)
            };
            for (&idx, res) in indices.iter().zip(results) {
                out[idx] = Some(res);
            }
        }
        Self::finalize(out)
    }

    fn read_multi_uring(&self, requests: &[FileReadRequest<'_>]) -> Vec<Result<Bytes>> {
        let Some(ring) = &self.ring else {
            let out: Vec<Option<Result<Bytes>>> = (0..requests.len()).map(|_| None).collect();
            return self.fallback_grouped_read(requests, out);
        };
        let mut out: Vec<Option<Result<Bytes>>> = (0..requests.len()).map(|_| None).collect();
        type FileSpans = (Arc<OpenFile>, Vec<(usize, ReadSpan)>);
        let mut registered: BTreeMap<usize, FileSpans> = BTreeMap::new();
        let mut unregistered: BTreeMap<usize, Vec<(usize, ReadSpan)>> = BTreeMap::new();
        for (idx, req) in requests.iter().enumerate() {
            if req.span.len == 0 {
                out[idx] = Some(Ok(Bytes::new()));
                continue;
            }
            let key = request_key(req);
            if let Some(file) = self.registry.get(key) {
                registered
                    .entry(key)
                    .or_insert_with(|| (file, Vec::new()))
                    .1
                    .push((idx, req.span));
            } else {
                unregistered.entry(key).or_default().push((idx, req.span));
            }
        }
        for indices in unregistered.into_values() {
            let Some(&(first_idx, _)) = indices.first() else {
                continue;
            };
            let spans: Vec<ReadSpan> = indices.iter().map(|(_, span)| *span).collect();
            let results = requests[first_idx].file.read_multi_at(&spans);
            for ((orig_idx, _), res) in indices.into_iter().zip(results) {
                out[orig_idx] = Some(res);
            }
        }
        let mut groups = Vec::new();
        for (key, (file, spans)) in registered {
            groups.extend(plan_file_groups(key, &file, &spans, &mut out));
        }
        if !groups.is_empty() {
            let mut ring_guard = ring.lock();
            let max_inflight = self
                .config
                .effective_queue_depth()
                .min(ring_guard.capacity())
                .max(1);
            let mut base = 0usize;
            while base < groups.len() {
                let end = (base + max_inflight).min(groups.len());
                let chunk = &groups[base..end];
                let n = chunk.len();
                let mut buffers: Vec<Option<AlignedBuf>> = (0..n).map(|_| None).collect();
                let mut used_direct = vec![false; n];
                let mut ops = Vec::with_capacity(n);
                let mut op_to_group = Vec::with_capacity(n);
                for (j, group) in chunk.iter().enumerate() {
                    let direct_now = group.direct && group.file.is_direct();
                    let effective_len = if direct_now {
                        group.read_len
                    } else {
                        group.required_len
                    };
                    let align = if direct_now {
                        group.file.alignment()
                    } else {
                        1
                    };
                    let buf = match group.file.pool().acquire(effective_len, align) {
                        Ok(buf) => buf,
                        Err(err) => {
                            assign_group_error(&mut out, group, &err);
                            continue;
                        }
                    };
                    let fd = if direct_now {
                        match group.file.direct_fd() {
                            Some(fd) => Ok(fd),
                            None => Err(io::Error::other("missing direct file descriptor")),
                        }
                    } else {
                        group.file.buffered_fd()
                    };
                    let fd = match fd {
                        Ok(fd) => fd,
                        Err(err) => {
                            group.file.pool().release(buf);
                            assign_group_io_error(&mut out, group, &err);
                            continue;
                        }
                    };
                    let len = match u32::try_from(effective_len) {
                        Ok(len) => len,
                        Err(_) => {
                            group.file.pool().release(buf);
                            assign_group_error(
                                &mut out,
                                group,
                                &Error::Io(io::Error::other("io_uring read exceeds u32")),
                            );
                            continue;
                        }
                    };
                    let ptr = buf.as_ptr();
                    used_direct[j] = direct_now;
                    buffers[j] = Some(buf);
                    ops.push(UringRead {
                        fd,
                        offset: group.start,
                        ptr,
                        len,
                    });
                    op_to_group.push(j);
                }
                if !ops.is_empty() {
                    self.stats.record_uring_batch(ops.len());
                    let results = ring_guard.submit_reads(&ops);
                    for (op_idx, result) in results.into_iter().enumerate() {
                        let j = op_to_group[op_idx];
                        let group = &chunk[j];
                        let Some(mut buf) = buffers[j].take() else {
                            continue;
                        };
                        match result {
                            Ok(read) if read as usize >= group.required_len => {
                                assign_group_bytes(&mut out, group, buf.as_slice());
                            }
                            Ok(_) => {
                                assign_group_io_error(
                                    &mut out,
                                    group,
                                    &io::Error::new(
                                        io::ErrorKind::UnexpectedEof,
                                        "short io_uring read before requested span",
                                    ),
                                );
                            }
                            Err(err) if used_direct[j] && direct_error_is_unsupported(&err) => {
                                if let Err(switch_err) = group.file.switch_to_buffered() {
                                    assign_group_io_error(&mut out, group, &switch_err);
                                } else {
                                    let retry = {
                                        let dst = &mut buf.as_mut_slice()[..group.required_len];
                                        group.file.read_buffered_into(group.start, dst)
                                    };
                                    match retry {
                                        Ok(()) => {
                                            assign_group_bytes(&mut out, group, buf.as_slice());
                                        }
                                        Err(err) => assign_group_error(&mut out, group, &err),
                                    }
                                }
                            }
                            Err(err) => assign_group_io_error(&mut out, group, &err),
                        }
                        group.file.pool().release(buf);
                    }
                }
                for (j, buffer) in buffers.into_iter().enumerate() {
                    if let Some(buf) = buffer {
                        chunk[j].file.pool().release(buf);
                        assign_group_error(
                            &mut out,
                            &chunk[j],
                            &Error::InvalidState("missing io_uring completion".into()),
                        );
                    }
                }
                base = end;
            }
        }
        Self::finalize(out)
    }
}

impl Default for IoUringFs {
    fn default() -> Self {
        Self::new()
    }
}

fn request_key(req: &FileReadRequest<'_>) -> usize {
    (req.file as *const dyn RandomAccessFile as *const ()) as usize
}

fn clone_io_error(err: &io::Error) -> io::Error {
    if let Some(code) = err.raw_os_error() {
        io::Error::from_raw_os_error(code)
    } else {
        io::Error::new(err.kind(), err.to_string())
    }
}

fn assign_group_error(out: &mut [Option<Result<Bytes>>], group: &PlannedGroup, err: &Error) {
    for item in &group.items {
        out[item.idx] = Some(Err(err.clone_error()));
    }
}

fn assign_group_io_error(out: &mut [Option<Result<Bytes>>], group: &PlannedGroup, err: &io::Error) {
    let err = Error::Io(clone_io_error(err));
    assign_group_error(out, group, &err);
}

fn assign_group_bytes(out: &mut [Option<Result<Bytes>>], group: &PlannedGroup, buf: &[u8]) {
    for item in &group.items {
        out[item.idx] = Some(Ok(Bytes::copy_from_slice(
            &buf[item.rel..item.rel + item.len],
        )));
    }
}

impl FileSystem for IoUringFs {
    fn open_random_access(&self, path: &Path) -> Result<Arc<dyn RandomAccessFile>> {
        let state = OpenFile::open(
            path,
            true,
            self.config,
            self.stats.clone(),
            Arc::clone(&self.pool),
        )?;
        let handle = Arc::new(IoRandomAccessFile::registered(
            state,
            Arc::clone(&self.registry),
        ));
        let key = Arc::as_ptr(&handle) as *const () as usize;
        self.registry.insert(key, Arc::clone(handle.state()));
        Ok(handle)
    }

    fn open_sequential(&self, path: &Path) -> Result<Box<dyn SequentialFile>> {
        self.inner.open_sequential(path)
    }

    fn create_writable(&self, path: &Path) -> Result<Box<dyn WritableFile>> {
        self.inner.create_writable(path)
    }

    fn open_append(&self, path: &Path) -> Result<Box<dyn WritableFile>> {
        self.inner.open_append(path)
    }

    fn rename(&self, from: &Path, to: &Path) -> Result<()> {
        self.inner.rename(from, to)
    }

    fn remove_file(&self, path: &Path) -> Result<()> {
        self.inner.remove_file(path)
    }

    fn remove_dir_all(&self, path: &Path) -> Result<()> {
        self.inner.remove_dir_all(path)
    }

    fn create_dir_all(&self, path: &Path) -> Result<()> {
        self.inner.create_dir_all(path)
    }

    fn exists(&self, path: &Path) -> bool {
        self.inner.exists(path)
    }

    fn metadata_len(&self, path: &Path) -> Result<u64> {
        self.inner.metadata_len(path)
    }

    fn read_dir(&self, path: &Path) -> Result<Vec<PathBuf>> {
        self.inner.read_dir(path)
    }

    fn hard_link(&self, src: &Path, dst: &Path) -> Result<()> {
        self.inner.hard_link(src, dst)
    }

    fn sync_dir(&self, path: &Path) -> Result<()> {
        self.inner.sync_dir(path)
    }

    fn lock_exclusive(&self, path: &Path) -> Result<Box<dyn FileLock>> {
        self.inner.lock_exclusive(path)
    }

    fn read_multi_at(&self, requests: &[FileReadRequest<'_>]) -> Vec<Result<Bytes>> {
        if requests.is_empty() {
            return Vec::new();
        }
        self.stats.record_batch(requests.len());
        self.read_multi_uring(requests)
    }
}

#[cfg(test)]
mod tests;
