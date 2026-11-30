//! 线程独占 `!Send` `Lua 5.1` 脚本运行时组件 (`ScriptRuntime`).

use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::mpsc;

use bytes::Bytes;

use crate::common::{Error, Result, ScriptConfig, ServerMetrics};
use crate::engine::CommandEngine;
use crate::protocol::RespValue;
use crate::script::cache::{CachedScript, ScriptCache};
use crate::script::pool::{ActiveRegistry, WorkerPool, WorkerTask};
use crate::script::sandbox::WorkerExecInput;
use crate::storage::StoreView;

pub mod bit;
pub mod cache;
pub mod cjson;
pub mod convert;
pub mod pool;
pub mod sandbox;

#[cfg(test)]
mod tests;

pub use cache::sha1_hex;
pub use sandbox::ScriptOutput;

/// 非阻塞提交脚本执行的请求参数.
pub struct EvalRequest {
    pub view: Arc<dyn StoreView>,
    pub keys: Vec<Bytes>,
    pub argv: Vec<Bytes>,
    pub read_only: bool,
}

/// `Lua 5.1` 沙箱脚本运行时: 管理 `ScriptCache`, `ActiveRegistry` 与专用 OS 工作线程池.
pub struct ScriptRuntime {
    cache: Arc<ScriptCache>,
    active: Arc<ActiveRegistry>,
    pool: WorkerPool,
    metrics: Option<Arc<ServerMetrics>>,
}

impl ScriptRuntime {
    pub fn new(
        engine: Arc<CommandEngine>,
        cfg: &ScriptConfig,
        worker_threads: usize,
    ) -> Result<Self> {
        Self::with_metrics(engine, cfg, worker_threads, None)
    }

    pub fn with_metrics(
        engine: Arc<CommandEngine>,
        cfg: &ScriptConfig,
        worker_threads: usize,
        metrics: Option<Arc<ServerMetrics>>,
    ) -> Result<Self> {
        let cache = Arc::new(ScriptCache::new(cfg.cache_max_scripts));
        let epoch_ref = Arc::clone(&cache);
        let epoch_fn: Arc<dyn Fn() -> u64 + Send + Sync> = Arc::new(move || epoch_ref.epoch());
        let pool = WorkerPool::start(worker_threads, cfg, engine, epoch_fn)?;
        Ok(Self {
            cache,
            active: ActiveRegistry::new(),
            pool,
            metrics,
        })
    }

    pub fn eval(
        &self,
        view: Arc<dyn StoreView>,
        script: &[u8],
        keys: Vec<Bytes>,
        argv: Vec<Bytes>,
    ) -> Result<ScriptOutput> {
        self.eval_inner(view, script, keys, argv, false)
    }

    pub fn eval_ro(
        &self,
        view: Arc<dyn StoreView>,
        script: &[u8],
        keys: Vec<Bytes>,
        argv: Vec<Bytes>,
    ) -> Result<ScriptOutput> {
        self.eval_inner(view, script, keys, argv, true)
    }

    pub fn evalsha(
        &self,
        view: Arc<dyn StoreView>,
        sha1: &str,
        keys: Vec<Bytes>,
        argv: Vec<Bytes>,
    ) -> Result<ScriptOutput> {
        self.evalsha_inner(view, sha1, keys, argv, false)
    }

    pub fn evalsha_ro(
        &self,
        view: Arc<dyn StoreView>,
        sha1: &str,
        keys: Vec<Bytes>,
        argv: Vec<Bytes>,
    ) -> Result<ScriptOutput> {
        self.evalsha_inner(view, sha1, keys, argv, true)
    }

    /// 非阻塞提交 `EVAL`/`EVAL_RO` 请求并在完成时回调, 返回可用于精确取消的 `request_id`.
    pub fn submit_eval<F>(&self, script: &[u8], req: EvalRequest, on_done: F) -> Result<u64>
    where
        F: FnOnce(Result<ScriptOutput>) + Send + 'static,
    {
        let entry = self.cache.insert_bytes(Bytes::copy_from_slice(script));
        self.submit_entry(&entry, req, on_done)
    }

