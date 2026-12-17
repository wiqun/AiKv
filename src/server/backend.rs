//! 统一执行后端契约 (`ExecutionBackend`) 与单机后端实现 (`StandaloneBackend`).

use std::sync::Arc;

use bytes::Bytes;
use tokio::sync::oneshot;

use crate::common::{CommandFlags, CommandMeta, Error, KeySpec, Result, extract_keys, key_slot};
use crate::engine::CommandEngine;
use crate::protocol::RespValue;
use crate::pubsub::PubSubHub;
use crate::script::{EvalRequest, ScriptOutput, ScriptRuntime};
use crate::server::cluster_backend::ClusterBackend;
use crate::server::coalescer::StandaloneCoalescer;
use crate::server::locks::LockManager;
use crate::server::script_batch::{ScriptPipelineItem, execute_standalone_script_pipeline};
use crate::server::worker::StorageWorkerPool;
use crate::storage::{DataDB, DataSnapshot, StoreView, TxOverlay};

pub(crate) type BatchItem = (&'static CommandMeta, Vec<Bytes>);

/// 单机命令执行路由上下文.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct ExecRoute {
    pub(crate) slot: Option<u16>,
    pub(crate) is_write: bool,
}

/// 单机与集群统一的闭合执行后端 Seam: 各自拥有模式内的锁, 合批, 路由与提交策略.
#[derive(Clone)]
pub(crate) enum ExecutionBackend {
    Standalone(Arc<StandaloneBackend>),
    Cluster(Arc<ClusterBackend>),
}

impl ExecutionBackend {
    pub(crate) fn is_cluster_enabled(&self) -> bool {
        matches!(self, Self::Cluster(_))
    }

    pub(crate) fn supports_pipeline_batch(&self) -> bool {
        true
    }

    pub(crate) fn data_db(&self) -> &Arc<DataDB> {
        match self {
            Self::Standalone(s) => &s.db,
            Self::Cluster(c) => c.data_db(),
        }
    }

    pub(crate) fn cluster_info_summary(&self) -> Option<crate::cluster::ClusterInfoSummary> {
        match self {
            Self::Standalone(_) => None,
            Self::Cluster(c) => Some(c.cluster_info_summary()),
        }
    }

    pub(crate) fn cluster_write_queue_stats(
        &self,
    ) -> Option<crate::server::cluster_coalescer::ClusterWriteQueueStats> {
        match self {
            Self::Standalone(_) => None,
            Self::Cluster(c) => Some(c.write_queue_stats()),
        }
    }

    pub(crate) fn publish_message(&self, channel: &[u8], payload: &[u8]) -> usize {
        match self {
            Self::Standalone(s) => s.pubsub.publish(channel, payload),
            Self::Cluster(c) => c.publish_message(channel, payload),
        }
    }

    pub(crate) async fn handle_cluster_command(
        &self,
        args: &[Bytes],
        now_ms: u64,
    ) -> Result<RespValue> {
        match self {
            Self::Standalone(_) => Err(Error::Command(
                "This instance has cluster support disabled".into(),
            )),
            Self::Cluster(c) => c.handle_cluster_command(args, now_ms).await,
        }
    }

    pub(crate) async fn execute_data_cmd(
        &self,
        meta: &'static CommandMeta,
        args: &[Bytes],
        asking: bool,
        readonly_conn: bool,
    ) -> Result<RespValue> {
        match self {
            Self::Standalone(s) => s.execute_data_cmd(meta, args).await,
            Self::Cluster(c) => c.execute_data_cmd(meta, args, asking, readonly_conn).await,
        }
    }

