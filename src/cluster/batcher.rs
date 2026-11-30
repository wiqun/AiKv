//! 节点级心跳合批器 (`AppendBatcher`): 按目标节点聚合空 `AppendEntries` 心跳以消除心跳风暴.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use openraft::raft::AppendEntriesRequest;
use tokio::sync::{mpsc, oneshot};

use crate::cluster::rpc::{ChannelKind, RpcClientPool, RpcRequest, RpcResponse};
use crate::cluster::types::{AppendReply, ClusterTypeConfig, GroupId, NodeId};
use crate::common::{Error, Result};

const BATCH_WINDOW: Duration = Duration::from_millis(1);
const MAX_BATCH_REQUESTS: usize = 512;

struct PendingAppend {
    target: NodeId,
    group_id: GroupId,
    rpc: AppendEntriesRequest<ClusterTypeConfig>,
    tx: oneshot::Sender<Result<AppendReply>>,
}

#[derive(Debug, Default)]
struct BatchStatsInner {
    batches: AtomicU64,
    requests: AtomicU64,
}

/// 节点级批量心跳聚合器 (`AppendBatcher`).
#[derive(Clone)]
pub struct AppendBatcher {
    tx: mpsc::Sender<PendingAppend>,
    stats: Arc<BatchStatsInner>,
}

impl AppendBatcher {
    pub(crate) fn spawn(pool: Arc<RpcClientPool>) -> Self {
        let (tx, rx) = mpsc::channel(1024);
        let stats = Arc::new(BatchStatsInner::default());
        tokio::spawn(collect_loop(pool, rx, Arc::clone(&stats)));
        Self { tx, stats }
    }

    pub(crate) async fn append(
        &self,
        target: NodeId,
        group_id: GroupId,
        rpc: AppendEntriesRequest<ClusterTypeConfig>,
    ) -> Result<AppendReply> {
        let (tx, rx) = oneshot::channel();
        self.tx
            .send(PendingAppend {
                target,
                group_id,
                rpc,
                tx,
            })
            .await
            .map_err(|_| Error::Cluster("AppendBatcher stopped".into()))?;
        rx.await
            .map_err(|_| Error::Cluster("AppendBatcher dropped request".into()))?
    }

    pub fn stats(&self) -> (u64, u64) {
        (
            self.stats.batches.load(Ordering::Relaxed),
            self.stats.requests.load(Ordering::Relaxed),
        )
    }
}

async fn collect_loop(
    pool: Arc<RpcClientPool>,
    mut rx: mpsc::Receiver<PendingAppend>,
    stats: Arc<BatchStatsInner>,
) {
    while let Some(first) = rx.recv().await {
        let deadline = tokio::time::Instant::now() + BATCH_WINDOW;
        let mut pending = vec![first];
        while pending.len() < MAX_BATCH_REQUESTS {
            match tokio::time::timeout_at(deadline, rx.recv()).await {
                Ok(Some(item)) => pending.push(item),
                Ok(None) | Err(_) => break,
            }
        }
        let mut by_target: BTreeMap<NodeId, Vec<PendingAppend>> = BTreeMap::new();
        for item in pending {
            by_target.entry(item.target).or_default().push(item);
        }
        for (target, group_batch) in by_target {
            stats.batches.fetch_add(1, Ordering::Relaxed);
            stats
                .requests
                .fetch_add(group_batch.len() as u64, Ordering::Relaxed);
            let p = Arc::clone(&pool);
            tokio::spawn(flush_target_batch(p, target, group_batch));
        }
    }
}

async fn flush_target_batch(pool: Arc<RpcClientPool>, target: NodeId, batch: Vec<PendingAppend>) {
    let mut items = Vec::with_capacity(batch.len());
    let mut txs = Vec::with_capacity(batch.len());
    for entry in batch {
        items.push((entry.group_id, entry.rpc));
        txs.push(entry.tx);
    }
    let res = pool
        .call(
            target,
            ChannelKind::Heartbeat,
            &RpcRequest::AppendBatch { items },
        )
        .await;
    match res {
        Ok(RpcResponse::AppendBatch(replies)) if replies.len() == txs.len() => {
            for (tx, rep) in txs.into_iter().zip(replies) {
                let mapped = rep.map_err(Error::Cluster);
                let _ = tx.send(mapped);
            }
        }
        Ok(RpcResponse::Err(msg)) => {
            for tx in txs {
                let _ = tx.send(Err(Error::Cluster(msg.clone())));
            }
        }
        Ok(_) => {
            for tx in txs {
                let _ = tx.send(Err(Error::Cluster(
                    "mismatched AppendBatch reply count".into(),
                )));
            }
        }
        Err(err) => {
            let msg = err.to_string();
            for tx in txs {
                let _ = tx.send(Err(Error::Cluster(msg.clone())));
            }
        }
    }
}