    /// 非阻塞提交 `EVALSHA`/`EVALSHA_RO` 请求并在完成时回调, 未命中直接返回 `Error::NoScript`.
    pub fn submit_evalsha<F>(&self, sha1: &str, req: EvalRequest, on_done: F) -> Result<u64>
    where
        F: FnOnce(Result<ScriptOutput>) + Send + 'static,
    {
        let entry = self.lookup_cached_sha(sha1)?;
        self.submit_entry(&entry, req, on_done)
    }

    /// 预编译校验脚本语法并写入 `ScriptCache`, 返回 `40` 位小写 `SHA1`.
    pub fn script_load(&self, script: &[u8]) -> Result<String> {
        let source = Bytes::copy_from_slice(script);
        let (tx, rx) = mpsc::sync_channel::<Result<()>>(1);
        self.pool.submit(WorkerTask::Validate {
            source: source.clone(),
            on_done: Box::new(move |res| {
                let _ = tx.send(res);
            }),
        })?;
        rx.recv()
            .map_err(|_| Error::Script("Lua worker dropped syntax validation task".into()))??;
        let entry = self.cache.insert_bytes(source);
        Ok(entry.sha1.clone())
    }

    pub fn script_exists(&self, sha1s: &[&str]) -> Vec<bool> {
        sha1s.iter().map(|s| self.cache.exists(s)).collect()
    }

    pub fn script_flush(&self) -> u64 {
        self.cache.flush()
    }

    pub fn script_kill(&self) -> Result<()> {
        self.active.kill_oldest_killable()
    }

    pub fn kill_request(&self, request_id: u64) -> Result<()> {
        self.active.kill_by_id(request_id)
    }

    pub fn cache_epoch(&self) -> u64 {
        self.cache.epoch()
    }

    pub fn cached_script_count(&self) -> usize {
        self.cache.len()
    }

    pub fn worker_count(&self) -> usize {
        self.pool.worker_count()
    }

    /// 统一解析并执行 `EVAL` / `EVAL_RO` / `EVALSHA` / `EVALSHA_RO` 协议命令.
    pub fn dispatch_eval_command(
        &self,
        view: Arc<dyn StoreView>,
        cmd: &str,
        args: &[Bytes],
    ) -> Result<ScriptOutput> {
        let upper = cmd.to_ascii_uppercase();
        if args.len() < 2 {
            return Err(Error::WrongArity(upper.to_ascii_lowercase()));
        }
        let (keys, argv) = parse_eval_keys_argv(args)?;
        let read_only = upper.ends_with("_RO");
        if upper.starts_with("EVALSHA") {
            let sha = std::str::from_utf8(&args[0])
                .map_err(|_| Error::NoScript("No matching script. Please use EVAL.".into()))?;
            self.evalsha_inner(view, sha, keys, argv, read_only)
        } else {
            self.eval_inner(view, &args[0], keys, argv, read_only)
        }
    }

    /// 统一解析并执行 `SCRIPT LOAD/EXISTS/FLUSH/KILL` 子命令.
    pub fn dispatch_script_command(&self, args: &[Bytes]) -> Result<RespValue> {
        let Some(sub_raw) = args.first() else {
            return Err(Error::WrongArity("script".into()));
        };
        let sub = String::from_utf8_lossy(sub_raw).to_ascii_uppercase();
        let rest = &args[1..];
        match sub.as_str() {
            "LOAD" => {
                if rest.len() != 1 {
                    return Err(Error::WrongArity("script|load".into()));
                }
                let sha = self.script_load(&rest[0])?;
                Ok(RespValue::BulkString(Some(Bytes::from(sha))))
            }
            "EXISTS" => {
                if rest.is_empty() {
                    return Err(Error::WrongArity("script|exists".into()));
                }
                let out = rest
                    .iter()
                    .map(|raw| {
                        let hit = std::str::from_utf8(raw).is_ok_and(|s| self.cache.exists(s));
                        RespValue::Integer(i64::from(hit))
                    })
                    .collect();
                Ok(RespValue::Array(Some(out)))
            }
            "FLUSH" => {
                if rest.len() > 1 {
                    return Err(Error::WrongArity("script|flush".into()));
                }
                self.script_flush();
                Ok(RespValue::SimpleString("OK".into()))
            }
            "KILL" => {
                if !rest.is_empty() {
                    return Err(Error::WrongArity("script|kill".into()));
                }
                match self.script_kill() {
                    Ok(()) => Ok(RespValue::SimpleString("OK".into())),
                    Err(Error::Script(msg))
                        if msg.starts_with("NOTBUSY ") || msg.starts_with("UNKILLABLE ") =>
                    {
                        Ok(RespValue::Error(msg))
                    }
                    Err(e) => Err(e),
                }
            }
            _ => Err(Error::Command(format!("Unknown SCRIPT subcommand '{sub}'"))),
        }
    }

