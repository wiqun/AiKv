//! `openraft 0.10.2` `RaftNetworkFactory` 与 `RaftNetworkV2` 三通道隔离适配.

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use futures_util::{Stream, StreamExt};
use openraft::BasicNode;
use openraft::OptionalSend;
use openraft::anyerror::AnyError;
use openraft::base::{BoxFuture, BoxStream};
use openraft::entry::RaftEntry;
use openraft::errors::{RPCError, ReplicationClosed, StreamingError, Unreachable};
use openraft::network::{Backoff, RPCOption, RaftNetworkFactory, RaftNetworkV2};
use openraft::raft::{
    AppendEntriesRequest, AppendResult, SnapshotResponse, TransferLeaderRequest,
    TransferLeaderResponse, VoteRequest, VoteResponse,
};

use crate::cluster::batcher::AppendBatcher;
use crate::cluster::rpc::{ChannelKind, RpcClientPool, RpcRequest, RpcResponse};
use crate::cluster::types::{
    ClusterLogId, ClusterSnapshot, ClusterTypeConfig, ClusterVote, GroupId, NodeId, SnapshotCursor,
};

/// 为指定 `GroupId` 创建隔离通道连接 (`Replication` / `Heartbeat` / `Snapshot`) 的网络工厂.
#[derive(Clone)]
pub(crate) struct GroupNetworkFactory {
    group_id: GroupId,
    pool: Arc<RpcClientPool>,
    batcher: AppendBatcher,
}

impl GroupNetworkFactory {
    pub(crate) fn new(group_id: GroupId, pool: Arc<RpcClientPool>, batcher: AppendBatcher) -> Self {
        Self {
            group_id,
            pool,
            batcher,
        }
    }
}

impl RaftNetworkFactory<ClusterTypeConfig> for GroupNetworkFactory {
    type Network = GroupNetwork;

    async fn new_client(&mut self, target: NodeId, _node: &BasicNode) -> Self::Network {
        GroupNetwork {
            target,
            group_id: self.group_id,
            channel: ChannelKind::Replication,
            pool: Arc::clone(&self.pool),
            batcher: self.batcher.clone(),
        }
    }

    async fn new_heartbeat_client(&mut self, target: NodeId, _node: &BasicNode) -> Self::Network {
        GroupNetwork {
            target,
            group_id: self.group_id,
            channel: ChannelKind::Heartbeat,
            pool: Arc::clone(&self.pool),
            batcher: self.batcher.clone(),
        }
    }

    async fn new_snapshot_client(&mut self, target: NodeId, _node: &BasicNode) -> Self::Network {
        GroupNetwork {
            target,
            group_id: self.group_id,
            channel: ChannelKind::Snapshot,
            pool: Arc::clone(&self.pool),
            batcher: self.batcher.clone(),
        }
    }
}

pub(crate) struct GroupNetwork {
    target: NodeId,
    group_id: GroupId,
    channel: ChannelKind,
    pool: Arc<RpcClientPool>,
    batcher: AppendBatcher,
}

impl RaftNetworkV2<ClusterTypeConfig> for GroupNetwork {
    type SnapshotData = SnapshotCursor;

    async fn append_entries(
        &mut self,
        rpc: AppendEntriesRequest<ClusterTypeConfig>,
        _option: RPCOption,
    ) -> std::result::Result<AppendResult<ClusterTypeConfig>, RPCError<ClusterTypeConfig>> {
        send_append_rpc(
            &self.pool,
            &self.batcher,
            self.target,
            self.group_id,
            self.channel,
            rpc,
        )
        .await
    }

