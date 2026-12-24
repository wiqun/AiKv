//! 对齐缓冲区池, Direct I/O 对齐探测与辅助函数.

use std::alloc::{Layout, alloc_zeroed, dealloc};
use std::ffi::CString;
use std::fs::{File, OpenOptions};
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::ptr::NonNull;
use std::sync::Arc;

use aidb::{Error, Result};
use parking_lot::Mutex;

use crate::stats::IoStatsHandle;

pub(crate) const DEFAULT_DIRECT_ALIGNMENT: usize = 4096;
pub(crate) const MAX_DIRECT_ALIGNMENT: usize = 65536;

/// 对齐堆缓冲区, `Drop` 时按原始布局释放.
pub(crate) struct AlignedBuf {
    ptr: NonNull<u8>,
    len: usize,
    align: usize,
}

impl AlignedBuf {
    pub(crate) fn alloc(len: usize, align: usize) -> Result<Self> {
        let size = len.max(1);
        let align = align.max(1).next_power_of_two();
        let layout = Layout::from_size_align(size, align)
            .map_err(|e| Error::Io(io::Error::other(format!("invalid aligned layout: {e}"))))?;
        // SAFETY: `layout` 合法且尺寸非零, 返回指针交由本结构独占并通过 Drop 释放.
        let raw = unsafe { alloc_zeroed(layout) };
        let ptr = NonNull::new(raw)
            .ok_or_else(|| Error::Io(io::Error::other("aligned allocation failed")))?;
        Ok(Self {
            ptr,
            len: size,
            align,
        })
    }

    pub(crate) fn as_ptr(&self) -> *mut u8 {
        self.ptr.as_ptr()
    }

    pub(crate) fn as_slice(&self) -> &[u8] {
        // SAFETY: 指针有效且长度来自分配布局, 生命周期与 self 绑定.
        unsafe { std::slice::from_raw_parts(self.ptr.as_ptr(), self.len) }
    }

    pub(crate) fn as_mut_slice(&mut self) -> &mut [u8] {
        // SAFETY: 指针有效且独占可变借用.
        unsafe { std::slice::from_raw_parts_mut(self.ptr.as_ptr(), self.len) }
    }
}

impl Drop for AlignedBuf {
    fn drop(&mut self) {
        let Ok(layout) = Layout::from_size_align(self.len, self.align) else {
            return;
        };
        // SAFETY: 指针来自同布局 `alloc_zeroed`, 仅释放一次.
        unsafe { dealloc(self.ptr.as_ptr(), layout) };
    }
}

// SAFETY: `AlignedBuf` 独占一块可安全跨线程转移/共享访问的堆内存.
unsafe impl Send for AlignedBuf {}
unsafe impl Sync for AlignedBuf {}

/// 有界对齐缓冲区池, 供 Direct I/O 与 io_uring 批量读复用 bounce buffer.
pub(crate) struct BufferPool {
    cache: Mutex<Vec<AlignedBuf>>,
    max_cached: usize,
    stats: IoStatsHandle,
}

impl BufferPool {
    pub(crate) fn new(max_cached: usize, stats: IoStatsHandle) -> Arc<Self> {
        Arc::new(Self {
            cache: Mutex::new(Vec::new()),
            max_cached: max_cached.max(1),
            stats,
        })
    }

    pub(crate) fn acquire(&self, min_len: usize, align: usize) -> Result<AlignedBuf> {
        let align = align.max(1).next_power_of_two();
        let mut cache = self.cache.lock();
        if let Some(pos) = cache
            .iter()
            .position(|buf| buf.len >= min_len && buf.align >= align)
        {
            let buf = cache.swap_remove(pos);
            drop(cache);
            self.stats.record_buffer_reuse();
            return Ok(buf);
        }
        drop(cache);
        AlignedBuf::alloc(min_len, align)
    }

    pub(crate) fn release(&self, buf: AlignedBuf) {
        let mut cache = self.cache.lock();
        if cache.len() < self.max_cached {
            cache.push(buf);
        }
    }
}

