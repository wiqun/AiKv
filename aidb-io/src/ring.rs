//! 最小同步 `io_uring` 封装: 仅实现批量 `READ` 提交与等待, 队列深度可配.

use std::io;
use std::mem::size_of;
use std::ptr;
use std::sync::atomic::{AtomicU32, Ordering};

use crate::file::OpenFile;
use aidb::ReadSpan;

const IORING_OP_READ: u8 = 22;
const IORING_ENTER_GETEVENTS: u32 = 1 << 0;
const IORING_OFF_SQ_RING: i64 = 0;
const IORING_OFF_CQ_RING: i64 = 0x800_0000;
const IORING_OFF_SQES: i64 = 0x1000_0000;
const IORING_FEAT_SINGLE_MMAP: u32 = 1 << 0;

#[repr(C)]
#[derive(Clone, Copy)]
struct IoUringSqringOffsets {
    head: u32,
    tail: u32,
    ring_mask: u32,
    ring_entries: u32,
    flags: u32,
    dropped: u32,
    array: u32,
    resv1: u32,
    user_addr: u64,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct IoUringCqringOffsets {
    head: u32,
    tail: u32,
    ring_mask: u32,
    ring_entries: u32,
    overflow: u32,
    cqes: u32,
    flags: u32,
    resv1: u32,
    user_addr: u64,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct IoUringParams {
    sq_entries: u32,
    cq_entries: u32,
    flags: u32,
    sq_thread_cpu: u32,
    sq_thread_idle: u32,
    features: u32,
    wq_fd: u32,
    resv: [u32; 3],
    sq_off: IoUringSqringOffsets,
    cq_off: IoUringCqringOffsets,
}

#[repr(C)]
struct IoUringSqe {
    opcode: u8,
    flags: u8,
    ioprio: u16,
    fd: i32,
    off: u64,
    addr: u64,
    len: u32,
    rw_flags: u32,
    user_data: u64,
    buf_index: u16,
    personality: u16,
    splice_fd_in: i32,
    addr3: u64,
    pad2: u64,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct IoUringCqe {
    user_data: u64,
    res: i32,
    flags: u32,
}

/// 单条异步读描述.
pub(crate) struct UringRead {
    pub(crate) fd: i32,
    pub(crate) offset: u64,
    pub(crate) ptr: *mut u8,
    pub(crate) len: u32,
}

/// 同步提交并等待完成的单 ring 队列.
pub(crate) struct IoUringRing {
    fd: i32,
    params: IoUringParams,
    sq_ring: *mut u8,
    sq_ring_len: usize,
    cq_ring: *mut u8,
    cq_ring_len: usize,
    sqes: *mut IoUringSqe,
    sqes_len: usize,
    shared_mmap: bool,
}

// SAFETY: ring 仅通过 `Mutex` 串行访问, 指针指向进程内 mmap 区域且生命周期与 ring 绑定.
unsafe impl Send for IoUringRing {}

fn clone_io_error(err: &io::Error) -> io::Error {
    if let Some(code) = err.raw_os_error() {
        io::Error::from_raw_os_error(code)
    } else {
        io::Error::new(err.kind(), err.to_string())
    }
}

fn all_errors(ops: &[UringRead], err: &io::Error) -> Vec<io::Result<u32>> {
    (0..ops.len()).map(|_| Err(clone_io_error(err))).collect()
}

#[cfg(target_os = "linux")]
fn syscall_setup(entries: u32, params: &mut IoUringParams) -> io::Result<i32> {
    // SAFETY: 传入合法队列深度和已初始化参数结构; 返回值按 fd/负错误码处理.
    let ret = unsafe {
        libc::syscall(
            libc::SYS_io_uring_setup,
            entries,
            params as *mut IoUringParams,
        )
    };
    if ret < 0 {
        return Err(io::Error::last_os_error());
    }
    i32::try_from(ret).map_err(|_| io::Error::other("io_uring fd overflow"))
}

#[cfg(target_os = "linux")]
fn syscall_enter(fd: i32, to_submit: u32, min_complete: u32, flags: u32) -> io::Result<i32> {
    // SAFETY: 参数与 `io_uring_enter` ABI 一致, 无额外 sigset.
    let ret = unsafe {
        libc::syscall(
            libc::SYS_io_uring_enter,
            fd,
            to_submit,
            min_complete,
            flags,
            0usize,
            0usize,
        )
    };
    if ret < 0 {
        return Err(io::Error::last_os_error());
    }
    i32::try_from(ret).map_err(|_| io::Error::other("io_uring_enter result overflow"))
}

impl IoUringRing {
    #[cfg(target_os = "linux")]
    pub(crate) fn new(queue_depth: usize) -> io::Result<Self> {
        let entries = queue_depth.clamp(1, 4096).next_power_of_two() as u32;
        let mut params = IoUringParams {
            sq_entries: 0,
            cq_entries: 0,
            flags: 0,
            sq_thread_cpu: 0,
            sq_thread_idle: 0,
            features: 0,
            wq_fd: 0,
            resv: [0; 3],
            sq_off: IoUringSqringOffsets {
                head: 0,
                tail: 0,
                ring_mask: 0,
                ring_entries: 0,
                flags: 0,
                dropped: 0,
                array: 0,
                resv1: 0,
                user_addr: 0,
            },
            cq_off: IoUringCqringOffsets {
                head: 0,
                tail: 0,
                ring_mask: 0,
                ring_entries: 0,
                overflow: 0,
                cqes: 0,
                flags: 0,
                resv1: 0,
                user_addr: 0,
            },
        };
        let fd = syscall_setup(entries, &mut params)?;
        let mut ring = Self {
            fd,
            params,
            sq_ring: ptr::null_mut(),
            sq_ring_len: 0,
            cq_ring: ptr::null_mut(),
            cq_ring_len: 0,
            sqes: ptr::null_mut(),
            sqes_len: 0,
            shared_mmap: false,
        };
        let sq_ring_sz =
            params.sq_off.array as usize + params.sq_entries as usize * size_of::<u32>();
        let cq_ring_sz =
            params.cq_off.cqes as usize + params.cq_entries as usize * size_of::<IoUringCqe>();
        if params.features & IORING_FEAT_SINGLE_MMAP != 0 {
            let len = sq_ring_sz.max(cq_ring_sz);
            let mapped = map_ring(fd, len, IORING_OFF_SQ_RING)?;
            ring.sq_ring = mapped;
            ring.sq_ring_len = len;
            ring.cq_ring = mapped;
            ring.cq_ring_len = 0;
            ring.shared_mmap = true;
        } else {
            ring.sq_ring = map_ring(fd, sq_ring_sz, IORING_OFF_SQ_RING)?;
            ring.sq_ring_len = sq_ring_sz;
            ring.cq_ring = map_ring(fd, cq_ring_sz, IORING_OFF_CQ_RING)?;
            ring.cq_ring_len = cq_ring_sz;
        }
        let sqes_len = params.sq_entries as usize * size_of::<IoUringSqe>();
        // SAFETY: mmap 返回的 SQEs 区域按内核要求对齐且长度匹配队列项数.
        let mapped = unsafe {
            libc::mmap(
                ptr::null_mut(),
                sqes_len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                fd,
                IORING_OFF_SQES as libc::off_t,
            )
        };
        if mapped == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        ring.sqes = mapped as *mut IoUringSqe;
        ring.sqes_len = sqes_len;
        Ok(ring)
    }

    #[cfg(not(target_os = "linux"))]
    pub(crate) fn new(_queue_depth: usize) -> io::Result<Self> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "io_uring is only supported on Linux",
        ))
    }