    fn stream_append<'s, S>(
        &'s mut self,
        input: S,
        _option: RPCOption,
    ) -> BoxFuture<
        's,
        std::result::Result<
            BoxStream<
                's,
                std::result::Result<AppendResult<ClusterTypeConfig>, RPCError<ClusterTypeConfig>>,
            >,
            RPCError<ClusterTypeConfig>,
        >,
    >
    where
        S: Stream<Item = AppendEntriesRequest<ClusterTypeConfig>> + OptionalSend + Unpin + 'static,
    {
        let pool = Arc::clone(&self.pool);
        let batcher = self.batcher.clone();
        let target = self.target;
        let gid = self.group_id;
        let ch = self.channel;
        let strm = input
            .map(move |rpc| {
                let p = Arc::clone(&pool);
                let b = batcher.clone();
                let expected_last = rpc
                    .entries
                    .last()
                    .map(RaftEntry::log_id)
                    .or(rpc.prev_log_id);
                async move {
                    let res = send_append_rpc(&p, &b, target, gid, ch, rpc).await;
                    (expected_last, res)
                }
            })
            .buffered(16)
            .scan(false, |stopped, item| {
                std::future::ready(advance_stream_ack(stopped, item))
            });
        let boxed: BoxStream<'s, _> = Box::pin(strm);
        Box::pin(async move { Ok(boxed) })
    }

    async fn vote(
        &mut self,
        rpc: VoteRequest<ClusterTypeConfig>,
        _option: RPCOption,
    ) -> std::result::Result<VoteResponse<ClusterTypeConfig>, RPCError<ClusterTypeConfig>> {
        let resp = self
            .pool
            .call(
                self.target,
                self.channel,
                &RpcRequest::Vote {
                    group_id: self.group_id,
                    rpc,
                },
            )
            .await
            .map_err(|e| {
                RPCError::Unreachable(Unreachable::new(&AnyError::error(e.to_string())))
            })?;
        match resp {
            RpcResponse::Vote(Ok(v)) => Ok(v),
            RpcResponse::Vote(Err(msg)) | RpcResponse::Err(msg) => Err(RPCError::Unreachable(
                Unreachable::new(&AnyError::error(msg)),
            )),
            _ => Err(RPCError::Unreachable(Unreachable::new(&AnyError::error(
                "unexpected Vote RPC response",
            )))),
        }
    }

    async fn pre_vote(
        &mut self,
        rpc: VoteRequest<ClusterTypeConfig>,
        _option: RPCOption,
    ) -> std::result::Result<VoteResponse<ClusterTypeConfig>, RPCError<ClusterTypeConfig>> {
        let resp = self
            .pool
            .call(
                self.target,
                self.channel,
                &RpcRequest::PreVote {
                    group_id: self.group_id,
                    rpc,
                },
            )
            .await
            .map_err(|e| {
                RPCError::Unreachable(Unreachable::new(&AnyError::error(e.to_string())))
            })?;
        match resp {
            RpcResponse::Vote(Ok(v)) => Ok(v),
            RpcResponse::Vote(Err(msg)) | RpcResponse::Err(msg) => Err(RPCError::Unreachable(
                Unreachable::new(&AnyError::error(msg)),
            )),
            _ => Err(RPCError::Unreachable(Unreachable::new(&AnyError::error(
                "unexpected PreVote RPC response",
            )))),
        }
    }

    async fn full_snapshot(
        &mut self,
        vote: ClusterVote,
        snapshot: ClusterSnapshot,
        cancel: impl Future<Output = ReplicationClosed> + OptionalSend + 'static,
        _option: RPCOption,
    ) -> std::result::Result<SnapshotResponse<ClusterTypeConfig>, StreamingError<ClusterTypeConfig>>
    {
        let req = RpcRequest::InstallFullSnapshot {
            group_id: self.group_id,
            vote,
            meta: snapshot.meta,
            data: snapshot.snapshot.into_inner(),
        };
        let fut = self.pool.call(self.target, ChannelKind::Snapshot, &req);
        tokio::select! {
            closed = cancel => Err(StreamingError::Closed(closed)),
            res = fut => match res {
                Ok(RpcResponse::InstallFullSnapshot(Ok(r))) => Ok(r),
                Ok(RpcResponse::InstallFullSnapshot(Err(msg))) | Ok(RpcResponse::Err(msg)) => {
                    Err(StreamingError::Unreachable(Unreachable::new(&AnyError::error(msg))))
                }
                Ok(_) => Err(StreamingError::Unreachable(Unreachable::new(&AnyError::error(
                    "unexpected snapshot RPC response",
                )))),
                Err(err) => Err(StreamingError::Unreachable(Unreachable::new(&AnyError::error(
                    err.to_string(),
                )))),
            }
        }
    }

    async fn transfer_leader(
        &mut self,
        req: TransferLeaderRequest<ClusterTypeConfig>,
        _option: RPCOption,
    ) -> std::result::Result<TransferLeaderResponse<ClusterTypeConfig>, RPCError<ClusterTypeConfig>>
    {
        let resp = self
            .pool
            .call(
                self.target,
                self.channel,
                &RpcRequest::TransferLeader {
                    group_id: self.group_id,
                    req,
                },
            )
            .await
            .map_err(|e| {
                RPCError::Unreachable(Unreachable::new(&AnyError::error(e.to_string())))
            })?;
        match resp {
            RpcResponse::TransferLeader(Ok(r)) => Ok(r),
            RpcResponse::TransferLeader(Err(msg)) | RpcResponse::Err(msg) => Err(
                RPCError::Unreachable(Unreachable::new(&AnyError::error(msg))),
            ),
            _ => Err(RPCError::Unreachable(Unreachable::new(&AnyError::error(
                "unexpected TransferLeader RPC response",
            )))),
        }
    }

    fn backoff(&self) -> Option<Backoff> {
        let fast = [
            Duration::from_millis(20),
            Duration::from_millis(50),
            Duration::from_millis(100),
        ]
        .into_iter();
        Some(Backoff::new(
            fast.chain(std::iter::repeat(Duration::from_millis(200))),
        ))
    }
}