pub(crate) fn align_down(offset: u64, align: usize) -> u64 {
    let align = align as u64;
    offset & !(align - 1)
}

pub(crate) fn align_up(offset: u64, align: usize) -> Option<u64> {
    let align = align as u64;
    offset.checked_add(align - 1).map(|v| v & !(align - 1))
}

pub(crate) fn direct_error_is_unsupported(err: &io::Error) -> bool {
    matches!(
        err.raw_os_error(),
        Some(code)
            if code == libc::EINVAL
                || code == libc::EOPNOTSUPP
                || code == libc::ENOSYS
    )
}

pub(crate) fn open_buffered(path: &Path) -> io::Result<File> {
    OpenOptions::new().read(true).open(path)
}

#[cfg(target_os = "linux")]
pub(crate) fn open_direct(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECT)
        .open(path)
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn open_direct(_path: &Path) -> io::Result<File> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "O_DIRECT is only supported on Linux",
    ))
}

#[cfg(target_os = "linux")]
#[repr(C)]
#[derive(Clone, Copy)]
struct StatxTimestamp {
    tv_sec: i64,
    tv_nsec: u32,
    reserved: i32,
}

#[cfg(target_os = "linux")]
#[repr(C)]
#[derive(Clone, Copy)]
struct Statx {
    stx_mask: u32,
    stx_blksize: u32,
    stx_attributes: u64,
    stx_nlink: u32,
    stx_uid: u32,
    stx_gid: u32,
    stx_mode: u16,
    spare0: u16,
    stx_ino: u64,
    stx_size: u64,
    stx_blocks: u64,
    stx_attributes_mask: u64,
    stx_atime: StatxTimestamp,
    stx_btime: StatxTimestamp,
    stx_ctime: StatxTimestamp,
    stx_mtime: StatxTimestamp,
    stx_rdev_major: u32,
    stx_rdev_minor: u32,
    stx_dev_major: u32,
    stx_dev_minor: u32,
    stx_mnt_id: u64,
    stx_dio_mem_align: u32,
    stx_dio_offset_align: u32,
    stx_subvol: u64,
    stx_atomic_write_unit_min: u32,
    stx_atomic_write_unit_max: u32,
    stx_atomic_write_segments_max: u32,
    stx_dio_read_offset_align: u32,
    stx_atomic_write_unit_max_opt: u32,
    spare2: [u32; 1],
    spare3: [u64; 8],
}

/// 探测文件系统 `STATX_DIOALIGN` 返回的直接 I/O 对齐要求.
#[cfg(target_os = "linux")]
pub(crate) fn detect_direct_alignment(path: &Path) -> Option<usize> {
    const STATX_DIOALIGN: u32 = 0x0000_2000;
    let cstr = CString::new(path.as_os_str().as_bytes()).ok()?;
    let mut stx = std::mem::MaybeUninit::<Statx>::zeroed();
    // SAFETY: `statx` 接收合法路径与已初始化缓冲区; 失败时返回负错误码.
    let rc = unsafe {
        libc::syscall(
            libc::SYS_statx,
            libc::AT_FDCWD,
            cstr.as_ptr(),
            0u32,
            STATX_DIOALIGN,
            stx.as_mut_ptr(),
        )
    };
    if rc != 0 {
        return None;
    }
    // SAFETY: 系统调用成功返回时已写入完整 `Statx`.
    let stx = unsafe { stx.assume_init() };
    if stx.stx_mask & STATX_DIOALIGN == 0 {
        return None;
    }
    let offset_align = if stx.stx_dio_read_offset_align != 0 {
        stx.stx_dio_read_offset_align
    } else {
        stx.stx_dio_offset_align
    };
    let align = (stx.stx_dio_mem_align as usize)
        .max(offset_align as usize)
        .max(512);
    if align > MAX_DIRECT_ALIGNMENT {
        return None;
    }
    Some(align.next_power_of_two())
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn detect_direct_alignment(_path: &Path) -> Option<usize> {
    None
}
