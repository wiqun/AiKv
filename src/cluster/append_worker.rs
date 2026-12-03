//! 服务端按 `GroupId` 有序流水线消费 `AppendEntries` 的工作池 (`AppendWorkerPool`).

use std::collections::VecDeque;
use std::pin::Pin;

use futures_util::StreamExt;
use openraft::raft::AppendEntriesRequest;
use parking_lot::RwLock;
use rustc_hash::FxHashMap;
use tokio::sync::{Mutex as AsyncMutex, mpsc, oneshot, watch};
use tokio::task::JoinHandle;

use crate::cluster::data_sm::GroupStateMachine;
use crate::cluster::rpc::{RpcFuture, RpcResponse};
use crate::cluster::types::{AppendReply, ClusterTypeConfig, GroupId};

type ClusterRaft = openraft::Raft<ClusterTypeConfig, GroupStateMachine>;

struct AppendItem {
    rpc: AppendEntriesRequest<ClusterTypeConfig>,
    tx: oneshot::Sender<RpcResponse>,
}

/// 为每个共识组维护有序 `stream_append` 流水线消费者的工作池.
pub(crate) struct AppendWorkerPool {
    senders: RwLock<FxHashMap<GroupId, mpsc::Sender<AppendItem>>>,
    tasks: AsyncMutex<FxHashMap<GroupId, JoinHandle<()>>>,
    shutdown_rx: watch::Receiver<bool>,
}

impl AppendWorkerPool {
    pub(crate) fn new(shutdown_rx: watch::Receiver<bool>) -> Self {
        Self {
            senders: RwLock::new(FxHashMap::default()),
            tasks: AsyncMutex::new(FxHashMap::default()),
            shutdown_rx,
        }
    }

    #[allow(dead_code)]
    pub(crate) fn start(
        groups: &FxHashMap<GroupId, ClusterRaft>,
        shutdown_rx: &watch::Receiver<bool>,
    ) -> Self {
        let mut senders = FxHashMap::default();
        let mut tasks = FxHashMap::default();
        for (&gid, raft) in groups {
            let (tx, rx) = mpsc::channel(2048);
            senders.insert(gid, tx);
            let r = raft.clone();
            let srx = shutdown_rx.clone();
            tasks.insert(gid, tokio::spawn(run_group_worker(r, rx, srx)));
        }
        Self {
            senders: RwLock::new(senders),
            tasks: AsyncMutex::new(tasks),
            shutdown_rx: shutdown_rx.clone(),
        }
    }

    pub(crate) async fn add_group(&self, gid: GroupId, raft: ClusterRaft) {
        let mut tasks = self.tasks.lock().await;
        if self.senders.read().contains_key(&gid) {
            return;
        }
        let (tx, rx) = mpsc::channel(2048);
        self.senders.write().insert(gid, tx);
        let srx = self.shutdown_rx.clone();
        tasks.insert(gid, tokio::spawn(run_group_worker(raft, rx, srx)));
    }

    pub(crate) async fn remove_group(&self, gid: GroupId) {
        self.senders.write().remove(&gid);
        let handle = self.tasks.lock().await.remove(&gid);
        if let Some(t) = handle {
            let _ = t.await;
        }
    }

    /// 按 TCP 读帧到达顺序将 `AppendEntries` 投递至对应共识组流水线.
    pub(crate) fn enqueue(
        &self,
        group_id: GroupId,
        rpc: AppendEntriesRequest<ClusterTypeConfig>,
    ) -> RpcFuture {
        let Some(sender) = self.senders.read().get(&group_id).cloned() else {
            return Box::pin(async move { RpcResponse::Err(format!("unknown group {group_id}")) });
        };
        let (tx, rx) = oneshot::channel();
        match sender.try_send(AppendItem { rpc, tx }) {
            Ok(()) => Box::pin(async move {
                rx.await
                    .unwrap_or_else(|_| RpcResponse::Err("append worker closed".into()))
            }),
            Err(mpsc::error::TrySendError::Full(item)) => Box::pin(async move {
                if sender.send(item).await.is_err() {
                    return RpcResponse::Err("append worker closed".into());
                }
                rx.await
                    .unwrap_or_else(|_| RpcResponse::Err("append worker closed".into()))
            }),
            Err(mpsc::error::TrySendError::Closed(_)) => {
                Box::pin(async { RpcResponse::Err("append worker closed".into()) })
            }
        }
    }

    pub(crate) async fn shutdown(&self) {
        self.senders.write().clear();
        let tasks: Vec<JoinHandle<()>> = self.tasks.lock().await.drain().map(|(_, t)| t).collect();
        for t in tasks {
            let _ = t.await;
        }
    }
}

