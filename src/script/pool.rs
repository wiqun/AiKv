//! 线程独占 `!Send` `LuaSandbox` 专用工作线程池与每请求取消令牌注册表.

use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc;
use std::thread::{self, JoinHandle};

use bytes::Bytes;
use parking_lot::{Condvar, Mutex};

use crate::common::{Error, Result, ScriptConfig, ServerMetrics};
use crate::engine::CommandEngine;
use crate::script::sandbox::{
    LuaSandbox, ScriptBatchOutput, ScriptOutput, WorkerBatchInput, WorkerExecInput,
};

const WORKER_SPIN_ITERS: u32 = 64;
const MEM_SAMPLE_MASK: u64 = 15;

/// 单工作线程独占的在途状态槽位 (64B 对齐, `req_id` 一致性校验天然防 ABA, 零请求级堆分配与全局锁).
#[repr(align(64))]
pub(crate) struct WorkerActiveSlot {
    active_id: AtomicU64,
    cancel_id: AtomicU64,
    dirty_id: AtomicU64,
}

impl WorkerActiveSlot {
    fn new() -> Self {
        Self {
            active_id: AtomicU64::new(0),
            cancel_id: AtomicU64::new(0),
            dirty_id: AtomicU64::new(0),
        }
    }

    #[inline]
    pub(crate) fn begin(&self, req_id: u64) {
        self.active_id.store(req_id, Ordering::Release);
    }

    #[inline]
    pub(crate) fn end(&self) {
        self.active_id.store(0, Ordering::Release);
    }

    #[inline]
    pub(crate) fn mark_dirty(&self, req_id: u64) {
        if self.dirty_id.load(Ordering::Relaxed) != req_id {
            self.dirty_id.store(req_id, Ordering::Release);
        }
    }

    #[inline]
    pub(crate) fn is_cancelled(&self, req_id: u64) -> bool {
        self.cancel_id.load(Ordering::Acquire) == req_id
    }
}

/// 槽位执行期 RAII 守卫: 确保脚本返回/异常退出时必然复位 `active_id = 0`.
pub(crate) struct SlotActiveGuard<'a>(&'a WorkerActiveSlot);

impl<'a> SlotActiveGuard<'a> {
    #[inline]
    pub(crate) fn new(slot: &'a WorkerActiveSlot) -> Self {
        Self(slot)
    }
}

impl Drop for SlotActiveGuard<'_> {
    #[inline]
    fn drop(&mut self) {
        self.0.end();
    }
}

/// 无锁在途脚本注册表: 按工作线程数固定槽位, 支持精确取消 (`SCRIPT KILL`).
pub(crate) struct ActiveRegistry {
    next_id: AtomicU64,
    slots: Vec<Arc<WorkerActiveSlot>>,
}

impl ActiveRegistry {
    pub(crate) fn new(worker_threads: usize) -> Arc<Self> {
        let count = worker_threads.max(1);
        let slots = (0..count)
            .map(|_| Arc::new(WorkerActiveSlot::new()))
            .collect();
        Arc::new(Self {
            next_id: AtomicU64::new(1),
            slots,
        })
    }

    #[inline]
    pub(crate) fn allocate_id(&self) -> u64 {
        self.next_id.fetch_add(1, Ordering::Relaxed)
    }

    fn slot(&self, idx: usize) -> Arc<WorkerActiveSlot> {
        Arc::clone(&self.slots[idx])
    }

    /// 遵循 Redis `SCRIPT KILL` 语义: 空闲返回 `NOTBUSY`, 全写脏返回 `UNKILLABLE`, 否则取消最早的只读脚本.
    pub(crate) fn kill_oldest_killable(&self) -> Result<()> {
        let mut any_running = false;
        let mut oldest: Option<(u64, &Arc<WorkerActiveSlot>)> = None;
        for slot in &self.slots {
            let id = slot.active_id.load(Ordering::Acquire);
            if id == 0 {
                continue;
            }
            any_running = true;
            if slot.dirty_id.load(Ordering::Acquire) != id
                && oldest.is_none_or(|(old_id, _)| id < old_id)
            {
                oldest = Some((id, slot));
            }
        }
        if !any_running {
            return Err(Error::Script(
                "NOTBUSY No scripts in execution right now.".into(),
            ));
        }
        if let Some((target_id, slot)) = oldest {
            slot.cancel_id.store(target_id, Ordering::Release);
            Ok(())
        } else {
            Err(Error::Script(
                "UNKILLABLE Sorry the script already executed write commands against the dataset."
                    .into(),
            ))
        }
    }