    pub(crate) fn capacity(&self) -> usize {
        self.params.sq_entries as usize
    }

    pub(crate) fn submit_reads(&mut self, ops: &[UringRead]) -> Vec<io::Result<u32>> {
        if ops.is_empty() {
            return Vec::new();
        }
        if ops.len() > self.capacity() {
            return all_errors(
                ops,
                &io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "io_uring batch exceeds ring size",
                ),
            );
        }
        // SAFETY: 所有指针均指向本 ring 的 mmap 区域, 偏移与原子访问满足内核 ABI.
        unsafe {
            let sq_head_ptr = self.sq_ring.add(self.params.sq_off.head as usize);
            let sq_tail_ptr = self.sq_ring.add(self.params.sq_off.tail as usize);
            let sq_mask_ptr = self.sq_ring.add(self.params.sq_off.ring_mask as usize);
            let head = load_atomic(sq_head_ptr);
            let tail = load_atomic(sq_tail_ptr);
            let mask = load_atomic(sq_mask_ptr);
            if tail.wrapping_sub(head) as usize + ops.len() > self.capacity() {
                return all_errors(
                    ops,
                    &io::Error::new(io::ErrorKind::WouldBlock, "io_uring SQ ring is full"),
                );
            }
            let array = self.sq_ring.add(self.params.sq_off.array as usize) as *mut u32;
            for (i, op) in ops.iter().enumerate() {
                let slot = tail.wrapping_add(i as u32) & mask;
                let sqe = self.sqes.add(slot as usize);
                ptr::write_bytes(sqe as *mut u8, 0, size_of::<IoUringSqe>());
                (*sqe).opcode = IORING_OP_READ;
                (*sqe).fd = op.fd;
                (*sqe).off = op.offset;
                (*sqe).addr = op.ptr as u64;
                (*sqe).len = op.len;
                (*sqe).user_data = i as u64;
                *array.add(slot as usize) = slot;
            }
            store_atomic(sq_tail_ptr, tail.wrapping_add(ops.len() as u32));
        }