async fn run_group_worker(
    raft: ClusterRaft,
    mut rx: mpsc::Receiver<AppendItem>,
    mut shutdown_rx: watch::Receiver<bool>,
) {
    loop {
        let first = tokio::select! {
            _ = shutdown_rx.changed() => return,
            item = rx.recv() => match item {
                Some(v) => v,
                None => return,
            },
        };
        if !drive_one_stream(&raft, first, &mut rx, &mut shutdown_rx).await {
            return;
        }
    }
}

async fn drive_one_stream(
    raft: &ClusterRaft,
    first: AppendItem,
    rx: &mut mpsc::Receiver<AppendItem>,
    shutdown_rx: &mut watch::Receiver<bool>,
) -> bool {
    let (in_tx, in_rx) = mpsc::channel::<AppendEntriesRequest<ClusterTypeConfig>>(64);
    let mut waiters: VecDeque<oneshot::Sender<RpcResponse>> = VecDeque::new();
    waiters.push_back(first.tx);
    if in_tx.send(first.rpc).await.is_err() {
        fail_waiters(&mut waiters, "append input stream closed");
        return false;
    }
    let input_stream = Box::pin(futures_util::stream::unfold(in_rx, |mut r| async move {
        r.recv().await.map(|req| (req, r))
    }));
    let mut out_stream = std::pin::pin!(raft.stream_append(input_stream));
    let mut staged: Option<AppendItem> = None;

    let keep = pump_stream(
        &in_tx,
        &mut out_stream,
        rx,
        shutdown_rx,
        &mut waiters,
        &mut staged,
    )
    .await;
    drop(in_tx);
    fail_waiters(&mut waiters, "append stream reset");
    if let Some(item) = staged {
        let _ = item.tx.send(RpcResponse::Err("append stream reset".into()));
    }
    keep
}

async fn pump_stream<S>(
    in_tx: &mpsc::Sender<AppendEntriesRequest<ClusterTypeConfig>>,
    out_stream: &mut Pin<&mut S>,
    rx: &mut mpsc::Receiver<AppendItem>,
    shutdown_rx: &mut watch::Receiver<bool>,
    waiters: &mut VecDeque<oneshot::Sender<RpcResponse>>,
    staged: &mut Option<AppendItem>,
) -> bool
where
    S: futures_util::Stream<
            Item = std::result::Result<
                openraft::raft::AppendResult<ClusterTypeConfig>,
                openraft::errors::Fatal<ClusterTypeConfig>,
            >,
        >,
{
    loop {
        if !try_forward_staged(in_tx, waiters, staged) {
            return true;
        }
        tokio::select! {
            _ = shutdown_rx.changed() => return false,
            maybe_item = rx.recv(), if staged.is_none() => match maybe_item {
                Some(item) => *staged = Some(item),
                None => return false,
            },
            maybe_res = out_stream.next() => match maybe_res {
                Some(Ok(reply)) => {
                    let is_err = reply.is_err();
                    if let Some(tx) = waiters.pop_front() {
                        let _ = tx.send(RpcResponse::AppendEntries(Ok(AppendReply::from(reply))));
                    }
                    if is_err {
                        return true;
                    }
                }
                Some(Err(fatal)) => {
                    if let Some(tx) = waiters.pop_front() {
                        let _ = tx.send(RpcResponse::AppendEntries(Err(fatal.to_string())));
                    }
                    return false;
                }
                None => return true,
            },
        }
    }
}

fn try_forward_staged(
    in_tx: &mpsc::Sender<AppendEntriesRequest<ClusterTypeConfig>>,
    waiters: &mut VecDeque<oneshot::Sender<RpcResponse>>,
    staged: &mut Option<AppendItem>,
) -> bool {
    let Some(item) = staged.take() else {
        return true;
    };
    match in_tx.try_send(item.rpc) {
        Ok(()) => {
            waiters.push_back(item.tx);
            true
        }
        Err(mpsc::error::TrySendError::Full(rpc)) => {
            *staged = Some(AppendItem { rpc, tx: item.tx });
            true
        }
        Err(mpsc::error::TrySendError::Closed(_)) => {
            let _ = item
                .tx
                .send(RpcResponse::Err("append stream closed".into()));
            false
        }
    }
}

fn fail_waiters(waiters: &mut VecDeque<oneshot::Sender<RpcResponse>>, msg: &str) {
    while let Some(tx) = waiters.pop_front() {
        let _ = tx.send(RpcResponse::Err(msg.to_string()));
    }
}