fn advance_stream_ack(
    stopped: &mut bool,
    item: (
        Option<ClusterLogId>,
        std::result::Result<AppendResult<ClusterTypeConfig>, RPCError<ClusterTypeConfig>>,
    ),
) -> Option<std::result::Result<AppendResult<ClusterTypeConfig>, RPCError<ClusterTypeConfig>>> {
    if *stopped {
        return None;
    }
    let (expected_last, res) = item;
    match res {
        Ok(reply) => {
            if reply.as_ref().ok() != Some(&expected_last) {
                *stopped = true;
            }
            Some(Ok(reply))
        }
        Err(err) => {
            *stopped = true;
            Some(Err(err))
        }
    }
}

async fn send_append_rpc(
    pool: &RpcClientPool,
    batcher: &AppendBatcher,
    target: NodeId,
    group_id: GroupId,
    channel: ChannelKind,
    rpc: AppendEntriesRequest<ClusterTypeConfig>,
) -> std::result::Result<AppendResult<ClusterTypeConfig>, RPCError<ClusterTypeConfig>> {
    if rpc.entries.is_empty() && channel == ChannelKind::Heartbeat {
        let reply = batcher.append(target, group_id, rpc).await.map_err(|e| {
            RPCError::Unreachable(Unreachable::new(&AnyError::error(e.to_string())))
        })?;
        return Ok(AppendResult::from(reply));
    }
    let resp = pool
        .call(
            target,
            channel,
            &RpcRequest::AppendEntries { group_id, rpc },
        )
        .await
        .map_err(|e| RPCError::Unreachable(Unreachable::new(&AnyError::error(e.to_string()))))?;
    match resp {
        RpcResponse::AppendEntries(Ok(reply)) => Ok(AppendResult::from(reply)),
        RpcResponse::AppendEntries(Err(msg)) | RpcResponse::Err(msg) => Err(RPCError::Unreachable(
            Unreachable::new(&AnyError::error(msg)),
        )),
        _ => Err(RPCError::Unreachable(Unreachable::new(&AnyError::error(
            "unexpected AppendEntries RPC response",
        )))),
    }
}
