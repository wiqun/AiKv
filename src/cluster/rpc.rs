//! 轻量多路复用二进制 TCP `RpcTransport`: 三通道隔离, 断连重连与帧边界校验.

use std::future::Future;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use openraft::raft::{
    AppendEntriesRequest, TransferLeaderRequest, TransferLeaderResponse, VoteRequest, VoteResponse,
};
use parking_lot::{Mutex, RwLock};
use rustc_hash::FxHashMap;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::JoinHandle;

use crate::cluster::route::MetaCommand;
use crate::cluster::types::{
    AppendReply, ClusterSnapshotMeta, ClusterTypeConfig, ClusterVote, GroupId, NodeEndpoint,
    NodeId, decode_bin, encode_bin,
};
use crate::common::{Error, Result};

const MAX_RPC_FRAME_BYTES: usize = 64 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ChannelKind {
    Replication,
    Heartbeat,
    Snapshot,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) enum RpcRequest {
    AppendEntries {
        group_id: GroupId,
        rpc: AppendEntriesRequest<ClusterTypeConfig>,
    },
    AppendBatch {
        items: Vec<(GroupId, AppendEntriesRequest<ClusterTypeConfig>)>,
    },
    Vote {
        group_id: GroupId,
        rpc: VoteRequest<ClusterTypeConfig>,
    },
    PreVote {
        group_id: GroupId,
        rpc: VoteRequest<ClusterTypeConfig>,
    },
    InstallFullSnapshot {
        group_id: GroupId,
        vote: ClusterVote,
        meta: ClusterSnapshotMeta,
        data: Vec<u8>,
    },
    TransferLeader {
        group_id: GroupId,
        req: TransferLeaderRequest<ClusterTypeConfig>,
    },
    PubSubBroadcast {
        channel: Vec<u8>,
        payload: Vec<u8>,
    },
    ProposeMeta(MetaCommand),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) enum RpcResponse {
    AppendEntries(std::result::Result<AppendReply, String>),
    AppendBatch(Vec<std::result::Result<AppendReply, String>>),
    Vote(std::result::Result<VoteResponse<ClusterTypeConfig>, String>),
    InstallFullSnapshot(
        std::result::Result<openraft::raft::SnapshotResponse<ClusterTypeConfig>, String>,
    ),
    TransferLeader(std::result::Result<TransferLeaderResponse<ClusterTypeConfig>, String>),
    PubSubAck(usize),
    ProposeMeta(std::result::Result<u64, String>),
    Err(String),
}

pub(crate) type RpcFuture<'a> = Pin<Box<dyn Future<Output = RpcResponse> + Send + 'a>>;

pub(crate) trait RpcHandler: Send + Sync + 'static {
    fn handle(&self, req: RpcRequest) -> RpcFuture<'_>;
}

struct PeerCmd {
    payload: Vec<u8>,
    tx: oneshot::Sender<Result<Vec<u8>>>,
}

struct PeerChannel {
    tx: mpsc::Sender<PeerCmd>,
}

/// 通道隔离的节点间二进制 RPC 客户端连接池.
pub(crate) struct RpcClientPool {
    peers: Arc<RwLock<FxHashMap<NodeId, String>>>,
    conns: Mutex<FxHashMap<(NodeId, ChannelKind), Arc<PeerChannel>>>,
    connect_timeout: Duration,
    request_timeout: Duration,
    shutdown_tx: watch::Sender<bool>,
}

impl RpcClientPool {
    pub(crate) fn new(connect_timeout: Duration, request_timeout: Duration) -> Self {
        let (shutdown_tx, _) = watch::channel(false);
        Self {
            peers: Arc::new(RwLock::new(FxHashMap::default())),
            conns: Mutex::new(FxHashMap::default()),
            connect_timeout,
            request_timeout,
            shutdown_tx,
        }
    }

    pub(crate) fn register_peers(&self, endpoints: &[NodeEndpoint]) {
        let mut guard = self.peers.write();
        for ep in endpoints {
            guard.insert(ep.node_id, ep.raft_addr.clone());
        }
    }

    pub(crate) fn peer_ids_except(&self, self_id: NodeId) -> Vec<NodeId> {
        self.peers
            .read()
            .keys()
            .copied()
            .filter(|&id| id != self_id)
            .collect()
    }

    pub(crate) async fn call(
        &self,
        target: NodeId,
        channel: ChannelKind,
        req: &RpcRequest,
    ) -> Result<RpcResponse> {
        let payload = encode_bin(req)?;
        let ch = self.get_or_spawn_channel(target, channel);
        let (tx, rx) = oneshot::channel();
        ch.tx
            .send(PeerCmd { payload, tx })
            .await
            .map_err(|_| Error::Cluster("RPC peer channel closed".into()))?;
        let raw = tokio::time::timeout(self.request_timeout, rx)
            .await
            .map_err(|_| Error::Cluster(format!("RPC timeout to node {target}")))?
            .map_err(|_| Error::Cluster("RPC response dropped".into()))??;
        decode_bin(&raw)
    }

