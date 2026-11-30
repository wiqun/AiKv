//! 统一执行后端契约 (`ExecutionBackend`) 与单机后端实现 (`StandaloneBackend`).

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use bytes::Bytes;

use crate::common::Result;
use crate::engine::CommandEngine;
use crate::protocol::RespValue;
use crate::pubsub::PubSubHub;
use crate::server::worker::StorageWorkerPool;
use crate::storage::{DataDB, StorageBatch, StoreView};

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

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

    fn read_snapshot(&self) -> Arc<dyn StoreView>;

    fn execute_and_commit(
        &self,
        engine: Arc<CommandEngine>,
        slot: Option<u16>,
        cmd: String,
        args: Vec<Bytes>,
    ) -> BoxFuture<'_, Result<RespValue>>;

    fn commit_batch(&self, slot: Option<u16>, batch: StorageBatch) -> BoxFuture<'_, Result<()>>;

    fn publish_message(&self, channel: &[u8], payload: &[u8]) -> usize;

    fn data_db(&self) -> &Arc<DataDB>;

    fn is_cluster_enabled(&self) -> bool {
        false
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
        _slot: Option<u16>,
        cmd: String,
        args: Vec<Bytes>,
    ) -> BoxFuture<'_, Result<RespValue>> {
        let db = Arc::clone(&self.db);
        let sync_wal = self.sync_wal;
        Box::pin(async move {
            self.io_pool
                .run(move || {
                    let snap = db.snapshot();
                    let (resp, batch) = engine.execute(&snap, &cmd, &args)?;
                    if !batch.is_empty() {
                        db.apply_batch(&batch, sync_wal)?;
                    }
                    Ok(resp)
                })
                .await?
        })
    }

    fn commit_batch(&self, _slot: Option<u16>, batch: StorageBatch) -> BoxFuture<'_, Result<()>> {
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
}
