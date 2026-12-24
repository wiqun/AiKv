//! 单文件 Direct I/O / buffered 读状态与随机读句柄.

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{self, ErrorKind};
use std::os::unix::fs::FileExt;
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};

use aidb::common::RandomAccessFile;
use aidb::{Error, ReadSpan, Result};
use bytes::Bytes;
use parking_lot::RwLock;

use crate::align::{
    BufferPool, DEFAULT_DIRECT_ALIGNMENT, MAX_DIRECT_ALIGNMENT, align_down, align_up,
    detect_direct_alignment, direct_error_is_unsupported, open_buffered, open_direct,
};
use crate::config::IoConfig;
use crate::stats::IoStatsHandle;

fn unexpected_eof() -> Error {
    Error::Io(io::Error::new(
        ErrorKind::UnexpectedEof,
        "unexpected EOF in read_exact_at",
    ))
}

fn read_exact_file(file: &File, mut offset: u64, mut buf: &mut [u8]) -> Result<()> {
    while !buf.is_empty() {
        match file.read_at(buf, offset) {
            Ok(0) => return Err(unexpected_eof()),
            Ok(n) => {
                buf = &mut buf[n..];
                offset += n as u64;
            }
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            Err(e) => return Err(Error::Io(e)),
        }
    }
    Ok(())
}

