//! 统一执行后端契约 (`ExecutionBackend`) 与单机后端实现 (`StandaloneBackend`).

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use bytes::Bytes;

use crate::common::{CommandMeta, Error, Result};
use crate::engine::CommandEngine;
use crate::protocol::RespValue;
use crate::pubsub::PubSubHub;
use crate::server::worker::StorageWorkerPool;
use crate::storage::{DataDB, DataSnapshot, StorageBatch, StoreView, TxOverlay};

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

pub(crate) type BatchItem = (&'static CommandMeta, Vec<Bytes>);

/// 判断只读命令是否需要一致性 `DataSnapshot` (多键, 范围扫描或分块读取需要).
pub(crate) fn needs_read_snapshot(meta: &CommandMeta) -> bool {
    !matches!(
        meta.name,
        "GET"
            | "HGET"
            | "HMGET"
            | "HEXISTS"
            | "HLEN"
            | "ZSCORE"
            | "ZCARD"
            | "LLEN"
            | "LINDEX"
            | "SCARD"
            | "SISMEMBER"
            | "STRLEN"
            | "TTL"
            | "PTTL"
            | "TYPE"
            | "GETBIT"
            | "XLEN"
            | "JSON.GET"
            | "PING"
            | "ECHO"
    )
}

/// 命令执行路由上下文.
#[derive(Debug, Clone, Copy, Default)]
pub struct ExecRoute {
    pub slot: Option<u16>,
    pub is_write: bool,
    pub asking: bool,
    pub readonly_conn: bool,
}

/// 单机与集群统一的异步命令与批量提交后端契约.
pub trait ExecutionBackend: Send + Sync + 'static {
    fn check_route(
        &self,
        _slot: Option<u16>,
        _is_write: bool,
        _asking: bool,
        _readonly_conn: bool,
    ) -> Result<()> {
        Ok(())
    }

    fn prepare_read(
        &self,
        _slot: Option<u16>,
        _asking: bool,
        _readonly_conn: bool,
    ) -> BoxFuture<'_, Result<()>> {
        Box::pin(async { Ok(()) })
    }

    fn read_snapshot(&self) -> Arc<dyn StoreView>;

    fn execute_and_commit(
        &self,
        engine: Arc<CommandEngine>,
        route: ExecRoute,
        meta: &'static CommandMeta,
        args: Vec<Bytes>,
    ) -> BoxFuture<'_, Result<RespValue>>;

    fn execute_readonly_batch(
        &self,
        _engine: Arc<CommandEngine>,
        _items: Vec<BatchItem>,
    ) -> BoxFuture<'_, Result<Vec<Result<RespValue>>>> {
        Box::pin(async {
            Err(Error::Command(
                "readonly batch not supported on this backend".into(),
            ))
        })
    }

    fn execute_write_batch(
        &self,
        _engine: Arc<CommandEngine>,
        _items: Vec<BatchItem>,
    ) -> BoxFuture<'_, Result<Vec<Result<RespValue>>>> {
        Box::pin(async {
            Err(Error::Command(
                "write batch not supported on this backend".into(),
            ))
        })
    }

    fn commit_batch(
        &self,
        slot: Option<u16>,
        asking: bool,
        batch: StorageBatch,
    ) -> BoxFuture<'_, Result<()>>;

    fn publish_message(&self, channel: &[u8], payload: &[u8]) -> usize;

    fn data_db(&self) -> &Arc<DataDB>;

    fn is_cluster_enabled(&self) -> bool {
        false
    }

    /// 单机模式下允许直接在当前 `WorkerRuntime` 线程同步执行常规读写命令.
    fn execute_standalone_direct(
        &self,
        _engine: &CommandEngine,
        _route: ExecRoute,
        _meta: &'static CommandMeta,
        _args: &[Bytes],
    ) -> Option<Result<RespValue>> {
        None
    }

    /// 单机模式下允许直接在当前 `WorkerRuntime` 线程同步执行只读流水线批.
    fn execute_readonly_batch_direct(
        &self,
        _engine: &CommandEngine,
        _items: &[BatchItem],
    ) -> Option<Vec<Result<RespValue>>> {
        None
    }

    /// 单机模式下允许直接在当前 `WorkerRuntime` 线程同步执行写流水线批.
    fn execute_write_batch_direct(
        &self,
        _engine: &CommandEngine,
        _items: &[BatchItem],
    ) -> Option<Vec<Result<RespValue>>> {
        None
    }

    fn handle_cluster_command<'a>(
        &'a self,
        _args: &'a [Bytes],
        _now_ms: u64,
    ) -> BoxFuture<'a, Result<RespValue>> {
        Box::pin(async {
            Err(Error::Command(
                "This instance has cluster support disabled".into(),
            ))
        })
    }
}