    pub(crate) async fn execute_atom_cmd(
        &self,
        meta: &'static CommandMeta,
        args: Vec<Bytes>,
        keys: &[Vec<u8>],
        asking: bool,
        readonly_conn: bool,
    ) -> Result<RespValue> {
        match self {
            Self::Standalone(s) => s.execute_atom_cmd(meta, args, keys).await,
            Self::Cluster(c) => {
                c.execute_atom_cmd(meta, args, keys, asking, readonly_conn)
                    .await
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn execute_script_eval(
        &self,
        scripts: &ScriptRuntime,
        cmd_name: &str,
        head: &Bytes,
        keys: Vec<Bytes>,
        argv: Vec<Bytes>,
        read_only: bool,
        asking: bool,
        readonly_conn: bool,
    ) -> Result<RespValue> {
        match self {
            Self::Standalone(s) => {
                s.execute_script_eval(scripts, cmd_name, head, keys, argv, read_only)
                    .await
            }
            Self::Cluster(c) => {
                c.execute_script_eval(
                    scripts,
                    cmd_name,
                    head,
                    keys,
                    argv,
                    read_only,
                    asking,
                    readonly_conn,
                )
                .await
            }
        }
    }

    pub(crate) async fn execute_pipeline_batch(
        &self,
        items: Vec<BatchItem>,
        has_write: bool,
        readonly_conn: bool,
    ) -> Result<Vec<Result<RespValue>>> {
        match self {
            Self::Standalone(s) => s.execute_pipeline_batch(items, has_write).await,
            Self::Cluster(c) => {
                c.execute_pipeline_batch(items, has_write, readonly_conn)
                    .await
            }
        }
    }

    pub(crate) async fn execute_script_pipeline(
        &self,
        scripts: &ScriptRuntime,
        items: Vec<ScriptPipelineItem>,
        readonly_conn: bool,
    ) -> Result<Vec<Result<RespValue>>> {
        match self {
            Self::Standalone(s) => s.execute_script_pipeline(scripts, items).await,
            Self::Cluster(c) => {
                c.execute_script_pipeline(scripts, items, readonly_conn)
                    .await
            }
        }
    }
}

/// 单机模式执行后端: 拥有同步/异步 `LockManager`, `StandaloneCoalescer`, 流水线合批与脚本原地提交.
pub(crate) struct StandaloneBackend {
    db: Arc<DataDB>,
    io_pool: Arc<StorageWorkerPool>,
    pubsub: Arc<PubSubHub>,
    engine: Arc<CommandEngine>,
    locks: Arc<LockManager>,
    coalescer: StandaloneCoalescer,
    sync_wal: bool,
}

impl StandaloneBackend {
    pub(crate) fn new(
        db: Arc<DataDB>,
        io_pool: Arc<StorageWorkerPool>,
        pubsub: Arc<PubSubHub>,
        engine: Arc<CommandEngine>,
        locks: Arc<LockManager>,
        sync_wal: bool,
    ) -> Self {
        let coalescer = StandaloneCoalescer::new(
            Arc::clone(&locks),
            Arc::clone(&engine),
            Arc::clone(&db),
            sync_wal,
        );
        Self {
            db,
            io_pool,
            pubsub,
            engine,
            locks,
            coalescer,
            sync_wal,
        }
    }

    async fn execute_data_cmd(
        &self,
        meta: &'static CommandMeta,
        args: &[Bytes],
    ) -> Result<RespValue> {
        if meta.name == "DBSIZE" {
            return execute_dbsize(&self.db, &self.io_pool, &self.engine, args).await;
        }
        let is_ro = meta.flags.contains(CommandFlags::READONLY);
        if has_single_first_key(meta, args) {
            let slot = key_slot(&args[0]);
            if !is_ro {
                if let Some(fast) = self.coalescer.try_fast_direct(&args[0], slot, meta, args) {
                    return fast;
                }
                return self
                    .coalescer
                    .submit(args[0].clone(), slot, meta, args.to_vec())
                    .await;
            }
            let route = ExecRoute {
                slot: Some(slot),
                is_write: false,
            };
            return exec_standalone_single(
                &self.db,
                &self.engine,
                route,
                meta,
                args,
                self.sync_wal,
            );
        }

        let arg_slices: Vec<&[u8]> = args.iter().map(Bytes::as_ref).collect();
        let keys = extract_keys(meta, &arg_slices)?;
        let slot = keys.first().map(|k| key_slot(k));
        if !is_ro
            && keys.len() == 1
            && let Some(s) = slot
        {
            if let Some(fast) = self.coalescer.try_fast_direct(keys[0], s, meta, args) {
                return fast;
            }
            let key = Bytes::copy_from_slice(keys[0]);
            return self.coalescer.submit(key, s, meta, args.to_vec()).await;
        }

        let route = ExecRoute {
            slot,
            is_write: !is_ro,
        };
        if meta.is_blocking_offload() {
            let db = Arc::clone(&self.db);
            let engine = Arc::clone(&self.engine);
            let sync_wal = self.sync_wal;
            let args_owned = args.to_vec();
            return self
                .io_pool
                .run(move || {
                    exec_standalone_single(&db, &engine, route, meta, &args_owned, sync_wal)
                })
                .await?;
        }
        if is_ro {
            return exec_standalone_single(
                &self.db,
                &self.engine,
                route,
                meta,
                args,
                self.sync_wal,
            );
        }
        self.exec_write_locked(&keys, route, meta, args).await
    }

    async fn execute_atom_cmd(
        &self,
        meta: &'static CommandMeta,
        args: Vec<Bytes>,
        keys: &[Vec<u8>],
    ) -> Result<RespValue> {
        let key_refs: Vec<&[u8]> = keys.iter().map(Vec::as_slice).collect();
        let route = ExecRoute {
            slot: key_refs.first().map(|k| key_slot(k)),
            is_write: true,
        };
        self.exec_write_locked(&key_refs, route, meta, &args).await
    }

    async fn exec_write_locked(
        &self,
        keys: &[&[u8]],
        route: ExecRoute,
        meta: &'static CommandMeta,
        args: &[Bytes],
    ) -> Result<RespValue> {
        self.locks
            .with_keys_write_sync(keys, || {
                exec_standalone_single(&self.db, &self.engine, route, meta, args, self.sync_wal)
            })
            .await
    }

    async fn execute_script_eval(
        &self,
        scripts: &ScriptRuntime,
        cmd_name: &str,
        head: &Bytes,
        keys: Vec<Bytes>,
        argv: Vec<Bytes>,
        read_only: bool,
    ) -> Result<RespValue> {
        let _guard = if read_only {
            None
        } else {
            let key_refs: Vec<&[u8]> = keys.iter().map(Bytes::as_ref).collect();
            Some(self.locks.lock_slots_exclusive(&key_refs).await)
        };
        let view: Arc<dyn StoreView> = if !read_only && !keys.is_empty() {
            Arc::clone(&self.db) as Arc<dyn StoreView>
        } else {
            Arc::new(self.db.owned_snapshot())
        };
        let commit_target = (!read_only).then(|| (Arc::clone(&self.db), self.sync_wal));
        let (tx, rx) = oneshot::channel();
        let on_done = move |mut res: Result<ScriptOutput>| {
            if let (Ok(out), Some((db, sync_wal))) = (&mut res, &commit_target)
                && !out.batch.is_empty()
                && let Err(err) = db.apply_batch_owned(std::mem::take(&mut out.batch), *sync_wal)
            {
                res = Err(err);
            }
            let _ = tx.send(res);
        };
        let req = EvalRequest {
            view,
            keys,
            argv,
            read_only,
        };
        submit_script_eval(scripts, cmd_name, head, req, on_done)?;
        let out = rx
            .await
            .map_err(|_| Error::Script("script worker dropped before completion".into()))??;
        Ok(out.value)
    }

    async fn execute_script_pipeline(
        &self,
        scripts: &ScriptRuntime,
        items: Vec<ScriptPipelineItem>,
    ) -> Result<Vec<Result<RespValue>>> {
        execute_standalone_script_pipeline(&self.db, &self.locks, scripts, self.sync_wal, items)
            .await
    }

    async fn execute_pipeline_batch(
        &self,
        items: Vec<BatchItem>,
        has_write: bool,
    ) -> Result<Vec<Result<RespValue>>> {
        if !has_write {
            return Ok(run_readonly_batch(&self.db, &self.engine, &items));
        }
        let mut write_keys: Vec<Vec<u8>> = Vec::with_capacity(items.len());
        for (meta, args) in &items {
            if !meta.flags.contains(CommandFlags::READONLY) {
                let slices: Vec<&[u8]> = args.iter().map(Bytes::as_ref).collect();
                for k in extract_keys(meta, &slices)? {
                    write_keys.push(k.to_vec());
                }
            }
        }
        let key_refs: Vec<&[u8]> = write_keys.iter().map(Vec::as_slice).collect();
        Ok(self
            .locks
            .with_keys_write_sync(&key_refs, || {
                run_write_batch(&self.db, &self.engine, &items, self.sync_wal)
            })
            .await)
    }
}

fn spawn_dbsize_refresh(
    db: &Arc<DataDB>,
    io_pool: &Arc<StorageWorkerPool>,
    engine: &Arc<CommandEngine>,
) -> Result<()> {
    let Some(guard) = engine.try_begin_keyspace_refresh() else {
        return Ok(());
    };
    let db_c = Arc::clone(db);
    let eng_c = Arc::clone(engine);
    io_pool.spawn(move || {
        let _guard = guard;
        let snap = db_c.snapshot();
        let _ = eng_c.refresh_keyspace_cache_sync(&snap);
    })
}

/// 统一 `DBSIZE` 执行路径: 测试 (`ttl == 0`) 同步刷新, 生产 (`ttl > 0`) Stale-While-Revalidate + Singleflight.
pub(crate) async fn execute_dbsize(
    db: &Arc<DataDB>,
    io_pool: &Arc<StorageWorkerPool>,
    engine: &Arc<CommandEngine>,
    args: &[Bytes],
) -> Result<RespValue> {
    if args.len() == 1 && args[0].eq_ignore_ascii_case(b"SCAN") {
        spawn_dbsize_refresh(db, io_pool, engine)?;
        return Ok(RespValue::SimpleString("OK".into()));
    }
    if !args.is_empty() {
        return Err(Error::Syntax("syntax error".into()));
    }
    let ttl_ms = engine.dbsize_cache_ttl_ms();
    if ttl_ms == 0 {
        let db_c = Arc::clone(db);
        let eng_c = Arc::clone(engine);
        let ks = io_pool
            .run(move || {
                let snap = db_c.snapshot();
                eng_c.refresh_keyspace_cache_sync(&snap)
            })
            .await??;
        return Ok(RespValue::Integer(ks.keys as i64));
    }
    let last_done = engine.keyspace_last_completed_ms();
    let keys = if last_done > 0 {
        engine.keyspace_scan_snapshot().keys
    } else {
        db.estimate_meta_keys()
    };
    let now = engine.now_ms();
    if last_done == 0 || now.saturating_sub(last_done) >= ttl_ms {
        let _ = spawn_dbsize_refresh(db, io_pool, engine);
    }
    Ok(RespValue::Integer(keys as i64))
}

pub(crate) fn submit_script_eval<F>(
    scripts: &ScriptRuntime,
    cmd_name: &str,
    head: &Bytes,
    req: EvalRequest,
    on_done: F,
) -> Result<()>
where
    F: FnOnce(Result<ScriptOutput>) + Send + 'static,
{
    if cmd_name.starts_with("EVALSHA") {
        scripts.submit_evalsha_bytes(head, req, on_done)?;
    } else {
        scripts.submit_eval_bytes(head, req, on_done)?;
    }
    Ok(())
}

pub(crate) fn has_single_first_key(meta: &CommandMeta, args: &[Bytes]) -> bool {
    !args.is_empty()
        && matches!(
            meta.key_spec,
            KeySpec::Range {
                first: 1,
                last: 1,
                step: 1
            } | KeySpec::Range {
                first: 1,
                last: -1,
                step: 1
            } if matches!(meta.key_spec, KeySpec::Range { last: 1, .. }) || args.len() == 1
        )
}

pub(crate) fn exec_standalone_single(
    db: &DataDB,
    engine: &CommandEngine,
    route: ExecRoute,
    meta: &'static CommandMeta,
    args: &[Bytes],
    sync_wal: bool,
) -> Result<RespValue> {
    if !route.is_write {
        return if meta.needs_read_snapshot() {
            let snap = db.snapshot();
            engine.execute_readonly_meta(&snap, meta, args)
        } else {
            engine.execute_readonly_meta(db, meta, args)
        };
    }
    let (resp, batch) = if route.slot.is_some() {
        engine.execute_meta(db, meta, args)?
    } else {
        let snap = db.snapshot();
        engine.execute_meta(&snap, meta, args)?
    };
    if !batch.is_empty() {
        db.apply_batch_owned(batch, sync_wal)?;
    }
    Ok(resp)
}

fn run_readonly_batch(
    db: &DataDB,
    engine: &CommandEngine,
    items: &[BatchItem],
) -> Vec<Result<RespValue>> {
    let mut snap: Option<DataSnapshot<'_>> = None;
    let mut out = Vec::with_capacity(items.len());
    for (meta, args) in items {
        let res = if meta.needs_read_snapshot() {
            let s = snap.get_or_insert_with(|| db.snapshot());
            engine.execute_readonly_meta(s, meta, args)
        } else {
            engine.execute_readonly_meta(db, meta, args)
        };
        out.push(res);
    }
    out
}

pub(crate) fn run_write_batch(
    db: &DataDB,
    engine: &CommandEngine,
    items: &[BatchItem],
    sync_wal: bool,
) -> Vec<Result<RespValue>> {
    let mut batch_ov = TxOverlay::new(db);
    let mut results = Vec::with_capacity(items.len());
    for (meta, args) in items {
        let mut cmd_ov = TxOverlay::new(&batch_ov);
        let res = engine.execute_meta_in_overlay(&mut cmd_ov, meta, args);
        let delta = cmd_ov.into_delta();
        if res.is_ok() {
            batch_ov.merge_delta(delta);
        }
        results.push(res);
    }
    let batch = batch_ov.into_batch();
    if !batch.is_empty()
        && let Err(err) = db.apply_batch_owned(batch, sync_wal)
    {
        let msg = err.to_string();
        for res in &mut results {
            if res.is_ok() {
                *res = Err(Error::Command(msg.clone()));
            }
        }
    }
    results
}

#[cfg(test)]
mod tests {
    use tempfile::tempdir;

    use super::*;
    use crate::common::{StorageConfig, lookup_bytes};

    #[tokio::test]
    async fn srv_backend_01_dbsize_and_flush_offload_to_io_pool() {
        let dir = tempdir().expect("tmp");
        let db = Arc::new(DataDB::open(dir.path(), &StorageConfig::default()).expect("open"));
        let io_pool = Arc::new(StorageWorkerPool::start(2).expect("pool"));
        let pubsub = Arc::new(PubSubHub::new());
        let engine = Arc::new(CommandEngine::new(1).expect("engine"));
        let locks = Arc::new(LockManager::new_standalone(64));
        let backend = StandaloneBackend::new(
            db,
            Arc::clone(&io_pool),
            pubsub,
            Arc::clone(&engine),
            locks,
            false,
        );

        let set_meta = lookup_bytes(b"SET").expect("SET");
        let get_meta = lookup_bytes(b"GET").expect("GET");
        let dbsize_meta = lookup_bytes(b"DBSIZE").expect("DBSIZE");
        let flushdb_meta = lookup_bytes(b"FLUSHDB").expect("FLUSHDB");
        let flushall_meta = lookup_bytes(b"FLUSHALL").expect("FLUSHALL");

        assert_eq!(
            backend
                .execute_data_cmd(set_meta, &[Bytes::from("k1"), Bytes::from("v1")])
                .await
                .expect("set"),
            RespValue::SimpleString("OK".into())
        );
        assert_eq!(
            backend
                .execute_data_cmd(get_meta, &[Bytes::from("k1")])
                .await
                .expect("get"),
            RespValue::BulkString(Some(Bytes::from("v1")))
        );
        assert_eq!(io_pool.dispatched_count(), 0);

        assert_eq!(
            backend
                .execute_data_cmd(dbsize_meta, &[])
                .await
                .expect("dbsize 1"),
            RespValue::Integer(1)
        );
        assert_eq!(engine.keyspace_scan_snapshot().keys, 1);
        assert_eq!(io_pool.dispatched_count(), 1);

        assert_eq!(
            backend
                .execute_data_cmd(flushdb_meta, &[])
                .await
                .expect("flushdb"),
            RespValue::SimpleString("OK".into())
        );
        assert_eq!(io_pool.dispatched_count(), 2);

        assert_eq!(
            backend
                .execute_data_cmd(dbsize_meta, &[])
                .await
                .expect("dbsize 0"),
            RespValue::Integer(0)
        );
        assert_eq!(io_pool.dispatched_count(), 3);

        assert_eq!(
            backend
                .execute_data_cmd(flushall_meta, &[])
                .await
                .expect("flushall"),
            RespValue::SimpleString("OK".into())
        );
        assert_eq!(io_pool.dispatched_count(), 4);
    }

    #[tokio::test]
    async fn srv_backend_02_dbsize_stale_while_revalidate_and_scan_subcommand() {
        let dir = tempdir().expect("tmp");
        let clock = Arc::new(crate::engine::ManualClock::new(10_000));
        let db = Arc::new(DataDB::open(dir.path(), &StorageConfig::default()).expect("open"));
        let io_pool = Arc::new(StorageWorkerPool::start(2).expect("pool"));
        let pubsub = Arc::new(PubSubHub::new());
        let engine = Arc::new(
            CommandEngine::with_clock_and_metrics(1, clock.clone(), None)
                .expect("engine")
                .with_dbsize_cache_ttl_ms(10_000),
        );
        let locks = Arc::new(LockManager::new_standalone(64));
        let backend = StandaloneBackend::new(
            db,
            Arc::clone(&io_pool),
            pubsub,
            Arc::clone(&engine),
            locks,
            false,
        );

        let set_meta = lookup_bytes(b"SET").expect("SET");
        let dbsize_meta = lookup_bytes(b"DBSIZE").expect("DBSIZE");
        let flushdb_meta = lookup_bytes(b"FLUSHDB").expect("FLUSHDB");

        for i in 0..5u32 {
            backend
                .execute_data_cmd(set_meta, &[Bytes::from(format!("k{i}")), Bytes::from("v")])
                .await
                .expect("set");
        }

        // 1. 首次连续 10 次并发/顺序调用 DBSIZE: 立即返回且 Singleflight 仅派发 1 次
        let mut futs = Vec::new();
        for _ in 0..10 {
            futs.push(backend.execute_data_cmd(dbsize_meta, &[]));
        }
        for f in futs {
            let RespValue::Integer(n) = f.await.expect("dbsize") else {
                panic!("expected integer");
            };
            assert!(n >= 5, "expected >= 5, got {n}");
        }
        assert_eq!(io_pool.dispatched_count(), 1);

        let wait_completed = |prev: u64| {
            let eng = Arc::clone(&engine);
            async move {
                for _ in 0..200 {
                    if eng.keyspace_last_completed_ms() > prev {
                        return;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
                panic!("timed out waiting for background DBSIZE scan");
            }
        };
        wait_completed(0).await;
        assert_eq!(engine.keyspace_scan_snapshot().keys, 5);

        // 2. TTL 窗口内 (5s < 10s) 零后台派发, O(1) 返回 5
        clock.advance_ms(5_000);
        for _ in 0..5 {
            assert_eq!(
                backend
                    .execute_data_cmd(dbsize_meta, &[])
                    .await
                    .expect("cached dbsize"),
                RespValue::Integer(5)
            );
        }
        assert_eq!(io_pool.dispatched_count(), 1);

        // 3. 写入 2 键并推进过 TTL (累计 11s >= 10s): 立即返回旧快照 5 且仅触发 1 次刷新
        for i in 5..7u32 {
            backend
                .execute_data_cmd(set_meta, &[Bytes::from(format!("k{i}")), Bytes::from("v")])
                .await
                .expect("set more");
        }
        let prev_done = engine.keyspace_last_completed_ms();
        clock.advance_ms(6_000);
        assert_eq!(
            backend
                .execute_data_cmd(dbsize_meta, &[])
                .await
                .expect("stale dbsize"),
            RespValue::Integer(5)
        );
        assert_eq!(io_pool.dispatched_count(), 2);
        wait_completed(prev_done).await;
        assert_eq!(
            backend
                .execute_data_cmd(dbsize_meta, &[])
                .await
                .expect("refreshed dbsize"),
            RespValue::Integer(7)
        );
        assert_eq!(io_pool.dispatched_count(), 2);

        // 4. TTL 窗口内 DBSIZE SCAN 强制刷新并返回 OK
        backend
            .execute_data_cmd(set_meta, &[Bytes::from("k7"), Bytes::from("v")])
            .await
            .expect("set k7");
        let prev_done2 = engine.keyspace_last_completed_ms();
        clock.advance_ms(1_000);
        assert_eq!(
            backend
                .execute_data_cmd(dbsize_meta, &[Bytes::from("SCAN")])
                .await
                .expect("dbsize scan"),
            RespValue::SimpleString("OK".into())
        );
        assert_eq!(io_pool.dispatched_count(), 3);
        wait_completed(prev_done2).await;
        assert_eq!(
            backend
                .execute_data_cmd(dbsize_meta, &[])
                .await
                .expect("dbsize 8"),
            RespValue::Integer(8)
        );

        // 5. 非法参数返回 Syntax 错误; FLUSHDB 重置缓存为 0
        assert!(matches!(
            backend
                .execute_data_cmd(dbsize_meta, &[Bytes::from("BOGUS")])
                .await,
            Err(Error::Syntax(_))
        ));
        assert!(matches!(
            backend
                .execute_data_cmd(dbsize_meta, &[Bytes::from("SCAN"), Bytes::from("EXTRA")])
                .await,
            Err(Error::Syntax(_))
        ));
        backend
            .execute_data_cmd(flushdb_meta, &[])
            .await
            .expect("flushdb");
        assert_eq!(
            backend
                .execute_data_cmd(dbsize_meta, &[])
                .await
                .expect("dbsize 0"),
            RespValue::Integer(0)
        );
    }
}
