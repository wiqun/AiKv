//! 专用阻塞 I/O 工作线程池 (`StorageWorkerPool`), 隔离 `AiDb` 同步磁盘操作与 `tokio` 事件循环.

use std::collections::VecDeque;
use std::sync::Arc;
#[cfg(test)]
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread::{self, JoinHandle};

use parking_lot::{Condvar, Mutex};
use tokio::sync::oneshot;

use crate::common::{Error, Result};

type JobFn = Box<dyn FnOnce() + Send + 'static>;

struct QueueState {
    tasks: VecDeque<JobFn>,
    closed: bool,
}

/// 专用 OS 工作线程池, 承载同步存储读写与批量落盘提交.
pub struct StorageWorkerPool {
    state: Arc<(Mutex<QueueState>, Condvar)>,
    handles: Vec<JoinHandle<()>>,
    #[cfg(test)]
    dispatched: AtomicU64,
}

impl StorageWorkerPool {
    pub fn start(threads: usize) -> Result<Self> {
        let count = threads.max(1);
        let state = Arc::new((
            Mutex::new(QueueState {
                tasks: VecDeque::new(),
                closed: false,
            }),
            Condvar::new(),
        ));
        let mut handles = Vec::with_capacity(count);
        for idx in 0..count {
            let st = Arc::clone(&state);
            let handle = thread::Builder::new()
                .name(format!("aikv-io-{idx}"))
                .spawn(move || io_worker_loop(st))
                .map_err(|e| Error::Io(std::io::Error::other(e)))?;
            handles.push(handle);
        }
        Ok(Self {
            state,
            handles,
            #[cfg(test)]
            dispatched: AtomicU64::new(0),
        })
    }

    /// 异步派发同步闭包至工作线程并等待结果.
    pub async fn run<F, R>(&self, job: F) -> Result<R>
    where
        F: FnOnce() -> R + Send + 'static,
        R: Send + 'static,
    {
        #[cfg(test)]
        self.dispatched.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        let wrapped: JobFn = Box::new(move || {
            let _ = tx.send(job());
        });
        {
            let (lock, cvar) = &*self.state;
            let mut guard = lock.lock();
            if guard.closed {
                return Err(Error::Command(
                    "storage worker pool is shutting down".into(),
                ));
            }
            guard.tasks.push_back(wrapped);
            cvar.notify_one();
        }
        rx.await
            .map_err(|_| Error::Command("storage worker dropped before completing task".into()))
    }

    /// 异步派发后台任务到工作线程池而不等待返回值.
    pub fn spawn<F>(&self, job: F) -> Result<()>
    where
        F: FnOnce() + Send + 'static,
    {
        #[cfg(test)]
        self.dispatched.fetch_add(1, Ordering::Relaxed);
        let (lock, cvar) = &*self.state;
        let mut guard = lock.lock();
        if guard.closed {
            return Err(Error::Command(
                "storage worker pool is shutting down".into(),
            ));
        }
        guard.tasks.push_back(Box::new(job));
        cvar.notify_one();
        Ok(())
    }

    #[cfg(test)]
    pub fn worker_count(&self) -> usize {
        self.handles.len()
    }

    #[cfg(test)]
    pub fn dispatched_count(&self) -> u64 {
        self.dispatched.load(Ordering::Relaxed)
    }
}

impl Drop for StorageWorkerPool {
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

fn io_worker_loop(state: Arc<(Mutex<QueueState>, Condvar)>) {
    let (lock, cvar) = &*state;
    loop {
        let task = {
            let mut guard = lock.lock();
            while guard.tasks.is_empty() && !guard.closed {
                cvar.wait(&mut guard);
            }
            if guard.closed && guard.tasks.is_empty() {
                return;
            }
            guard.tasks.pop_front()
        };
        if let Some(job) = task {
            job();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn srv_work_01_dispatch_and_graceful_drop() {
        let pool = StorageWorkerPool::start(2).expect("start pool");
        assert_eq!(pool.worker_count(), 2);

        let mut handles = Vec::new();
        let pool = Arc::new(pool);
        for i in 0..16usize {
            let p = Arc::clone(&pool);
            handles.push(tokio::spawn(async move {
                p.run(move || i * 2 + 1).await.expect("run")
            }));
        }
        let mut sum = 0usize;
        for h in handles {
            sum += h.await.expect("join");
        }
        assert_eq!(sum, (0..16).map(|i| i * 2 + 1).sum::<usize>());
    }
}