/// 单机模式执行后端: 在 `StorageWorkerPool` 内完成单跳快照读取, 命令执行与 `DataDB` 落盘.
pub struct StandaloneBackend {
    db: Arc<DataDB>,
    io_pool: Arc<StorageWorkerPool>,
    pubsub: Arc<PubSubHub>,
    sync_wal: bool,
}

impl StandaloneBackend {
    pub fn new(
        db: Arc<DataDB>,
        io_pool: Arc<StorageWorkerPool>,
        pubsub: Arc<PubSubHub>,
        sync_wal: bool,
    ) -> Self {
        Self {
            db,
            io_pool,
            pubsub,
            sync_wal,
        }
    }
}

impl ExecutionBackend for StandaloneBackend {
    fn read_snapshot(&self) -> Arc<dyn StoreView> {
        Arc::new(self.db.owned_snapshot())
    }

    fn execute_and_commit(
        &self,
        engine: Arc<CommandEngine>,
        route: ExecRoute,
        meta: &'static CommandMeta,
        args: Vec<Bytes>,
    ) -> BoxFuture<'_, Result<RespValue>> {
        let db = Arc::clone(&self.db);
        let sync_wal = self.sync_wal;
        Box::pin(async move {
            self.io_pool
                .run(move || exec_standalone_single(&db, &engine, route, meta, &args, sync_wal))
                .await?
        })
    }

    fn execute_readonly_batch(
        &self,
        engine: Arc<CommandEngine>,
        items: Vec<BatchItem>,
    ) -> BoxFuture<'_, Result<Vec<Result<RespValue>>>> {
        let db = Arc::clone(&self.db);
        Box::pin(async move {
            self.io_pool
                .run(move || run_readonly_batch(&db, &engine, &items))
                .await
        })
    }

    fn execute_write_batch(
        &self,
        engine: Arc<CommandEngine>,
        items: Vec<BatchItem>,
    ) -> BoxFuture<'_, Result<Vec<Result<RespValue>>>> {
        let db = Arc::clone(&self.db);
        let sync_wal = self.sync_wal;
        Box::pin(async move {
            self.io_pool
                .run(move || run_write_batch(&db, &engine, &items, sync_wal))
                .await
        })
    }

    fn commit_batch(
        &self,
        _slot: Option<u16>,
        _asking: bool,
        batch: StorageBatch,
    ) -> BoxFuture<'_, Result<()>> {
        let db = Arc::clone(&self.db);
        let sync_wal = self.sync_wal;
        Box::pin(async move {
            if batch.is_empty() {
                return Ok(());
            }
            self.io_pool
                .run(move || db.apply_batch(&batch, sync_wal))
                .await?
        })
    }

    fn publish_message(&self, channel: &[u8], payload: &[u8]) -> usize {
        self.pubsub.publish(channel, payload)
    }

    fn data_db(&self) -> &Arc<DataDB> {
        &self.db
    }

    fn execute_standalone_direct(
        &self,
        engine: &CommandEngine,
        route: ExecRoute,
        meta: &'static CommandMeta,
        args: &[Bytes],
    ) -> Option<Result<RespValue>> {
        Some(exec_standalone_single(
            &self.db,
            engine,
            route,
            meta,
            args,
            self.sync_wal,
        ))
    }

    fn execute_readonly_batch_direct(
        &self,
        engine: &CommandEngine,
        items: &[BatchItem],
    ) -> Option<Vec<Result<RespValue>>> {
        Some(run_readonly_batch(&self.db, engine, items))
    }

    fn execute_write_batch_direct(
        &self,
        engine: &CommandEngine,
        items: &[BatchItem],
    ) -> Option<Vec<Result<RespValue>>> {
        Some(run_write_batch(&self.db, engine, items, self.sync_wal))
    }
}

fn exec_standalone_single(
    db: &DataDB,
    engine: &CommandEngine,
    route: ExecRoute,
    meta: &'static CommandMeta,
    args: &[Bytes],
    sync_wal: bool,
) -> Result<RespValue> {
    if !route.is_write {
        return if needs_read_snapshot(meta) {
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
        let res = if needs_read_snapshot(meta) {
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