    #[cfg(test)]
    pub(crate) fn kill_by_id(&self, id: u64) -> Result<()> {
        let Some(slot) = self
            .slots
            .iter()
            .find(|s| s.active_id.load(Ordering::Acquire) == id)
        else {
            return Err(Error::Script(
                "NOTBUSY No matching script request in execution.".into(),
            ));
        };
        if slot.dirty_id.load(Ordering::Acquire) == id {
            return Err(Error::Script(
                "UNKILLABLE Sorry the script already executed write commands against the dataset."
                    .into(),
            ));
        }
        slot.cancel_id.store(id, Ordering::Release);
        Ok(())
    }
}

pub(crate) enum WorkerTask {
    Exec {
        req_id: u64,
        input: WorkerExecInput,
        on_done: Box<dyn FnOnce(Result<ScriptOutput>) + Send + 'static>,
    },
    ExecBatch {
        req_id: u64,
        input: WorkerBatchInput,
        on_done: Box<dyn FnOnce(Result<ScriptBatchOutput>) + Send + 'static>,
    },
    Validate {
        source: Bytes,
        on_done: Box<dyn FnOnce(Result<()>) + Send + 'static>,
    },
}

struct QueueState {
    tasks: VecDeque<WorkerTask>,
    waiting_workers: usize,
    closed: bool,
}

struct PoolShared {
    queue: Mutex<QueueState>,
    cvar: Condvar,
    pending_tasks: AtomicUsize,
}

/// 专用 OS 线程池, 每线程独占 `1` 个 `!Send` `LuaSandbox`.
pub(crate) struct WorkerPool {
    shared: Arc<PoolShared>,
    worker_mem_bytes: Vec<Arc<AtomicUsize>>,
    handles: Vec<JoinHandle<()>>,
}

impl WorkerPool {
    pub(crate) fn start(
        worker_threads: usize,
        cfg: &ScriptConfig,
        engine: Arc<CommandEngine>,
        epoch: Arc<dyn Fn() -> u64 + Send + Sync>,
        active: &Arc<ActiveRegistry>,
        metrics: Option<Arc<ServerMetrics>>,
    ) -> Result<Self> {
        let count = worker_threads.max(1);
        let shared = Arc::new(PoolShared {
            queue: Mutex::new(QueueState {
                tasks: VecDeque::new(),
                waiting_workers: 0,
                closed: false,
            }),
            cvar: Condvar::new(),
            pending_tasks: AtomicUsize::new(0),
        });
        let mut handles = Vec::with_capacity(count);
        let mut init_rxs = Vec::with_capacity(count);
        let mut worker_mem_bytes = Vec::with_capacity(count);

        for idx in 0..count {
            let (tx, rx) = mpsc::sync_channel::<Result<()>>(1);
            init_rxs.push(rx);
            let sh = Arc::clone(&shared);
            let eng = Arc::clone(&engine);
            let ep = Arc::clone(&epoch);
            let slot = active.slot(idx);
            let scfg = cfg.clone();
            let mem = Arc::new(AtomicUsize::new(0));
            let mem_w = Arc::clone(&mem);
            let metrics_w = metrics.clone();
            worker_mem_bytes.push(mem);
            let handle = thread::Builder::new()
                .name(format!("aikv-lua-{idx}"))
                .spawn(move || worker_loop(scfg, sh, eng, ep, slot, mem_w, metrics_w, tx))
                .map_err(|e| Error::Script(format!("failed spawning Lua worker thread: {e}")))?;
            handles.push(handle);
        }

        for rx in init_rxs {
            rx.recv()
                .map_err(|_| Error::Script("Lua worker exited during initialization".into()))??;
        }
        Ok(Self {
            shared,
            worker_mem_bytes,
            handles,
        })
    }