        let mut submitted = 0usize;
        while submitted < ops.len() {
            let remaining = (ops.len() - submitted) as u32;
            match syscall_enter(self.fd, remaining, 0, 0) {
                Ok(n) => {
                    if n <= 0 {
                        let err = io::Error::other("io_uring submitted no requests");
                        return all_errors(ops, &err);
                    }
                    submitted = (submitted + n as usize).min(ops.len());
                }
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(err) => return all_errors(ops, &err),
            }
        }

        let mut results: Vec<Option<io::Result<u32>>> = (0..ops.len()).map(|_| None).collect();
        // SAFETY: CQ ring 指针同样来自本 ring mmap, 队列总项数与提交数一致.
        unsafe {
            let cq_head_ptr = self.cq_ring.add(self.params.cq_off.head as usize);
            let cq_tail_ptr = self.cq_ring.add(self.params.cq_off.tail as usize);
            let cq_mask_ptr = self.cq_ring.add(self.params.cq_off.ring_mask as usize);
            let cqes = self.cq_ring.add(self.params.cq_off.cqes as usize) as *const IoUringCqe;
            let mut cq_head = load_atomic(cq_head_ptr);
            let mut seen = 0usize;
            while seen < ops.len() {
                let cq_tail = load_atomic(cq_tail_ptr);
                let mask = load_atomic(cq_mask_ptr);
                while cq_head != cq_tail {
                    let cqe = ptr::read_volatile(cqes.add((cq_head & mask) as usize));
                    cq_head = cq_head.wrapping_add(1);
                    let idx = cqe.user_data as usize;
                    if idx < results.len() {
                        let res = if cqe.res >= 0 {
                            Ok(cqe.res as u32)
                        } else {
                            Err(io::Error::from_raw_os_error(-cqe.res))
                        };
                        results[idx] = Some(res);
                        seen += 1;
                    }
                }
                store_atomic(cq_head_ptr, cq_head);
                if seen >= ops.len() {
                    break;
                }
                let wait = (ops.len() - seen) as u32;
                match syscall_enter(self.fd, 0, wait, IORING_ENTER_GETEVENTS) {
                    Ok(_) => {}
                    Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
                    Err(err) => {
                        for slot in results.iter_mut() {
                            if slot.is_none() {
                                *slot = Some(Err(clone_io_error(&err)));
                            }
                        }
                        break;
                    }
                }
            }
        }
        results
            .into_iter()
            .map(|slot| {
                slot.unwrap_or_else(|| Err(io::Error::other("missing io_uring completion")))
            })
            .collect()
    }
}

impl Drop for IoUringRing {
    fn drop(&mut self) {
        // SAFETY: 仅释放本结构已成功 mmap 的区域并关闭 setup 返回的 fd.
        unsafe {
            if !self.sq_ring.is_null() && self.sq_ring_len > 0 {
                libc::munmap(self.sq_ring as *mut libc::c_void, self.sq_ring_len);
            }
            if !self.shared_mmap && !self.cq_ring.is_null() && self.cq_ring_len > 0 {
                libc::munmap(self.cq_ring as *mut libc::c_void, self.cq_ring_len);
            }
            if !self.sqes.is_null() && self.sqes_len > 0 {
                libc::munmap(self.sqes as *mut libc::c_void, self.sqes_len);
            }
            if self.fd >= 0 {
                libc::close(self.fd);
            }
        }
    }
}

unsafe fn load_atomic(ptr: *mut u8) -> u32 {
    // SAFETY: 调用方保证指针指向 4 字节对齐的共享 ring 字段.
    unsafe { (*(ptr as *const AtomicU32)).load(Ordering::Acquire) }
}

unsafe fn store_atomic(ptr: *mut u8, value: u32) {
    // SAFETY: 调用方保证指针指向 4 字节对齐的共享 ring 字段.
    unsafe { (*(ptr as *const AtomicU32)).store(value, Ordering::Release) };
}