    fn eval_inner(
        &self,
        view: Arc<dyn StoreView>,
        script: &[u8],
        keys: Vec<Bytes>,
        argv: Vec<Bytes>,
        read_only: bool,
    ) -> Result<ScriptOutput> {
        let entry = self.cache.insert_bytes(Bytes::copy_from_slice(script));
        let req = EvalRequest {
            view,
            keys,
            argv,
            read_only,
        };
        self.exec_sync(&entry, req)
    }

    fn evalsha_inner(
        &self,
        view: Arc<dyn StoreView>,
        sha1: &str,
        keys: Vec<Bytes>,
        argv: Vec<Bytes>,
        read_only: bool,
    ) -> Result<ScriptOutput> {
        let entry = self.lookup_cached_sha(sha1)?;
        let req = EvalRequest {
            view,
            keys,
            argv,
            read_only,
        };
        self.exec_sync(&entry, req)
    }

    fn lookup_cached_sha(&self, sha1: &str) -> Result<Arc<CachedScript>> {
        if let Some(entry) = self.cache.get(sha1) {
            if let Some(m) = &self.metrics {
                m.record_eval_cache_hit();
            }
            return Ok(entry);
        }
        if let Some(m) = &self.metrics {
            m.record_eval_cache_miss();
        }
        Err(Error::NoScript(
            "No matching script. Please use EVAL.".into(),
        ))
    }

    fn exec_sync(&self, entry: &CachedScript, req: EvalRequest) -> Result<ScriptOutput> {
        let (tx, rx) = mpsc::sync_channel::<Result<ScriptOutput>>(1);
        self.submit_entry(entry, req, move |res| {
            let _ = tx.send(res);
        })?;
        rx.recv()
            .map_err(|_| Error::Script("Lua worker thread exited before completing task".into()))?
    }

    fn submit_entry<F>(&self, entry: &CachedScript, req: EvalRequest, on_done: F) -> Result<u64>
    where
        F: FnOnce(Result<ScriptOutput>) + Send + 'static,
    {
        let cancel = Arc::new(AtomicBool::new(false));
        let dirty = Arc::new(AtomicBool::new(false));
        let guard = self
            .active
            .register(Arc::clone(&cancel), Arc::clone(&dirty));
        let req_id = guard_id(&guard);
        let input = WorkerExecInput {
            sha1: entry.sha1.clone(),
            source: entry.source.clone(),
            view: req.view,
            keys: req.keys,
            argv: req.argv,
            read_only: req.read_only,
            cancel,
            dirty,
        };
        self.pool.submit(WorkerTask::Exec {
            input,
            guard,
            on_done: Box::new(on_done),
        })?;
        Ok(req_id)
    }
}

fn guard_id(guard: &crate::script::pool::ActiveGuard) -> u64 {
    // 借用池注册表生成稳定单调编号, 此处直接读取字段需对 pool 公开 id() 方法.
    guard.id()
}

fn parse_eval_keys_argv(args: &[Bytes]) -> Result<(Vec<Bytes>, Vec<Bytes>)> {
    let raw_cnt = std::str::from_utf8(&args[1]).map_err(|_| Error::NotInteger)?;
    let numkeys: isize = raw_cnt.parse().map_err(|_| Error::NotInteger)?;
    if numkeys < 0 {
        return Err(Error::Syntax("Number of keys can't be negative".into()));
    }
    let numkeys = numkeys as usize;
    let rest = &args[2..];
    if rest.len() < numkeys {
        return Err(Error::Syntax(
            "Number of keys can't be greater than number of args".into(),
        ));
    }
    Ok((rest[..numkeys].to_vec(), rest[numkeys..].to_vec()))
}
