//! 线程独占 `!Send` `LuaSandbox` 专用工作线程池与每请求取消令牌注册表.

use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc;
use std::thread::{self, JoinHandle};

use bytes::Bytes;
use parking_lot::{Condvar, Mutex};

use crate::common::{Error, Result, ScriptConfig};
use crate::engine::CommandEngine;
use crate::script::sandbox::{LuaSandbox, ScriptOutput, WorkerExecInput};

/// 单次脚本请求共享的取消与写脏原子标志.
pub(crate) struct ActiveFlags {
    cancel: AtomicBool,
    dirty: AtomicBool,
}

impl ActiveFlags {
    pub(crate) fn new() -> Self {
        Self {
            cancel: AtomicBool::new(false),
            dirty: AtomicBool::new(false),
        }
    }

    pub(crate) fn cancel(&self) {
        self.cancel.store(true, Ordering::Release);
    }

    pub(crate) fn is_cancelled(&self) -> bool {
        self.cancel.load(Ordering::Acquire)
    }

    pub(crate) fn mark_dirty(&self) {
        if !self.dirty.load(Ordering::Relaxed) {
            self.dirty.store(true, Ordering::Release);
        }
    }

    pub(crate) fn is_dirty(&self) -> bool {
        self.dirty.load(Ordering::Acquire)
    }
}

struct ActiveEntry {
    id: u64,
    flags: Arc<ActiveFlags>,
}

/// 在途脚本请求注册表, 支持按请求 ID 或最老只读脚本精确取消 (`SCRIPT KILL`).
pub(crate) struct ActiveRegistry {
    next_id: AtomicU64,
    running: Mutex<Vec<ActiveEntry>>,
}

pub(crate) struct ActiveGuard {
    id: u64,
    registry: Arc<ActiveRegistry>,
}

impl ActiveGuard {
    pub(crate) fn id(&self) -> u64 {
        self.id
    }
}

impl ActiveRegistry {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self {
            next_id: AtomicU64::new(1),
            running: Mutex::new(Vec::new()),
        })
    }

    pub(crate) fn register(self: &Arc<Self>, flags: Arc<ActiveFlags>) -> ActiveGuard {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        self.running.lock().push(ActiveEntry { id, flags });
        ActiveGuard {
            id,
            registry: Arc::clone(self),
        }
    }

    /// 遵循 Redis `SCRIPT KILL` 语义: 空闲返回 `NOTBUSY`, 全写脏返回 `UNKILLABLE`, 否则取消最早的只读脚本.
    pub(crate) fn kill_oldest_killable(&self) -> Result<()> {
        let guard = self.running.lock();
        if guard.is_empty() {
            return Err(Error::Script(
                "NOTBUSY No scripts in execution right now.".into(),
            ));
        }
        for entry in guard.iter() {
            if !entry.flags.is_dirty() {
                entry.flags.cancel();
                return Ok(());
            }
        }
        Err(Error::Script(
            "UNKILLABLE Sorry the script already executed write commands against the dataset."
                .into(),
        ))
    }

    #[cfg(test)]
    pub(crate) fn kill_by_id(&self, id: u64) -> Result<()> {
        let guard = self.running.lock();
        let Some(entry) = guard.iter().find(|e| e.id == id) else {
            return Err(Error::Script(
                "NOTBUSY No matching script request in execution.".into(),
            ));
        };
        if entry.flags.is_dirty() {
            return Err(Error::Script(
                "UNKILLABLE Sorry the script already executed write commands against the dataset."
                    .into(),
            ));
        }
        entry.flags.cancel();
        Ok(())
    }
}

impl Drop for ActiveGuard {
    fn drop(&mut self) {
        let mut guard = self.registry.running.lock();
        if let Some(pos) = guard.iter().position(|e| e.id == self.id) {
            guard.swap_remove(pos);
        }
    }
}

