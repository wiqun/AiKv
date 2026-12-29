//! 轻量多路复用二进制 TCP `RpcTransport`: 三通道隔离, 断连重连与帧边界校验.

use std::future::Future;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use bytes::{Buf, BufMut, Bytes, BytesMut};
use futures_util::stream::{FuturesUnordered, StreamExt};
use parking_lot::{Mutex, RwLock};
use rustc_hash::FxHashMap;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::JoinHandle;

use crate::cluster::raft_core::RaftWireMsg;
use crate::cluster::route::{MetaCommand, RouteSnapshot, RouteStore};
use crate::cluster::snapshot_transfer::SnapshotTransferHeader;
use crate::cluster::types::{GroupId, NodeEndpoint, NodeId, StagedMigrationManifest, decode_bin};
use crate::common::{Error, Result};

const MAX_RPC_FRAME_BYTES: usize = 64 * 1024 * 1024;
const RPC_IO_BUF_BYTES: usize = 64 * 1024;
const MAX_WRITE_BATCH_FRAMES: usize = 64;
const MAX_WRITE_BATCH_BYTES: usize = 256 * 1024;
const MAX_INFLIGHT_RPC_PER_CONN: usize = 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ChannelKind {
    Replication,
    #[allow(dead_code)]
    Heartbeat,
    Snapshot,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) enum RpcRequest {
    /// `ADR-0027` 同步 `Ready`-Loop 跨组单帧合并消息 (`AppendEntries` / `Resp` / `Vote` / `TimeoutNow`).
    MultiRaftBatch {
        msgs: Vec<RaftWireMsg>,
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
    MultiRaftBatchAck,
    SnapshotAck(std::result::Result<(), String>),
    SnapshotCommitMigration(std::result::Result<(), String>),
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

pub(crate) fn encode_rpc_request(req: &RpcRequest) -> Result<Vec<u8>> {
    let cap = match req {
        RpcRequest::MultiRaftBatch { msgs } => {
            let payload_bytes: usize = msgs
                .iter()
                .map(|m| match &m.payload {
                    crate::cluster::raft_core::RaftMsgPayload::AppendEntries {
                        entries, ..
                    } => 64 + entries.iter().map(|e| 48 + e.payload.len()).sum::<usize>(),
                    _ => 96,
                })
                .sum();
            64 + payload_bytes
        }
        _ => 256,
    };
    postcard::to_extend(req, Vec::with_capacity(cap))
        .map_err(|e| Error::Codec(format!("postcard encode error: {e}")))
}

fn encode_rpc_response(resp: &RpcResponse) -> Result<Vec<u8>> {
    let cap = match resp {
        RpcResponse::MultiRaftBatchAck
        | RpcResponse::SnapshotAck(_)
        | RpcResponse::PubSubAck(_) => 128,
        _ => 256,
    };
    postcard::to_extend(resp, Vec::with_capacity(cap))
        .map_err(|e| Error::Codec(format!("postcard encode error: {e}")))
}

struct PeerCmd {
    payload: Vec<u8>,
    /// `None` 表示单向零等待帧 (`req_id = 0`), 对端处理完不回包.
    tx: Option<oneshot::Sender<Result<Bytes>>>,
}

pub(crate) struct PeerChannel {
    tx: mpsc::Sender<PeerCmd>,
    oneway_tx: mpsc::UnboundedSender<Vec<u8>>,
}

impl PeerChannel {
    #[inline]
    pub(crate) fn is_closed(&self) -> bool {
        self.tx.is_closed() || self.oneway_tx.is_closed()
    }

    #[inline]
    pub(crate) fn send_oneway_encoded(&self, payload: Vec<u8>) -> std::result::Result<(), Vec<u8>> {
        self.oneway_tx.send(payload).map_err(|e| e.0)
    }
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
        let payload = encode_rpc_request(req)?;
        let ch = self.get_or_spawn_channel(target, channel, None);
        let (tx, rx) = oneshot::channel();
        ch.tx
            .send(PeerCmd {
                payload,
                tx: Some(tx),
            })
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

    pub(crate) fn get_oneway_channel(
        &self,
        target: NodeId,
        channel: ChannelKind,
        rt_handle: &tokio::runtime::Handle,
    ) -> Arc<PeerChannel> {
        self.get_or_spawn_channel(target, channel, Some(rt_handle))
    }

    fn get_or_spawn_channel(
        &self,
        target: NodeId,
        kind: ChannelKind,
        rt_handle: Option<&tokio::runtime::Handle>,
    ) -> Arc<PeerChannel> {
        let mut guard = self.conns.lock();
        if let Some(ch) = guard.get(&(target, kind))
            && !ch.tx.is_closed()
            && !ch.oneway_tx.is_closed()
        {
            return Arc::clone(ch);
        }
        let (tx, rx) = mpsc::channel(4096);
        let (oneway_tx, oneway_rx) = mpsc::unbounded_channel();
        let ch = Arc::new(PeerChannel { tx, oneway_tx });
        guard.insert((target, kind), Arc::clone(&ch));
        let resolver = self.resolver.clone();
        let mut shutdown_rx = self.shutdown_tx.subscribe();
        let connect_to = self.connect_timeout;
        let fut = async move {
            peer_io_loop(
                target,
                resolver,
                connect_to,
                rx,
                oneway_rx,
                &mut shutdown_rx,
            )
            .await;
        };
        if let Some(h) = rt_handle {
            h.spawn(fut);
        } else {
            tokio::spawn(fut);
        }
        ch
    }

    pub(crate) fn shutdown(&self) {
        let _ = self.shutdown_tx.send(true);
    }
}

type PendingMap = Arc<Mutex<FxHashMap<u64, oneshot::Sender<Result<Bytes>>>>>;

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
    let mut frame_reader = FrameReader::new();
    loop {
        match frame_reader.read_frame(&mut reader).await {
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

fn drain_peer_cmds(
    first: PeerCmd,
    rx: &mut mpsc::Receiver<PeerCmd>,
    oneway_rx: &mut mpsc::UnboundedReceiver<Vec<u8>>,
    out: &mut Vec<PeerCmd>,
) {
    out.clear();
    let mut total_bytes = 12 + first.payload.len();
    out.push(first);
    while out.len() < MAX_WRITE_BATCH_FRAMES && total_bytes < MAX_WRITE_BATCH_BYTES {
        match oneway_rx.try_recv() {
            Ok(payload) => {
                total_bytes = total_bytes.saturating_add(12 + payload.len());
                out.push(PeerCmd { payload, tx: None });
            }
            Err(_) => break,
        }
    }
    while out.len() < MAX_WRITE_BATCH_FRAMES && total_bytes < MAX_WRITE_BATCH_BYTES {
        match rx.try_recv() {
            Ok(cmd) => {
                total_bytes = total_bytes.saturating_add(12 + cmd.payload.len());
                out.push(cmd);
            }
            Err(_) => break,
        }
    }
}

async fn write_batch_on_conn(
    conn: &mut ActiveConn,
    batch_cmds: &mut Vec<PeerCmd>,
    write_buf: &mut BytesMut,
    next_id: &AtomicU64,
    pending: &PendingMap,
) -> bool {
    write_buf.clear();
    if batch_cmds.iter().any(|c| c.tx.is_some()) {
        let mut guard = pending.lock();
        for cmd in batch_cmds.drain(..) {
            if let Some(tx) = cmd.tx {
                let id = next_id.fetch_add(1, Ordering::Relaxed).max(1);
                guard.insert(id, tx);
                append_frame(write_buf, id, &cmd.payload);
            } else {
                append_frame(write_buf, 0, &cmd.payload);
            }
        }
    } else {
        // 纯单向帧 (100% MultiRaftBatch 热路径): 彻底跳过 pending.lock().
        for cmd in batch_cmds.drain(..) {
            append_frame(write_buf, 0, &cmd.payload);
        }
    }
    if let Err(err) = conn.writer.write_all(write_buf).await {
        fail_all_pending(pending, &format!("RPC write failed: {err}"));
        maybe_shrink_write_buf(write_buf);
        return false;
    }
    maybe_shrink_write_buf(write_buf);
    true
}

async fn peer_io_loop(
    target: NodeId,
    resolver: PeerResolver,
    connect_timeout: Duration,
    mut rx: mpsc::Receiver<PeerCmd>,
    mut oneway_rx: mpsc::UnboundedReceiver<Vec<u8>>,
    shutdown_rx: &mut watch::Receiver<bool>,
) {
    let next_id = AtomicU64::new(1);
    let pending: PendingMap = Arc::new(Mutex::new(FxHashMap::default()));
    let mut conn: Option<ActiveConn> = None;
    let mut write_buf = BytesMut::with_capacity(RPC_IO_BUF_BYTES);
    let mut batch_cmds = Vec::with_capacity(16);

    loop {
        let Some(active) = conn.as_mut() else {
            let cmd = tokio::select! {
                _ = shutdown_rx.changed() => break,
                o = oneway_rx.recv() => match o {
                    Some(payload) => PeerCmd { payload, tx: None },
                    None => break,
                },
                c = rx.recv() => match c {
                    Some(cmd) => cmd,
                    None => break,
                },
            };
            conn = open_peer_conn(
                target,
                &resolver,
                connect_timeout,
                &pending,
                cmd,
                &mut rx,
                &mut oneway_rx,
                &mut batch_cmds,
                &mut write_buf,
                &next_id,
            )
            .await;
            continue;
        };

        let keep = tokio::select! {
            _ = shutdown_rx.changed() => break,
            _ = &mut active.err_rx => false,
            maybe_ow = oneway_rx.recv() => match maybe_ow {
                Some(payload) => {
                    drain_peer_cmds(PeerCmd { payload, tx: None }, &mut rx, &mut oneway_rx, &mut batch_cmds);
                    write_batch_on_conn(active, &mut batch_cmds, &mut write_buf, &next_id, &pending).await
                }
                None => break,
            },
            maybe_cmd = rx.recv() => match maybe_cmd {
                Some(cmd) => {
                    drain_peer_cmds(cmd, &mut rx, &mut oneway_rx, &mut batch_cmds);
                    write_batch_on_conn(active, &mut batch_cmds, &mut write_buf, &next_id, &pending).await
                }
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

#[allow(clippy::too_many_arguments)]
async fn open_peer_conn(
    target: NodeId,
    resolver: &PeerResolver,
    connect_timeout: Duration,
    pending: &PendingMap,
    cmd: PeerCmd,
    rx: &mut mpsc::Receiver<PeerCmd>,
    oneway_rx: &mut mpsc::UnboundedReceiver<Vec<u8>>,
    batch_cmds: &mut Vec<PeerCmd>,
    write_buf: &mut BytesMut,
    next_id: &AtomicU64,
) -> Option<ActiveConn> {
    match establish_conn(target, resolver, connect_timeout, pending).await {
        Ok(mut c) => {
            drain_peer_cmds(cmd, rx, oneway_rx, batch_cmds);
            if write_batch_on_conn(&mut c, batch_cmds, write_buf, next_id, pending).await {
                Some(c)
            } else {
                c.reader_task.abort();
                None
            }
        }
        Err(err) => {
            if let Some(tx) = cmd.tx {
                let _ = tx.send(Err(err));
            }
            // 对端不可达时排空积压单向帧, 防止单点宕机反压阻塞其它存活对端的 ReadyDriver 分片.
            let mut dropped = 0usize;
            while dropped < 2048 {
                match rx.try_recv() {
                    Ok(queued) => {
                        if let Some(tx) = queued.tx {
                            let _ =
                                tx.send(Err(Error::Cluster(format!("peer {target} unreachable"))));
                        }
                        dropped += 1;
                    }
                    Err(_) => break,
                }
            }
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

async fn drive_rpc_future(req_id: u64, fut: RpcFuture) -> (u64, RpcResponse) {
    (req_id, fut.await)
}

async fn serve_rpc_conn(
    stream: TcpStream,
    handler: RpcDispatchFn,
    mut shutdown_rx: watch::Receiver<bool>,
) {
    let (mut reader, mut writer) = stream.into_split();
    let (resp_tx, mut resp_rx) = mpsc::channel::<(u64, Vec<u8>)>(1024);
    let writer_task = tokio::spawn(async move {
        let mut write_buf = BytesMut::with_capacity(RPC_IO_BUF_BYTES);
        while let Some((req_id, payload)) = resp_rx.recv().await {
            write_buf.clear();
            append_frame(&mut write_buf, req_id, &payload);
            let mut frames = 1usize;
            while frames < MAX_WRITE_BATCH_FRAMES && write_buf.len() < MAX_WRITE_BATCH_BYTES {
                match resp_rx.try_recv() {
                    Ok((id, data)) => {
                        append_frame(&mut write_buf, id, &data);
                        frames += 1;
                    }
                    Err(_) => break,
                }
            }
            if writer.write_all(&write_buf).await.is_err() {
                break;
            }
            maybe_shrink_write_buf(&mut write_buf);
        }
    });

    let mut frame_reader = FrameReader::new();
    let mut inflight = FuturesUnordered::new();
    loop {
        tokio::select! {
            _ = shutdown_rx.changed() => break,
            Some((req_id, resp)) = inflight.next(), if !inflight.is_empty() => {
                if let Ok(bytes) = encode_rpc_response(&resp)
                    && resp_tx.send((req_id, bytes)).await.is_err()
                {
                    break;
                }
            }
            res = frame_reader.read_frame(&mut reader), if inflight.len() < MAX_INFLIGHT_RPC_PER_CONN => {
                let Ok((req_id, body)) = res else { break; };
                match decode_bin::<RpcRequest>(&body) {
                    Ok(req) if req_id == 0 => {
                        // 单向零等待帧: 直接在读循环内非阻塞派发, 零 FuturesUnordered/回包开销.
                        drop(handler(req));
                    }
                    Ok(req) => {
                        let fut = handler(req);
                        inflight.push(drive_rpc_future(req_id, fut));
                    }
                    Err(e) => {
                        if let Ok(bytes) = encode_rpc_response(&RpcResponse::Err(e.to_string()))
                            && resp_tx.send((req_id, bytes)).await.is_err()
                        {
                            break;
                        }
                    }
                }
            }
        }
    }
    drop(resp_tx);
    let _ = writer_task.await;
}

fn append_frame(buf: &mut BytesMut, req_id: u64, body: &[u8]) {
    buf.reserve(12 + body.len());
    buf.put_u32(body.len() as u32);
    buf.put_u64(req_id);
    buf.put_slice(body);
}

fn maybe_shrink_write_buf(buf: &mut BytesMut) {
    if buf.capacity() > MAX_WRITE_BATCH_BYTES * 2 {
        *buf = BytesMut::with_capacity(RPC_IO_BUF_BYTES);
    }
}

struct FrameReader {
    buf: BytesMut,
}

impl FrameReader {
    fn new() -> Self {
        Self {
            buf: BytesMut::with_capacity(RPC_IO_BUF_BYTES),
        }
    }

    async fn read_frame<R: AsyncReadExt + Unpin>(
        &mut self,
        reader: &mut R,
    ) -> Result<(u64, Bytes)> {
        loop {
            if self.buf.len() >= 12 {
                let len = u32::from_be_bytes([self.buf[0], self.buf[1], self.buf[2], self.buf[3]])
                    as usize;
                if len > MAX_RPC_FRAME_BYTES {
                    return Err(Error::Protocol("RPC frame exceeds max size".into()));
                }
                let total = 12usize
                    .checked_add(len)
                    .ok_or_else(|| Error::Protocol("RPC frame size overflow".into()))?;
                if self.buf.len() >= total {
                    let req_id = u64::from_be_bytes([
                        self.buf[4],
                        self.buf[5],
                        self.buf[6],
                        self.buf[7],
                        self.buf[8],
                        self.buf[9],
                        self.buf[10],
                        self.buf[11],
                    ]);
                    self.buf.advance(12);
                    let body = self.buf.split_to(len).freeze();
                    return Ok((req_id, body));
                }
                let missing = total - self.buf.len();
                let spare = self.buf.capacity().saturating_sub(self.buf.len());
                if spare < missing {
                    self.buf.reserve(missing);
                }
            } else {
                let spare = self.buf.capacity().saturating_sub(self.buf.len());
                if spare < 4096 {
                    self.buf.reserve(RPC_IO_BUF_BYTES);
                }
            }
            if reader.read_buf(&mut self.buf).await? == 0 {
                return Err(Error::Io(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "RPC connection closed",
                )));
            }
        }
    }
}

#[cfg(test)]
#[path = "rpc_tests.rs"]
mod tests;