    fn get_or_spawn_channel(&self, target: NodeId, kind: ChannelKind) -> Arc<PeerChannel> {
        let mut guard = self.conns.lock();
        if let Some(ch) = guard.get(&(target, kind))
            && !ch.tx.is_closed()
        {
            return Arc::clone(ch);
        }
        let (tx, rx) = mpsc::channel(1024);
        let ch = Arc::new(PeerChannel { tx });
        guard.insert((target, kind), Arc::clone(&ch));
        let peers = Arc::clone(&self.peers);
        let mut shutdown_rx = self.shutdown_tx.subscribe();
        let connect_to = self.connect_timeout;
        tokio::spawn(async move {
            peer_io_loop(target, peers, connect_to, rx, &mut shutdown_rx).await;
        });
        ch
    }

    pub(crate) fn shutdown(&self) {
        let _ = self.shutdown_tx.send(true);
    }
}

async fn dial_and_send_first(
    target: NodeId,
    peers: &Arc<RwLock<FxHashMap<NodeId, String>>>,
    connect_timeout: Duration,
    rx: &mut mpsc::Receiver<PeerCmd>,
    shutdown_rx: &mut watch::Receiver<bool>,
    next_id: &AtomicU64,
    pending: &mut FxHashMap<u64, oneshot::Sender<Result<Vec<u8>>>>,
) -> Option<Option<TcpStream>> {
    let cmd = tokio::select! {
        _ = shutdown_rx.changed() => return None,
        c = rx.recv() => c?,
    };
    let mut s = match connect_peer(target, peers, connect_timeout).await {
        Ok(s) => s,
        Err(err) => {
            let _ = cmd.tx.send(Err(err));
            return Some(None);
        }
    };
    let id = next_id.fetch_add(1, Ordering::Relaxed);
    if let Err(err) = write_frame(&mut s, id, &cmd.payload).await {
        let _ = cmd.tx.send(Err(err));
        return Some(None);
    }
    pending.insert(id, cmd.tx);
    Some(Some(s))
}

async fn handle_connected_step(
    s: &mut TcpStream,
    rx: &mut mpsc::Receiver<PeerCmd>,
    shutdown_rx: &mut watch::Receiver<bool>,
    next_id: &AtomicU64,
    pending: &mut FxHashMap<u64, oneshot::Sender<Result<Vec<u8>>>>,
    len_buf: &mut [u8; 12],
) -> Option<bool> {
    tokio::select! {
        _ = shutdown_rx.changed() => None,
        maybe_cmd = rx.recv() => {
            let cmd = maybe_cmd?;
            let id = next_id.fetch_add(1, Ordering::Relaxed);
            if let Err(err) = write_frame(s, id, &cmd.payload).await {
                let _ = cmd.tx.send(Err(err));
                fail_all_pending(pending, "RPC write failed");
                Some(false)
            } else {
                pending.insert(id, cmd.tx);
                Some(true)
            }
        }
        read_res = read_frame_with_header(s, len_buf) => match read_res {
            Ok((req_id, body)) => {
                if let Some(tx) = pending.remove(&req_id) {
                    let _ = tx.send(Ok(body));
                }
                Some(true)
            }
            Err(err) => {
                fail_all_pending(pending, &err.to_string());
                Some(false)
            }
        }
    }
}

async fn peer_io_loop(
    target: NodeId,
    peers: Arc<RwLock<FxHashMap<NodeId, String>>>,
    connect_timeout: Duration,
    mut rx: mpsc::Receiver<PeerCmd>,
    shutdown_rx: &mut watch::Receiver<bool>,
) {
    let mut stream: Option<TcpStream> = None;
    let next_id = AtomicU64::new(1);
    let mut pending: FxHashMap<u64, oneshot::Sender<Result<Vec<u8>>>> = FxHashMap::default();
    let mut len_buf = [0u8; 12];

    loop {
        let Some(s) = stream.as_mut() else {
            let Some(new_stream) = dial_and_send_first(
                target,
                &peers,
                connect_timeout,
                &mut rx,
                shutdown_rx,
                &next_id,
                &mut pending,
            )
            .await
            else {
                break;
            };
            stream = new_stream;
            continue;
        };

        let Some(keep) = handle_connected_step(
            s,
            &mut rx,
            shutdown_rx,
            &next_id,
            &mut pending,
            &mut len_buf,
        )
        .await
        else {
            break;
        };
        if !keep {
            stream = None;
        }
    }
    fail_all_pending(&mut pending, "RPC peer shutting down");
}