pub(crate) enum WorkerTask {
    Exec {
        input: WorkerExecInput,
        guard: ActiveGuard,
        on_done: Box<dyn FnOnce(Result<ScriptOutput>) + Send + 'static>,
    },
    Validate {
        source: Bytes,
        on_done: Box<dyn FnOnce(Result<()>) + Send + 'static>,
    },
}

struct QueueState {
    tasks: VecDeque<WorkerTask>,
    closed: bool,
}

/// 专用 OS 线程池, 每线程独占 `1` 个 `!Send` `LuaSandbox`.
pub(crate) struct WorkerPool {
    state: Arc<(Mutex<QueueState>, Condvar)>,
    worker_mem_bytes: Vec<Arc<AtomicUsize>>,
    handles: Vec<JoinHandle<()>>,
}

impl WorkerPool {
    pub(crate) fn start(
        worker_threads: usize,
        cfg: &ScriptConfig,
        engine: Arc<CommandEngine>,
        epoch: Arc<dyn Fn() -> u64 + Send + Sync>,
    ) -> Result<Self> {
        let count = worker_threads.max(1);
        let state = Arc::new((
            Mutex::new(QueueState {
                tasks: VecDeque::new(),
                closed: false,
            }),
            Condvar::new(),
        ));
        let mut handles = Vec::with_capacity(count);
        let mut init_rxs = Vec::with_capacity(count);
        let mut worker_mem_bytes = Vec::with_capacity(count);

        for idx in 0..count {
            let (tx, rx) = mpsc::sync_channel::<Result<()>>(1);
            init_rxs.push(rx);
            let st = Arc::clone(&state);
            let eng = Arc::clone(&engine);
            let ep = Arc::clone(&epoch);
            let scfg = cfg.clone();
            let mem = Arc::new(AtomicUsize::new(0));
            let mem_w = Arc::clone(&mem);
            worker_mem_bytes.push(mem);
            let handle = thread::Builder::new()
                .name(format!("aikv-lua-{idx}"))
                .spawn(move || worker_loop(scfg, st, eng, ep, mem_w, tx))
                .map_err(|e| Error::Script(format!("failed spawning Lua worker thread: {e}")))?;
            handles.push(handle);
        }

        for rx in init_rxs {
            rx.recv()
                .map_err(|_| Error::Script("Lua worker exited during initialization".into()))??;
        }
        Ok(Self {
            state,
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
        let (lock, cvar) = &*self.state;
        let mut guard = lock.lock();
        if guard.closed {
            return Err(Error::Script("script worker pool is shutting down".into()));
        }
        guard.tasks.push_back(task);
        cvar.notify_one();
        Ok(())
    }
}

impl Drop for WorkerPool {
    fn drop(&mut self) {
        let (lock, cvar) = &*self.state;
        {
            let mut guard = lock.lock();
            guard.closed = true;
            cvar.notify_all();
        }
        for handle in self.handles.drain(..) {
            let _ = handle.join();
        }
    }
}

fn worker_loop(
    cfg: ScriptConfig,
    state: Arc<(Mutex<QueueState>, Condvar)>,
    engine: Arc<CommandEngine>,
    epoch: Arc<dyn Fn() -> u64 + Send + Sync>,
    mem_bytes: Arc<AtomicUsize>,
    init_tx: mpsc::SyncSender<Result<()>>,
) {
    let mut sandbox = match LuaSandbox::new(&cfg, engine) {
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

    let (lock, cvar) = &*state;
    loop {
        let task = {
            let mut guard = lock.lock();
            while guard.tasks.is_empty() && !guard.closed {
                cvar.wait(&mut guard);
            }
            if guard.closed && guard.tasks.is_empty() {
                break;
            }
            guard.tasks.pop_front()
        };
        let Some(task) = task else {
            continue;
        };
        match task {
            WorkerTask::Exec {
                input,
                guard,
                on_done,
            } => {
                let res = sandbox.execute(epoch(), &input);
                mem_bytes.store(sandbox.used_memory(), Ordering::Relaxed);
                drop(guard);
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