    pub(crate) fn used_memory_bytes(&self) -> usize {
        self.worker_mem_bytes
            .iter()
            .map(|m| m.load(Ordering::Relaxed))
            .sum()
    }

    pub(crate) fn submit(&self, task: WorkerTask) -> Result<()> {
        let mut guard = self.shared.queue.lock();
        if guard.closed {
            return Err(Error::Script("script worker pool is shutting down".into()));
        }
        guard.tasks.push_back(task);
        self.shared.pending_tasks.fetch_add(1, Ordering::Release);
        if guard.waiting_workers > 0 {
            self.shared.cvar.notify_one();
        }
        Ok(())
    }
}

impl Drop for WorkerPool {
    fn drop(&mut self) {
        {
            let mut guard = self.shared.queue.lock();
            guard.closed = true;
            self.shared.pending_tasks.fetch_add(1, Ordering::Release);
            self.shared.cvar.notify_all();
        }
        for handle in self.handles.drain(..) {
            let _ = handle.join();
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn worker_loop(
    cfg: ScriptConfig,
    shared: Arc<PoolShared>,
    engine: Arc<CommandEngine>,
    epoch: Arc<dyn Fn() -> u64 + Send + Sync>,
    slot: Arc<WorkerActiveSlot>,
    mem_bytes: Arc<AtomicUsize>,
    metrics: Option<Arc<ServerMetrics>>,
    init_tx: mpsc::SyncSender<Result<()>>,
) {
    let mut sandbox = match LuaSandbox::new(&cfg, engine, metrics) {
        Ok(sb) => {
            mem_bytes.store(sb.used_memory(), Ordering::Relaxed);
            let _ = init_tx.send(Ok(()));
            sb
        }
        Err(err) => {
            let _ = init_tx.send(Err(err));
            return;
        }
    };

    let mut just_worked = false;
    let mut exec_count = 0u64;
    loop {
        if just_worked && shared.pending_tasks.load(Ordering::Acquire) == 0 {
            for _ in 0..WORKER_SPIN_ITERS {
                std::hint::spin_loop();
                if shared.pending_tasks.load(Ordering::Acquire) != 0 {
                    break;
                }
            }
        }
        let task = {
            let mut guard = shared.queue.lock();
            while guard.tasks.is_empty() && !guard.closed {
                guard.waiting_workers += 1;
                shared.cvar.wait(&mut guard);
                guard.waiting_workers = guard.waiting_workers.saturating_sub(1);
            }
            if guard.closed && guard.tasks.is_empty() {
                break;
            }
            guard.tasks.pop_front()
        };
        let Some(task) = task else {
            just_worked = false;
            continue;
        };
        shared.pending_tasks.fetch_sub(1, Ordering::Relaxed);
        just_worked = true;
        match task {
            WorkerTask::Exec {
                req_id,
                input,
                on_done,
            } => {
                let res = sandbox.execute(epoch(), req_id, &slot, &input);
                exec_count = exec_count.wrapping_add(1);
                if (exec_count & MEM_SAMPLE_MASK) == 0 || res.is_err() {
                    mem_bytes.store(sandbox.used_memory(), Ordering::Relaxed);
                }
                on_done(res);
            }
            WorkerTask::ExecBatch {
                req_id,
                input,
                on_done,
            } => {
                let res = sandbox.execute_batch(epoch(), req_id, &slot, &input);
                exec_count = exec_count.wrapping_add(1);
                if (exec_count & MEM_SAMPLE_MASK) == 0 || res.is_err() {
                    mem_bytes.store(sandbox.used_memory(), Ordering::Relaxed);
                }
                on_done(res);
            }
            WorkerTask::Validate { source, on_done } => {
                let res = sandbox.validate_syntax(&source);
                mem_bytes.store(sandbox.used_memory(), Ordering::Relaxed);
                on_done(res);
            }
        }
    }
}
