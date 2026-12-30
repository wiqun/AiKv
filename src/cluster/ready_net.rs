//! 跨组单帧 `MultiRaftBatch` 直通派发器 (`ReadyNetDispatcher`).
//!
//! `T33`: 直接按 peer 打包并同步推送至 `RpcClientPool` 内部 `oneway_tx`,
//! 消除中间 `mpsc` + 独立 tokio 转发协程 + `pending.lock()` (每笔 `SET` 少 4 次异步跳).

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use rustc_hash::FxHashMap;

use crate::cluster::raft_core::RaftWireMsg;
use crate::cluster::rpc::{
    ChannelKind, PeerChannel, RpcClientPool, RpcRequest, encode_rpc_request,
};
use crate::cluster::types::NodeId;

pub(crate) struct ReadyNetDispatcher {
    rpc_pool: Arc<RpcClientPool>,
    runtime_handle: tokio::runtime::Handle,
    /// 按 `ReadyDriver` 分片线程本地缓存 `Replication` 通道直链, 热路径零 `conns.lock()`.
    peer_cache: FxHashMap<NodeId, Arc<PeerChannel>>,
    frames_sent: Arc<AtomicU64>,
    msgs_sent: Arc<AtomicU64>,
}

impl Clone for ReadyNetDispatcher {
    fn clone(&self) -> Self {
        Self {
            rpc_pool: Arc::clone(&self.rpc_pool),
            runtime_handle: self.runtime_handle.clone(),
            peer_cache: FxHashMap::default(),
            frames_sent: Arc::clone(&self.frames_sent),
            msgs_sent: Arc::clone(&self.msgs_sent),
        }
    }
}

impl ReadyNetDispatcher {
    pub(crate) fn new(
        rpc_pool: Arc<RpcClientPool>,
        runtime_handle: tokio::runtime::Handle,
    ) -> Self {
        Self {
            rpc_pool,
            runtime_handle,
            peer_cache: FxHashMap::default(),
            frames_sent: Arc::new(AtomicU64::new(0)),
            msgs_sent: Arc::new(AtomicU64::new(0)),
        }
    }

    #[inline]
    fn send_batch_to_peer(&mut self, peer: NodeId, batch: Vec<RaftWireMsg>) -> bool {
        let Ok(mut payload) = encode_rpc_request(&RpcRequest::MultiRaftBatch { msgs: batch })
        else {
            return false;
        };
        if let Some(ch) = self.peer_cache.get(&peer)
            && !ch.is_closed()
        {
            match ch.send_oneway_encoded(payload) {
                Ok(sent) => return sent,
                Err(returned) => payload = returned,
            }
        }
        let ch =
            self.rpc_pool
                .get_oneway_channel(peer, ChannelKind::Replication, &self.runtime_handle);
        match ch.send_oneway_encoded(payload) {
            Ok(sent) => {
                self.peer_cache.insert(peer, ch);
                sent
            }
            Err(_) => {
                self.peer_cache.remove(&peer);
                false
            }
        }
    }

    /// 非阻塞按 peer 直推单帧 `MultiRaftBatch` 至 `peer_io_loop` `oneway_tx` (零 `conns.lock()`).
    pub(crate) fn send_grouped(&mut self, msgs: Vec<RaftWireMsg>) {
        if msgs.is_empty() {
            return;
        }
        let first_to = msgs[0].to;
        if msgs.len() == 1 || msgs.iter().all(|m| m.to == first_to) {
            let n = msgs.len() as u64;
            if self.send_batch_to_peer(first_to, msgs) {
                self.frames_sent.fetch_add(1, Ordering::Relaxed);
                self.msgs_sent.fetch_add(n, Ordering::Relaxed);
            }
            return;
        }
        let mut by_peer: FxHashMap<NodeId, Vec<RaftWireMsg>> = FxHashMap::default();
        for m in msgs {
            by_peer.entry(m.to).or_default().push(m);
        }
        for (peer, batch) in by_peer {
            let n = batch.len() as u64;
            if self.send_batch_to_peer(peer, batch) {
                self.frames_sent.fetch_add(1, Ordering::Relaxed);
                self.msgs_sent.fetch_add(n, Ordering::Relaxed);
            }
        }
    }

    pub(crate) fn stats(&self) -> (u64, u64) {
        (
            self.frames_sent.load(Ordering::Relaxed),
            self.msgs_sent.load(Ordering::Relaxed),
        )
    }

    pub(crate) fn shutdown(&self) {}
}
