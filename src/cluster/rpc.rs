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
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::JoinHandle;

use crate::cluster::route::{MetaCommand, RouteSnapshot, RouteStore};
use crate::cluster::snapshot_transfer::SnapshotTransferHeader;
use crate::cluster::types::{
    AppendReply, ClusterSnapshotMeta, ClusterTypeConfig, ClusterVote, GroupId, NodeEndpoint,
    NodeId, StagedMigrationManifest, decode_bin, encode_bin,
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
    SnapshotBegin(SnapshotTransferHeader),
    SnapshotChunk {
        transfer_id: u64,
        file_name: String,
        offset: u64,
        data: Vec<u8>,
        crc32c: u32,
    },
    SnapshotCommit {
        transfer_id: u64,
    },
    SnapshotAbort {
        transfer_id: u64,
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
    AddNode(NodeEndpoint),
    RemoveNode(NodeId),
    ExportSlotRange {
        group_id: GroupId,
        target_group: GroupId,
        target_members: Vec<NodeId>,
        slot_start: u16,
        slot_end: u16,
        min_route_version: u64,
    },
    InstallMigratedSlot {
        group_id: GroupId,
        migration_version: u64,
        manifest: StagedMigrationManifest,
    },
    FetchMigrationSst {
        group_id: GroupId,
        transfer_id: u64,
        slot_start: u16,
        slot_end: u16,
        target_node: NodeId,
    },
    CleanupMigratedSlot {
        group_id: GroupId,
        slot_start: u16,
        slot_end: u16,
        target_group: GroupId,
        migration_version: u64,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) enum RpcResponse {
    AppendEntries(std::result::Result<AppendReply, String>),
    AppendBatch(Vec<std::result::Result<AppendReply, String>>),
    Vote(std::result::Result<VoteResponse<ClusterTypeConfig>, String>),
    InstallFullSnapshot(
        std::result::Result<openraft::raft::SnapshotResponse<ClusterTypeConfig>, String>,
    ),
    SnapshotAck(std::result::Result<(), String>),
    SnapshotCommitMigration(std::result::Result<(), String>),
    TransferLeader(std::result::Result<TransferLeaderResponse<ClusterTypeConfig>, String>),
    PubSubAck(usize),
    ProposeMeta(std::result::Result<u64, String>),
    AddNode(std::result::Result<(), String>),
    RemoveNode(std::result::Result<(), String>),
    ExportSlotRange(std::result::Result<StagedMigrationManifest, String>),
    InstallMigratedSlot(std::result::Result<(), String>),
    FetchMigrationSst(std::result::Result<(), String>),
    CleanupMigratedSlot(std::result::Result<(), String>),
    Err(String),
}

pub(crate) type RpcFuture = Pin<Box<dyn Future<Output = RpcResponse> + Send>>;
pub(crate) type RpcDispatchFn = Arc<dyn Fn(RpcRequest) -> RpcFuture + Send + Sync>;

struct PeerCmd {
    payload: Vec<u8>,
    tx: oneshot::Sender<Result<Vec<u8>>>,
}

struct PeerChannel {
    tx: mpsc::Sender<PeerCmd>,
}

#[derive(Clone)]
struct PeerResolver {
    route_store: RouteStore,
    fallback_peers: Arc<RwLock<FxHashMap<NodeId, String>>>,
}

impl PeerResolver {
    fn new(route_store: RouteStore) -> Self {
        Self {
            route_store,
            fallback_peers: Arc::new(RwLock::new(FxHashMap::default())),
        }
    }

    fn resolve_addr(&self, target: NodeId) -> Option<String> {
        let snap = self.route_store.load();
        if snap.version > 0 {
            return snap.nodes.get(&target).map(|ep| ep.raft_addr.clone());
        }
        self.fallback_peers.read().get(&target).cloned()
    }

    fn peer_ids_except(&self, self_id: NodeId) -> Vec<NodeId> {
        let snap = self.route_store.load();
        if snap.version > 0 {
            return snap
                .nodes
                .keys()
                .copied()
                .filter(|&id| id != self_id)
                .collect();
        }
        self.fallback_peers
            .read()
            .keys()
            .copied()
            .filter(|&id| id != self_id)
            .collect()
    }
}

/// 通道隔离的节点间二进制 RPC 客户端连接池.
pub(crate) struct RpcClientPool {
    resolver: PeerResolver,
    conns: Mutex<FxHashMap<(NodeId, ChannelKind), Arc<PeerChannel>>>,
    connect_timeout: Duration,
    request_timeout: Duration,
    shutdown_tx: watch::Sender<bool>,
}

impl RpcClientPool {
    #[allow(dead_code)]
    pub(crate) fn new(connect_timeout: Duration, request_timeout: Duration) -> Self {
        Self::with_route_store(
            RouteStore::new(RouteSnapshot::new_empty()),
            connect_timeout,
            request_timeout,
        )
    }

    pub(crate) fn with_route_store(
        route_store: RouteStore,
        connect_timeout: Duration,
        request_timeout: Duration,
    ) -> Self {
        let (shutdown_tx, _) = watch::channel(false);
        Self {
            resolver: PeerResolver::new(route_store),
            conns: Mutex::new(FxHashMap::default()),
            connect_timeout,
            request_timeout,
            shutdown_tx,
        }
    }

    pub(crate) fn register_peers(&self, endpoints: &[NodeEndpoint]) {
        let mut guard = self.resolver.fallback_peers.write();
        for ep in endpoints {
            guard.insert(ep.node_id, ep.raft_addr.clone());
        }
    }

    pub(crate) fn peer_ids_except(&self, self_id: NodeId) -> Vec<NodeId> {
        self.resolver.peer_ids_except(self_id)
    }

    #[allow(dead_code)]
    pub(crate) fn evict_peer(&self, target: NodeId) {
        self.resolver.fallback_peers.write().remove(&target);
        self.conns.lock().retain(|&(nid, _), _| nid != target);
    }

    pub(crate) fn evict_stale_peers(&self) {
        let snap = self.resolver.route_store.load();
        if snap.version == 0 {
            return;
        }
        self.conns
            .lock()
            .retain(|&(nid, _), _| snap.nodes.contains_key(&nid));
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
        let timeout = if channel == ChannelKind::Snapshot {
            self.request_timeout.max(Duration::from_secs(15))
        } else {
            self.request_timeout
        };
        let raw = tokio::time::timeout(timeout, rx)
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
        let resolver = self.resolver.clone();
        let mut shutdown_rx = self.shutdown_tx.subscribe();
        let connect_to = self.connect_timeout;
        tokio::spawn(async move {
            peer_io_loop(target, resolver, connect_to, rx, &mut shutdown_rx).await;
        });
        ch
    }

    pub(crate) fn shutdown(&self) {
        let _ = self.shutdown_tx.send(true);
    }
}

type PendingMap = Arc<Mutex<FxHashMap<u64, oneshot::Sender<Result<Vec<u8>>>>>>;

struct ActiveConn {
    writer: OwnedWriteHalf,
    reader_task: JoinHandle<()>,
    err_rx: oneshot::Receiver<String>,
}

async fn establish_conn(
    target: NodeId,
    resolver: &PeerResolver,
    connect_timeout: Duration,
    pending: &PendingMap,
) -> Result<ActiveConn> {
    let stream = connect_peer(target, resolver, connect_timeout).await?;
    let (reader, writer) = stream.into_split();
    let (err_tx, err_rx) = oneshot::channel();
    let p = Arc::clone(pending);
    let reader_task = tokio::spawn(async move {
        reader_loop(reader, p, err_tx).await;
    });
    Ok(ActiveConn {
        writer,
        reader_task,
        err_rx,
    })
}

async fn reader_loop(
    mut reader: OwnedReadHalf,
    pending: PendingMap,
    err_tx: oneshot::Sender<String>,
) {
    let mut len_buf = [0u8; 12];
    loop {
        match read_frame_with_header(&mut reader, &mut len_buf).await {
            Ok((req_id, body)) => {
                if let Some(tx) = pending.lock().remove(&req_id) {
                    let _ = tx.send(Ok(body));
                }
            }
            Err(err) => {
                let msg = err.to_string();
                fail_all_pending(&pending, &msg);
                let _ = err_tx.send(msg);
                return;
            }
        }
    }
}

async fn write_cmd_on_conn(
    conn: &mut ActiveConn,
    cmd: PeerCmd,
    next_id: &AtomicU64,
    pending: &PendingMap,
) -> bool {
    let id = next_id.fetch_add(1, Ordering::Relaxed);
    pending.lock().insert(id, cmd.tx);
    if let Err(err) = write_frame(&mut conn.writer, id, &cmd.payload).await {
        if let Some(tx) = pending.lock().remove(&id) {
            let _ = tx.send(Err(Error::Cluster(err.to_string())));
        }
        fail_all_pending(pending, "RPC write failed");
        return false;
    }
    true
}

async fn peer_io_loop(
    target: NodeId,
    resolver: PeerResolver,
    connect_timeout: Duration,
    mut rx: mpsc::Receiver<PeerCmd>,
    shutdown_rx: &mut watch::Receiver<bool>,
) {
    let next_id = AtomicU64::new(1);
    let pending: PendingMap = Arc::new(Mutex::new(FxHashMap::default()));
    let mut conn: Option<ActiveConn> = None;

    loop {
        let Some(active) = conn.as_mut() else {
            let cmd = tokio::select! {
                _ = shutdown_rx.changed() => break,
                c = rx.recv() => match c {
                    Some(cmd) => cmd,
                    None => break,
                },
            };
            conn =
                open_peer_conn(target, &resolver, connect_timeout, &pending, cmd, &next_id).await;
            continue;
        };

        let keep = tokio::select! {
            _ = shutdown_rx.changed() => break,
            _ = &mut active.err_rx => false,
            maybe_cmd = rx.recv() => match maybe_cmd {
                Some(cmd) => write_cmd_on_conn(active, cmd, &next_id, &pending).await,
                None => break,
            },
        };
        if !keep && let Some(old) = conn.take() {
            old.reader_task.abort();
        }
    }
    if let Some(old) = conn.take() {
        old.reader_task.abort();
    }
    fail_all_pending(&pending, "RPC peer shutting down");
}

async fn open_peer_conn(
    target: NodeId,
    resolver: &PeerResolver,
    connect_timeout: Duration,
    pending: &PendingMap,
    cmd: PeerCmd,
    next_id: &AtomicU64,
) -> Option<ActiveConn> {
    match establish_conn(target, resolver, connect_timeout, pending).await {
        Ok(mut c) => {
            if write_cmd_on_conn(&mut c, cmd, next_id, pending).await {
                Some(c)
            } else {
                c.reader_task.abort();
                None
            }
        }
        Err(err) => {
            let _ = cmd.tx.send(Err(err));
            None
        }
    }
}

async fn connect_peer(
    target: NodeId,
    resolver: &PeerResolver,
    timeout: Duration,
) -> Result<TcpStream> {
    let addr = resolver
        .resolve_addr(target)
        .ok_or_else(|| Error::Cluster(format!("unknown peer node {target}")))?;
    let stream = tokio::time::timeout(timeout, TcpStream::connect(&addr))
        .await
        .map_err(|_| Error::Cluster(format!("connect timeout to node {target} ({addr})")))??;
    let _ = stream.set_nodelay(true);
    Ok(stream)
}

fn fail_all_pending(pending: &PendingMap, msg: &str) {
    let mut guard = pending.lock();
    for (_, tx) in guard.drain() {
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
    pub(crate) async fn start(bind_addr: &str, handler: RpcDispatchFn) -> Result<Self> {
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
    handler: RpcDispatchFn,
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
                let fut_opt = match decode_bin::<RpcRequest>(&body) {
                    Ok(req) => Ok(h(req)),
                    Err(e) => Err(RpcResponse::Err(e.to_string())),
                };
                tokio::spawn(async move {
                    let resp = match fut_opt {
                        Ok(fut) => fut.await,
                        Err(err_resp) => err_resp,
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
    let mut frame = Vec::with_capacity(12 + body.len());
    frame.extend_from_slice(&(body.len() as u32).to_be_bytes());
    frame.extend_from_slice(&req_id.to_be_bytes());
    frame.extend_from_slice(body);
    writer.write_all(&frame).await?;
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

#[cfg(test)]
mod tests {
    use super::*;

    fn echo_handler() -> RpcDispatchFn {
        Arc::new(|req| {
            Box::pin(async move {
                match req {
                    RpcRequest::PubSubBroadcast { payload, .. } => {
                        RpcResponse::Err(format!("echo:{}", payload.len()))
                    }
                    RpcRequest::InstallFullSnapshot { data, .. } => {
                        let tag = format!("{:08x}:", data.len());
                        let mut msg = String::with_capacity(data.len() + tag.len());
                        msg.push_str(&tag);
                        msg.push_str(&"r".repeat(data.len()));
                        RpcResponse::Err(msg)
                    }
                    _ => RpcResponse::Err("unexpected".into()),
                }
            })
        })
    }

    #[tokio::test]
    async fn clu_rpc_01_concurrent_large_and_small_frames_no_framing_corruption() {
        let server = RpcServer::start("127.0.0.1:0", echo_handler())
            .await
            .expect("start rpc server");
        let addr = server.local_addr().to_string();

        let pool = Arc::new(RpcClientPool::new(
            Duration::from_secs(2),
            Duration::from_secs(2),
        ));
        pool.register_peers(&[NodeEndpoint {
            node_id: 1,
            client_addr: addr.clone(),
            raft_addr: addr,
        }]);

        let mut tasks = Vec::with_capacity(16);
        for tid in 0..16usize {
            let p = Arc::clone(&pool);
            tasks.push(tokio::spawn(async move {
                for i in 0..50usize {
                    let size = if (tid + i).is_multiple_of(2) {
                        64 * 1024
                    } else {
                        128
                    };
                    let req = RpcRequest::InstallFullSnapshot {
                        group_id: 1,
                        vote: ClusterVote::new(1, 1),
                        meta: ClusterSnapshotMeta::default(),
                        data: vec![0xab; size],
                    };
                    let resp = p
                        .call(1, ChannelKind::Replication, &req)
                        .await
                        .expect("concurrent rpc call must succeed without framing error");
                    assert!(matches!(resp, RpcResponse::Err(ref s) if s.len() == size + 9));
                }
            }));
        }

        for t in tasks {
            t.await.expect("task join");
        }
        pool.shutdown();
        server.shutdown().await;
    }

    #[tokio::test]
    async fn rpc_pool_resolves_from_route_store_and_evicts_removed_peer() {
        let server = RpcServer::start(
            "127.0.0.1:0",
            Arc::new(|req| {
                Box::pin(async move {
                    match req {
                        RpcRequest::PubSubBroadcast { .. } => RpcResponse::PubSubAck(1),
                        _ => RpcResponse::Err("unexpected".into()),
                    }
                })
            }),
        )
        .await
        .expect("start rpc server");
        let addr2 = server.local_addr().to_string();

        let route_store = RouteStore::new(RouteSnapshot::new_empty());
        let pool = RpcClientPool::with_route_store(
            route_store.clone(),
            Duration::from_secs(2),
            Duration::from_secs(2),
        );
        pool.register_peers(&[NodeEndpoint {
            node_id: 1,
            client_addr: "127.0.0.1:6379".into(),
            raft_addr: "127.0.0.1:16379".into(),
        }]);
        assert_eq!(pool.peer_ids_except(99), vec![1]);

        let mut snap = RouteSnapshot::new_empty();
        snap.version = 1;
        snap.nodes.insert(
            2,
            NodeEndpoint {
                node_id: 2,
                client_addr: "127.0.0.1:6380".into(),
                raft_addr: addr2,
            },
        );
        snap.nodes.insert(
            3,
            NodeEndpoint {
                node_id: 3,
                client_addr: "127.0.0.1:6381".into(),
                raft_addr: "127.0.0.1:16381".into(),
            },
        );
        route_store.publish(snap.clone());

        let mut peers = pool.peer_ids_except(99);
        peers.sort_unstable();
        assert_eq!(peers, vec![2, 3]);

        let resp = pool
            .call(
                2,
                ChannelKind::Replication,
                &RpcRequest::PubSubBroadcast {
                    channel: b"ch".to_vec(),
                    payload: b"hi".to_vec(),
                },
            )
            .await
            .expect("route store peer 2 call must succeed");
        assert!(matches!(resp, RpcResponse::PubSubAck(1)));

        snap.version = 2;
        snap.nodes.remove(&2);
        route_store.publish(snap);
        pool.evict_stale_peers();

        assert_eq!(pool.peer_ids_except(99), vec![3]);
        assert!(
            pool.call(
                2,
                ChannelKind::Replication,
                &RpcRequest::PubSubBroadcast {
                    channel: b"ch".to_vec(),
                    payload: b"hi".to_vec(),
                },
            )
            .await
            .is_err()
        );

        pool.shutdown();
        server.shutdown().await;
    }
}