fn read_direct_once(
    file: &File,
    offset: u64,
    buf: &mut [u8],
    required: usize,
) -> io::Result<usize> {
    let n = loop {
        match file.read_at(buf, offset) {
            Ok(n) => break n,
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    };
    if n < required {
        return Err(io::Error::new(
            ErrorKind::UnexpectedEof,
            "short direct read before requested span",
        ));
    }
    Ok(n)
}

/// 单个打开文件的共享状态, 负责 O_DIRECT/普通读切换, 对齐读与回退统计.
pub(crate) struct OpenFile {
    path: PathBuf,
    len: u64,
    direct_file: Option<File>,
    buffered_file: OnceLock<File>,
    direct_enabled: AtomicBool,
    alignment: usize,
    stats: IoStatsHandle,
    pool: Arc<BufferPool>,
}

impl OpenFile {
    pub(crate) fn open(
        path: &Path,
        want_direct: bool,
        config: IoConfig,
        stats: IoStatsHandle,
        pool: Arc<BufferPool>,
    ) -> Result<Arc<Self>> {
        Self::open_with_direct_opener(path, want_direct, config, stats, pool, open_direct)
    }

    pub(crate) fn open_with_direct_opener<F>(
        path: &Path,
        want_direct: bool,
        config: IoConfig,
        stats: IoStatsHandle,
        pool: Arc<BufferPool>,
        opener: F,
    ) -> Result<Arc<Self>>
    where
        F: Fn(&Path) -> io::Result<File>,
    {
        let len = fs::metadata(path)?.len();
        let alignment = if config.alignment != 0 {
            config
                .alignment
                .clamp(512, MAX_DIRECT_ALIGNMENT)
                .next_power_of_two()
        } else {
            detect_direct_alignment(path)
                .unwrap_or(DEFAULT_DIRECT_ALIGNMENT)
                .clamp(512, MAX_DIRECT_ALIGNMENT)
                .next_power_of_two()
        };
        let is_sst = path
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("sst"));
        let mut direct_file = None;
        let buffered_file = OnceLock::new();
        if want_direct && is_sst {
            match opener(path) {
                Ok(file) => {
                    direct_file = Some(file);
                    stats.record_direct_open_success();
                }
                Err(_) => {
                    stats.record_direct_open_fallback();
                    let _ = buffered_file.set(open_buffered(path)?);
                }
            }
        } else {
            let _ = buffered_file.set(open_buffered(path)?);
        }
        let direct_enabled = AtomicBool::new(direct_file.is_some());
        Ok(Arc::new(Self {
            path: path.to_path_buf(),
            len,
            direct_file,
            buffered_file,
            direct_enabled,
            alignment,
            stats,
            pool,
        }))
    }

    pub(crate) fn len(&self) -> u64 {
        self.len
    }

    pub(crate) fn alignment(&self) -> usize {
        self.alignment
    }

    pub(crate) fn stats(&self) -> &IoStatsHandle {
        &self.stats
    }

    pub(crate) fn pool(&self) -> &Arc<BufferPool> {
        &self.pool
    }

    pub(crate) fn is_direct(&self) -> bool {
        self.direct_enabled.load(Ordering::Acquire)
    }

    pub(crate) fn direct_fd(&self) -> Option<i32> {
        self.direct_file.as_ref().map(AsRawFd::as_raw_fd)
    }

    pub(crate) fn buffered_file(&self) -> io::Result<&File> {
        if let Some(file) = self.buffered_file.get() {
            return Ok(file);
        }
        let opened = open_buffered(&self.path)?;
        let _ = self.buffered_file.set(opened);
        self.buffered_file
            .get()
            .ok_or_else(|| io::Error::other("failed to initialize buffered file handle"))
    }

    pub(crate) fn buffered_fd(&self) -> io::Result<i32> {
        Ok(self.buffered_file()?.as_raw_fd())
    }

    pub(crate) fn switch_to_buffered(&self) -> io::Result<()> {
        if self.direct_enabled.swap(false, Ordering::AcqRel) {
            self.stats.record_direct_read_fallback();
        }
        self.buffered_file()?;
        Ok(())
    }

    fn check_bounds(&self, offset: u64, len: usize) -> Result<()> {
        if len == 0 {
            return Ok(());
        }
        let end = offset.checked_add(len as u64).ok_or_else(unexpected_eof)?;
        if end > self.len {
            return Err(unexpected_eof());
        }
        Ok(())
    }

    fn aligned_range(&self, offset: u64, len: usize) -> Option<(u64, u64, usize)> {
        if len == 0 {
            return Some((offset, offset, 0));
        }
        let align = self.alignment;
        let start = align_down(offset, align);
        let needed_end = offset.checked_add(len as u64)?;
        let end = align_up(needed_end, align)?;
        let range_len = usize::try_from(end.saturating_sub(start)).ok()?;
        Some((start, end, range_len))
    }

    fn read_span_buffered(&self, span: ReadSpan) -> Result<Bytes> {
        if span.len == 0 {
            return Ok(Bytes::new());
        }
        self.check_bounds(span.offset, span.len)?;
        let mut buf = vec![0u8; span.len];
        let file = self.buffered_file().map_err(Error::Io)?;
        read_exact_file(file, span.offset, &mut buf)?;
        Ok(Bytes::from(buf))
    }

    fn read_span_direct(&self, span: ReadSpan) -> Result<Bytes> {
        if span.len == 0 {
            return Ok(Bytes::new());
        }
        self.check_bounds(span.offset, span.len)?;
        let Some((start, end, range_len)) = self.aligned_range(span.offset, span.len) else {
            return self.read_span_buffered(span);
        };
        let required = usize::try_from(span.offset.saturating_add(span.len as u64) - start)
            .map_err(|_| Error::Io(io::Error::other("direct span too large")))?;
        let mut buf = self.pool.acquire(range_len, self.alignment)?;
        let Some(file) = self.direct_file.as_ref() else {
            self.pool.release(buf);
            return self.read_span_buffered(span);
        };
        match read_direct_once(file, start, &mut buf.as_mut_slice()[..range_len], required) {
            Ok(_) => {
                let rel = (span.offset - start) as usize;
                let bytes = Bytes::copy_from_slice(&buf.as_slice()[rel..rel + span.len]);
                self.stats.record_direct_bytes(span.len as u64, end - start);
                self.pool.release(buf);
                Ok(bytes)
            }
            Err(err) if direct_error_is_unsupported(&err) => {
                self.pool.release(buf);
                self.switch_to_buffered().map_err(Error::Io)?;
                self.read_span_buffered(span)
            }
            Err(err) => {
                self.pool.release(buf);
                Err(Error::Io(err))
            }
        }
    }

    pub(crate) fn read_span(&self, span: ReadSpan) -> Result<Bytes> {
        if self.is_direct() {
            self.read_span_direct(span)
        } else {
            self.read_span_buffered(span)
        }
    }

    pub(crate) fn read_exact_at(&self, offset: u64, buf: &mut [u8]) -> Result<()> {
        if buf.is_empty() {
            return Ok(());
        }
        self.check_bounds(offset, buf.len())?;
        if !self.is_direct() {
            let file = self.buffered_file().map_err(Error::Io)?;
            return read_exact_file(file, offset, buf);
        }
        let Some((start, end, range_len)) = self.aligned_range(offset, buf.len()) else {
            return self.read_into_buffered(offset, buf);
        };
        let required = usize::try_from(offset.saturating_add(buf.len() as u64) - start)
            .map_err(|_| Error::Io(io::Error::other("direct read too large")))?;
        let mut aligned = self.pool.acquire(range_len, self.alignment)?;
        let Some(file) = self.direct_file.as_ref() else {
            self.pool.release(aligned);
            return self.read_into_buffered(offset, buf);
        };
        match read_direct_once(
            file,
            start,
            &mut aligned.as_mut_slice()[..range_len],
            required,
        ) {
            Ok(_) => {
                let rel = (offset - start) as usize;
                buf.copy_from_slice(&aligned.as_slice()[rel..rel + buf.len()]);
                self.stats
                    .record_direct_bytes(buf.len() as u64, end - start);
                self.pool.release(aligned);
                Ok(())
            }
            Err(err) if direct_error_is_unsupported(&err) => {
                self.pool.release(aligned);
                self.switch_to_buffered().map_err(Error::Io)?;
                self.read_into_buffered(offset, buf)
            }
            Err(err) => {
                self.pool.release(aligned);
                Err(Error::Io(err))
            }
        }
    }

    fn read_into_buffered(&self, offset: u64, buf: &mut [u8]) -> Result<()> {
        let file = self.buffered_file().map_err(Error::Io)?;
        read_exact_file(file, offset, buf)
    }

    pub(crate) fn read_buffered_into(&self, offset: u64, buf: &mut [u8]) -> Result<()> {
        self.read_into_buffered(offset, buf)
    }

    pub(crate) fn read_multi_at(&self, spans: &[ReadSpan]) -> Vec<Result<Bytes>> {
        if spans.is_empty() {
            return Vec::new();
        }
        if spans.len() == 1 {
            return vec![self.read_span(spans[0])];
        }
        if self.is_direct()
            && let Some(out) = self.try_read_multi_direct(spans)
        {
            return out;
        }
        self.read_multi_buffered(spans)
    }

    fn try_read_multi_direct(&self, spans: &[ReadSpan]) -> Option<Vec<Result<Bytes>>> {
        struct DirectSpan {
            idx: usize,
            offset: u64,
            len: usize,
            start: u64,
            end: u64,
            needed_end: u64,
        }
        let mut out: Vec<Option<Result<Bytes>>> = (0..spans.len()).map(|_| None).collect();
        let mut pending = Vec::with_capacity(spans.len());
        for (idx, span) in spans.iter().enumerate() {
            if span.len == 0 {
                out[idx] = Some(Ok(Bytes::new()));
                continue;
            }
            if let Err(err) = self.check_bounds(span.offset, span.len) {
                out[idx] = Some(Err(err));
                continue;
            }
            let Some((start, end, _)) = self.aligned_range(span.offset, span.len) else {
                out[idx] = Some(self.read_span(*span));
                continue;
            };
            let Some(needed_end) = span.offset.checked_add(span.len as u64) else {
                out[idx] = Some(Err(unexpected_eof()));
                continue;
            };
            pending.push(DirectSpan {
                idx,
                offset: span.offset,
                len: span.len,
                start,
                end,
                needed_end,
            });
        }
        pending.sort_unstable_by_key(|p| (p.start, p.end));
        let mut pos = 0usize;
        while pos < pending.len() {
            let group_start = pos;
            let start = pending[pos].start;
            let mut end = pending[pos].end;
            let mut needed_end = pending[pos].needed_end;
            pos += 1;
            while pos < pending.len() {
                let next = &pending[pos];
                if next.start > end {
                    break;
                }
                end = end.max(next.end);
                needed_end = needed_end.max(next.needed_end);
                pos += 1;
            }
            let group = &pending[group_start..pos];
            let range_len = match usize::try_from(end - start) {
                Ok(v) => v,
                Err(_) => {
                    for item in group {
                        out[item.idx] =
                            Some(self.read_span_buffered(ReadSpan::new(item.offset, item.len)));
                    }
                    continue;
                }
            };
            let required = match usize::try_from(needed_end - start) {
                Ok(v) => v,
                Err(_) => {
                    for item in group {
                        out[item.idx] =
                            Some(self.read_span_buffered(ReadSpan::new(item.offset, item.len)));
                    }
                    continue;
                }
            };
            let mut buf = match self.pool.acquire(range_len, self.alignment) {
                Ok(buf) => buf,
                Err(err) => {
                    for item in group {
                        out[item.idx] = Some(Err(err.clone_error()));
                    }
                    continue;
                }
            };
            let Some(file) = self.direct_file.as_ref() else {
                self.pool.release(buf);
                self.switch_to_buffered().ok()?;
                return None;
            };
            match read_direct_once(file, start, &mut buf.as_mut_slice()[..range_len], required) {
                Ok(_) => {
                    let mut requested = 0u64;
                    for item in group {
                        let rel = (item.offset - start) as usize;
                        out[item.idx] = Some(Ok(Bytes::copy_from_slice(
                            &buf.as_slice()[rel..rel + item.len],
                        )));
                        requested += item.len as u64;
                    }
                    self.stats.record_direct_bytes(requested, end - start);
                    self.pool.release(buf);
                }
                Err(err) if direct_error_is_unsupported(&err) => {
                    self.pool.release(buf);
                    self.switch_to_buffered().ok()?;
                    return None;
                }
                Err(_) => {
                    self.pool.release(buf);
                    for item in group {
                        let single = ReadSpan::new(item.offset, item.len);
                        out[item.idx] = Some(self.read_span_buffered(single));
                    }
                }
            }
        }
        Some(
            out.into_iter()
                .map(|slot| {
                    slot.unwrap_or_else(|| {
                        Err(Error::InvalidState("missing direct batch result".into()))
                    })
                })
                .collect(),
        )
    }

    fn read_multi_buffered(&self, spans: &[ReadSpan]) -> Vec<Result<Bytes>> {
        struct BufferedSpan {
            idx: usize,
            span: ReadSpan,
        }
        let mut out: Vec<Option<Result<Bytes>>> = (0..spans.len()).map(|_| None).collect();
        let mut pending = Vec::with_capacity(spans.len());
        for (idx, &span) in spans.iter().enumerate() {
            if span.len == 0 {
                out[idx] = Some(Ok(Bytes::new()));
                continue;
            }
            if self.check_bounds(span.offset, span.len).is_err() {
                out[idx] = Some(self.read_span_buffered(span));
                continue;
            }
            pending.push(BufferedSpan { idx, span });
        }
        pending.sort_unstable_by_key(|p| (p.span.offset, p.span.len));
        let mut pos = 0usize;
        while pos < pending.len() {
            let group_start = pos;
            let start = pending[pos].span.offset;
            let mut end = start.saturating_add(pending[pos].span.len as u64);
            pos += 1;
            while pos < pending.len() {
                let next = &pending[pos].span;
                let next_end = next.offset.saturating_add(next.len as u64);
                if next.offset > end {
                    break;
                }
                end = end.max(next_end);
                pos += 1;
            }
            let group = &pending[group_start..pos];
            let total_len = match usize::try_from(end - start) {
                Ok(v) => v,
                Err(_) => {
                    for item in group {
                        out[item.idx] = Some(self.read_span_buffered(item.span));
                    }
                    continue;
                }
            };
            let mut buf = vec![0u8; total_len];
            let read_result = {
                let file = self.buffered_file().map_err(Error::Io);
                match file {
                    Ok(file) => read_exact_file(file, start, &mut buf),
                    Err(err) => Err(err),
                }
            };
            match read_result {
                Ok(()) => {
                    for item in group {
                        let rel = (item.span.offset - start) as usize;
                        out[item.idx] =
                            Some(Ok(Bytes::copy_from_slice(&buf[rel..rel + item.span.len])));
                    }
                }
                Err(_) => {
                    for item in group {
                        out[item.idx] = Some(self.read_span_buffered(item.span));
                    }
                }
            }
        }
        out.into_iter()
            .map(|slot| {
                slot.unwrap_or_else(|| {
                    Err(Error::InvalidState("missing buffered batch result".into()))
                })
            })
            .collect()
    }
}