async fn connect_peer(
    target: NodeId,
    peers: &Arc<RwLock<FxHashMap<NodeId, String>>>,
    timeout: Duration,
) -> Result<TcpStream> {
    let addr = peers
        .read()
        .get(&target)
        .cloned()
        .ok_or_else(|| Error::Cluster(format!("unknown peer node {target}")))?;
    let stream = tokio::time::timeout(timeout, TcpStream::connect(&addr))
        .await
        .map_err(|_| Error::Cluster(format!("connect timeout to node {target} ({addr})")))??;
    let _ = stream.set_nodelay(true);
    Ok(stream)
}

fn fail_all_pending(pending: &mut FxHashMap<u64, oneshot::Sender<Result<Vec<u8>>>>, msg: &str) {
    for (_, tx) in pending.drain() {
        let _ = tx.send(Err(Error::Cluster(msg.to_string())));
    }
}

/// 节点间二进制 RPC 服务端.
pub(crate) struct RpcServer {
    local_addr: SocketAddr,
    shutdown_tx: watch::Sender<bool>,
    task: JoinHandle<()>,
}

impl RpcServer {
    pub(crate) async fn start(bind_addr: &str, handler: Arc<dyn RpcHandler>) -> Result<Self> {
        let listener = TcpListener::bind(bind_addr).await?;
        let local_addr = listener.local_addr()?;
        let (shutdown_tx, mut shutdown_rx) = watch::channel(false);
        let task = tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = shutdown_rx.changed() => break,
                    res = listener.accept() => {
                        let Ok((stream, _)) = res else { continue; };
                        let _ = stream.set_nodelay(true);
                        let h = Arc::clone(&handler);
                        let rx = shutdown_rx.clone();
                        tokio::spawn(serve_rpc_conn(stream, h, rx));
                    }
                }
            }
        });
        Ok(Self {
            local_addr,
            shutdown_tx,
            task,
        })
    }

    pub(crate) fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    pub(crate) async fn shutdown(self) {
        let _ = self.shutdown_tx.send(true);
        let _ = self.task.await;
    }
}

async fn serve_rpc_conn(
    stream: TcpStream,
    handler: Arc<dyn RpcHandler>,
    mut shutdown_rx: watch::Receiver<bool>,
) {
    let (mut reader, mut writer) = stream.into_split();
    let (resp_tx, mut resp_rx) = mpsc::channel::<(u64, Vec<u8>)>(1024);
    let writer_task = tokio::spawn(async move {
        while let Some((req_id, payload)) = resp_rx.recv().await {
            if write_frame(&mut writer, req_id, &payload).await.is_err() {
                break;
            }
        }
    });

    let mut hdr = [0u8; 12];
    loop {
        tokio::select! {
            _ = shutdown_rx.changed() => break,
            res = read_frame_with_header(&mut reader, &mut hdr) => {
                let Ok((req_id, body)) = res else { break; };
                let h = Arc::clone(&handler);
                let tx = resp_tx.clone();
                tokio::spawn(async move {
                    let resp = match decode_bin::<RpcRequest>(&body) {
                        Ok(req) => h.handle(req).await,
                        Err(e) => RpcResponse::Err(e.to_string()),
                    };
                    if let Ok(bytes) = encode_bin(&resp) {
                        let _ = tx.send((req_id, bytes)).await;
                    }
                });
            }
        }
    }
    drop(resp_tx);
    let _ = writer_task.await;
}

async fn write_frame<W: AsyncWriteExt + Unpin>(
    writer: &mut W,
    req_id: u64,
    body: &[u8],
) -> Result<()> {
    let mut hdr = [0u8; 12];
    hdr[0..4].copy_from_slice(&(body.len() as u32).to_be_bytes());
    hdr[4..12].copy_from_slice(&req_id.to_be_bytes());
    writer.write_all(&hdr).await?;
    writer.write_all(body).await?;
    Ok(())
}

async fn read_frame_with_header<R: AsyncReadExt + Unpin>(
    reader: &mut R,
    hdr: &mut [u8; 12],
) -> Result<(u64, Vec<u8>)> {
    reader.read_exact(hdr).await?;
    let len = u32::from_be_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]) as usize;
    if len > MAX_RPC_FRAME_BYTES {
        return Err(Error::Protocol("RPC frame exceeds max size".into()));
    }
    let req_id = u64::from_be_bytes([
        hdr[4], hdr[5], hdr[6], hdr[7], hdr[8], hdr[9], hdr[10], hdr[11],
    ]);
    let mut body = vec![0u8; len];
    reader.read_exact(&mut body).await?;
    Ok((req_id, body))
}
