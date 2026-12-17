//! 线程独占 `!Send` `Lua 5.1` 脚本运行时组件 (`ScriptRuntime`).

use std::sync::Arc;
use std::sync::mpsc;

use bytes::Bytes;

use crate::common::{Error, Result, ScriptConfig, ServerMetrics};
use crate::engine::CommandEngine;
use crate::protocol::RespValue;
use crate::script::cache::{CachedScript, ScriptCache};
use crate::script::pool::{ActiveRegistry, WorkerPool, WorkerTask};
use crate::script::sandbox::{WorkerBatchInput, WorkerExecInput};
use crate::storage::StoreView;

mod bit;
mod cache;
mod cjson;
mod convert;
mod pool;
mod sandbox;

#[cfg(test)]
mod tests;

#[cfg(test)]
pub(crate) use cache::sha1_hex;
pub(crate) use sandbox::{BatchEvalItem, ScriptBatchOutput, ScriptOutput};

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
    #[cfg(test)]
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
        let active = ActiveRegistry::new(worker_threads);
        let epoch_ref = Arc::clone(&cache);
        let epoch_fn: Arc<dyn Fn() -> u64 + Send + Sync> = Arc::new(move || epoch_ref.epoch());
        let pool = WorkerPool::start(worker_threads, cfg, engine, epoch_fn, &active)?;
        Ok(Self {
            cache,
            active,
            pool,
            metrics,
        })
    }

    #[cfg(test)]
    pub fn eval(
        &self,
        view: Arc<dyn StoreView>,
        script: &[u8],
        keys: Vec<Bytes>,
        argv: Vec<Bytes>,
    ) -> Result<ScriptOutput> {
        self.eval_inner(view, script, keys, argv, false)
    }

    #[cfg(test)]
    pub fn eval_ro(
        &self,
        view: Arc<dyn StoreView>,
        script: &[u8],
        keys: Vec<Bytes>,
        argv: Vec<Bytes>,
    ) -> Result<ScriptOutput> {
        self.eval_inner(view, script, keys, argv, true)
    }

    #[cfg(test)]
    pub fn evalsha(
        &self,
        view: Arc<dyn StoreView>,
        sha1: &str,
        keys: Vec<Bytes>,
        argv: Vec<Bytes>,
    ) -> Result<ScriptOutput> {
        self.evalsha_inner(view, sha1, keys, argv, false)
    }

    /// 非阻塞提交 `EVAL`/`EVAL_RO` 请求并在完成时回调, 返回可用于精确取消的 `request_id`.
    pub fn submit_eval<F>(&self, script: &[u8], req: EvalRequest, on_done: F) -> Result<u64>
    where
        F: FnOnce(Result<ScriptOutput>) + Send + 'static,
    {
        self.submit_eval_bytes(&Bytes::copy_from_slice(script), req, on_done)
    }

    /// 零拷贝共享 `Bytes` 源码提交 `EVAL`/`EVAL_RO`.
    pub(crate) fn submit_eval_bytes<F>(
        &self,
        script: &Bytes,
        req: EvalRequest,
        on_done: F,
    ) -> Result<u64>
    where
        F: FnOnce(Result<ScriptOutput>) + Send + 'static,
    {
        let entry = self.cache.insert_bytes(script.clone());
        self.submit_entry(entry, req, on_done)
    }

    /// 非阻塞提交 `EVALSHA`/`EVALSHA_RO` 请求并在完成时回调, 未命中直接返回 `Error::NoScript`.
    pub fn submit_evalsha<F>(&self, sha1: &str, req: EvalRequest, on_done: F) -> Result<u64>
    where
        F: FnOnce(Result<ScriptOutput>) + Send + 'static,
    {
        self.submit_evalsha_bytes(sha1.as_bytes(), req, on_done)
    }

    /// 基于原始 `SHA1` 字节切片零分配查找并提交 `EVALSHA`/`EVALSHA_RO`.
    pub(crate) fn submit_evalsha_bytes<F>(
        &self,
        sha1: &[u8],
        req: EvalRequest,
        on_done: F,
    ) -> Result<u64>
    where
        F: FnOnce(Result<ScriptOutput>) + Send + 'static,
    {
        let entry = self.lookup_cached_sha_bytes(sha1)?;
        self.submit_entry(entry, req, on_done)
    }

    /// 为服务端流水线预解析脚本条目 (识别 `EVALSHA*` 与 `EVAL*`, 计入 `eval_cache` 指标).
    pub(crate) fn resolve_script(&self, cmd_name: &str, head: &Bytes) -> Result<Arc<CachedScript>> {
        if cmd_name.starts_with("EVALSHA") {
            self.lookup_cached_sha_bytes(head)
        } else {
            Ok(self.cache.insert_bytes(head.clone()))
        }
    }

    /// 单次工作线程调度执行同组/同视图流水线脚本批次 (`TxOverlay` 保存点逐条隔离回滚).
    pub(crate) fn submit_eval_batch<F>(
        &self,
        view: Arc<dyn StoreView>,
        items: Vec<BatchEvalItem>,
        on_done: F,
    ) -> Result<u64>
    where
        F: FnOnce(Result<ScriptBatchOutput>) + Send + 'static,
    {
        let req_id = self.active.allocate_id();
        self.pool.submit(WorkerTask::ExecBatch {
            req_id,
            input: WorkerBatchInput { view, items },
            on_done: Box::new(on_done),
        })?;
        Ok(req_id)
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

    #[cfg(test)]
    pub fn script_exists(&self, sha1s: &[&str]) -> Vec<bool> {
        sha1s.iter().map(|s| self.cache.exists(s)).collect()
    }

    pub fn script_flush(&self) -> u64 {
        self.cache.flush()
    }

    pub fn script_kill(&self) -> Result<()> {
        self.active.kill_oldest_killable()
    }

    pub fn cached_script_count(&self) -> usize {
        self.cache.len()
    }

    pub fn used_memory_bytes(&self) -> usize {
        self.pool.used_memory_bytes()
    }

    #[cfg(test)]
    pub fn kill_request(&self, request_id: u64) -> Result<()> {
        self.active.kill_by_id(request_id)
    }

    #[cfg(test)]
    pub fn cache_epoch(&self) -> u64 {
        self.cache.epoch()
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
                    .map(|raw| RespValue::Integer(i64::from(self.cache.exists_bytes(raw))))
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

    #[cfg(test)]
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
        self.exec_sync(entry, req)
    }

    #[cfg(test)]
    fn evalsha_inner(
        &self,
        view: Arc<dyn StoreView>,
        sha1: &str,
        keys: Vec<Bytes>,
        argv: Vec<Bytes>,
        read_only: bool,
    ) -> Result<ScriptOutput> {
        let entry = self.lookup_cached_sha_bytes(sha1.as_bytes())?;
        let req = EvalRequest {
            view,
            keys,
            argv,
            read_only,
        };
        self.exec_sync(entry, req)
    }

    fn lookup_cached_sha_bytes(&self, sha1: &[u8]) -> Result<Arc<CachedScript>> {
        if let Some(entry) = self.cache.get_bytes(sha1) {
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

    #[cfg(test)]
    fn exec_sync(&self, entry: Arc<CachedScript>, req: EvalRequest) -> Result<ScriptOutput> {
        let (tx, rx) = mpsc::sync_channel::<Result<ScriptOutput>>(1);
        self.submit_entry(entry, req, move |res| {
            let _ = tx.send(res);
        })?;
        rx.recv()
            .map_err(|_| Error::Script("Lua worker thread exited before completing task".into()))?
    }

    fn submit_entry<F>(&self, entry: Arc<CachedScript>, req: EvalRequest, on_done: F) -> Result<u64>
    where
        F: FnOnce(Result<ScriptOutput>) + Send + 'static,
    {
        let req_id = self.active.allocate_id();
        let input = WorkerExecInput {
            entry,
            view: req.view,
            keys: req.keys,
            argv: req.argv,
            read_only: req.read_only,
        };
        self.pool.submit(WorkerTask::Exec {
            req_id,
            input,
            on_done: Box::new(on_done),
        })?;
        Ok(req_id)
    }
}

pub(crate) fn parse_eval_args(args: &[Bytes]) -> Result<(Vec<Bytes>, Vec<Bytes>)> {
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