#[cfg(target_os = "linux")]
fn map_ring(fd: i32, len: usize, offset: i64) -> io::Result<*mut u8> {
    // SAFETY: fd 来自 io_uring_setup, len/offset 为内核定义的 ring 区域.
    let mapped = unsafe {
        libc::mmap(
            ptr::null_mut(),
            len,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_SHARED,
            fd,
            offset as libc::off_t,
        )
    };
    if mapped == libc::MAP_FAILED {
        return Err(io::Error::last_os_error());
    }
    Ok(mapped as *mut u8)
}

/// 计算文件组内每个请求的读取计划: 返回 `(start, read_len, required_len, items)`.
pub(crate) struct GroupItem {
    pub(crate) idx: usize,
    pub(crate) rel: usize,
    pub(crate) len: usize,
}

pub(crate) struct PlannedGroup {
    pub(crate) file: std::sync::Arc<OpenFile>,
    pub(crate) start: u64,
    pub(crate) read_len: usize,
    pub(crate) required_len: usize,
    pub(crate) direct: bool,
    pub(crate) items: Vec<GroupItem>,
}

struct PlanSpan {
    idx: usize,
    offset: u64,
    len: usize,
    start: u64,
    end: u64,
    needed_end: u64,
}

/// 对单个文件的请求按当前是否 Direct I/O 合并为对齐或精确连续读组.
pub(crate) fn plan_file_groups(
    file_key: usize,
    file: &std::sync::Arc<OpenFile>,
    spans: &[(usize, ReadSpan)],
    out: &mut [Option<aidb::Result<bytes::Bytes>>],
) -> Vec<PlannedGroup> {
    let direct = file.is_direct();
    let align = file.alignment();
    let mut spans_sorted = Vec::with_capacity(spans.len());
    for &(orig_idx, span) in spans {
        if span.len == 0 {
            out[orig_idx] = Some(Ok(bytes::Bytes::new()));
            continue;
        }
        let bad = span
            .offset
            .checked_add(span.len as u64)
            .is_none_or(|end| end > file.len());
        if bad {
            out[orig_idx] = Some(Err(aidb::Error::Io(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "unexpected EOF in batch read",
            ))));
            continue;
        }
        if direct {
            let start = crate::align::align_down(span.offset, align);
            let needed_end = span.offset + span.len as u64;
            let Some(end) = crate::align::align_up(needed_end, align) else {
                out[orig_idx] = Some(Err(aidb::Error::Io(io::Error::other(
                    "aligned range overflow",
                ))));
                continue;
            };
            spans_sorted.push(PlanSpan {
                idx: orig_idx,
                offset: span.offset,
                len: span.len,
                start,
                end,
                needed_end,
            });
        } else {
            let end = span.offset + span.len as u64;
            spans_sorted.push(PlanSpan {
                idx: orig_idx,
                offset: span.offset,
                len: span.len,
                start: span.offset,
                end,
                needed_end: end,
            });
        }
    }
    if spans_sorted.is_empty() {
        return Vec::new();
    }
    spans_sorted.sort_unstable_by_key(|s| (s.start, s.end));
    let mut groups = Vec::new();
    let mut pos = 0usize;
    while pos < spans_sorted.len() {
        let group_start = pos;
        let start = spans_sorted[pos].start;
        let mut end = spans_sorted[pos].end;
        let mut needed_end = spans_sorted[pos].needed_end;
        pos += 1;
        while pos < spans_sorted.len() {
            let next = &spans_sorted[pos];
            if next.start > end {
                break;
            }
            end = end.max(next.end);
            needed_end = needed_end.max(next.needed_end);
            pos += 1;
        }
        let group = &spans_sorted[group_start..pos];
        let Ok(read_len) = usize::try_from(end - start) else {
            for item in group {
                out[item.idx] = Some(Err(aidb::Error::Io(io::Error::other(
                    "batch read range too large",
                ))));
            }
            continue;
        };
        let Ok(required_len) = usize::try_from(needed_end - start) else {
            for item in group {
                out[item.idx] = Some(Err(aidb::Error::Io(io::Error::other(
                    "batch read range too large",
                ))));
            }
            continue;
        };
        let mut items = Vec::with_capacity(group.len());
        let mut requested = 0u64;
        for item in group {
            items.push(GroupItem {
                idx: item.idx,
                rel: (item.offset - start) as usize,
                len: item.len,
            });
            requested += item.len as u64;
        }
        if direct {
            file.stats().record_direct_bytes(requested, end - start);
        }
        let _ = file_key;
        groups.push(PlannedGroup {
            file: std::sync::Arc::clone(file),
            start,
            read_len,
            required_len,
            direct,
            items,
        });
    }
    groups
}