/// 跨线程可见的 `OpenFile` 注册表, 供 `IoUringFs::read_multi_at` 跨文件识别底层 fd.
pub(crate) struct IoRegistry {
    files: RwLock<HashMap<usize, Arc<OpenFile>>>,
}

impl IoRegistry {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self {
            files: RwLock::new(HashMap::new()),
        })
    }

    pub(crate) fn insert(&self, key: usize, file: Arc<OpenFile>) {
        self.files.write().insert(key, file);
    }

    pub(crate) fn get(&self, key: usize) -> Option<Arc<OpenFile>> {
        self.files.read().get(&key).cloned()
    }

    pub(crate) fn remove(&self, key: usize) {
        self.files.write().remove(&key);
    }
}

/// AiDb `RandomAccessFile` 适配器, 仅包装 `OpenFile` 并在需要时注销注册表项.
pub(crate) struct IoRandomAccessFile {
    file: Arc<OpenFile>,
    registry: Option<Arc<IoRegistry>>,
}

impl IoRandomAccessFile {
    pub(crate) fn new(file: Arc<OpenFile>) -> Self {
        Self {
            file,
            registry: None,
        }
    }

    pub(crate) fn registered(file: Arc<OpenFile>, registry: Arc<IoRegistry>) -> Self {
        Self {
            file,
            registry: Some(registry),
        }
    }

    pub(crate) fn state(&self) -> &Arc<OpenFile> {
        &self.file
    }
}

impl RandomAccessFile for IoRandomAccessFile {
    fn read_exact_at(&self, offset: u64, buf: &mut [u8]) -> Result<()> {
        self.file.read_exact_at(offset, buf)
    }

    fn read_multi_at(&self, spans: &[ReadSpan]) -> Vec<Result<Bytes>> {
        self.file.stats().record_batch(spans.len());
        self.file.read_multi_at(spans)
    }

    fn len(&self) -> Result<u64> {
        Ok(self.file.len())
    }
}

impl Drop for IoRandomAccessFile {
    fn drop(&mut self) {
        if let Some(registry) = &self.registry {
            let key = self as *const Self as *const () as usize;
            registry.remove(key);
        }
    }
}
