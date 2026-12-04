//! 集群控制面上下文与元数据提案深模块 (`ClusterControl`).
//!
//! 统一封装 `(node_id, registry, route_store, rpc_pool)` 4 元控制面依赖,
//! 收口 `MetaRaft` 提案与转发, 重试, 事件驱动版本等待以及实时 Leader 解析.

use std::sync::Arc;
use std::time::Duration;

use openraft::async_runtime::watch::WatchReceiver;
use openraft::error::{ClientWriteError, ForwardReason, RaftError};

use crate::cluster::group_registry::GroupRegistry;
use crate::cluster::route::{MetaCommand, RouteSnapshot, RouteStore};
use crate::cluster::rpc::{ChannelKind, RpcClientPool, RpcRequest, RpcResponse};
use crate::cluster::types::{GroupId, META_GROUP_ID, NodeId, RaftPayload, RaftResponse};
use crate::common::{Error, Result};

struct ControlInner {
    node_id: NodeId,
    registry: Arc<GroupRegistry>,
    route_store: RouteStore,
    rpc_pool: Arc<RpcClientPool>,
}

/// 轻量可克隆的集群控制面句柄: 收口 `MetaRaft` 提案, 版本同步与实时 Leader 解析.
#[derive(Clone)]
pub(crate) struct ClusterControl {
    inner: Arc<ControlInner>,
}

impl ClusterControl {
    pub(crate) fn new(
        node_id: NodeId,
        registry: Arc<GroupRegistry>,
        route_store: RouteStore,
        rpc_pool: Arc<RpcClientPool>,
    ) -> Self {
        Self {
            inner: Arc::new(ControlInner {
                node_id,
                registry,
                route_store,
                rpc_pool,
            }),
        }
    }

    #[inline]
    pub(crate) fn node_id(&self) -> NodeId {
        self.inner.node_id
    }

    #[inline]
    pub(crate) fn registry(&self) -> &Arc<GroupRegistry> {
        &self.inner.registry
    }

    #[inline]
    pub(crate) fn route_store(&self) -> &RouteStore {
        &self.inner.route_store
    }

    #[inline]
    pub(crate) fn rpc_pool(&self) -> &Arc<RpcClientPool> {
        &self.inner.rpc_pool
    }

    /// 单次向 `MetaRaft` 提交元数据命令, 若本节点非 Leader 则透明转发至已知 Leader.
    pub(crate) async fn propose_meta(&self, cmd: MetaCommand) -> Result<u64> {
        let meta_raft = self
            .inner
            .registry
            .get(META_GROUP_ID)
            .ok_or_else(|| Error::Cluster("MetaRaft missing".into()))?;
        match meta_raft.client_write(RaftPayload::Meta(cmd.clone())).await {
            Ok(res) => match res.data {
                RaftResponse::TopologyVersion(v) => Ok(v),
                RaftResponse::Ok => Ok(self.inner.route_store.load().version),
            },
            Err(RaftError::APIError(ClientWriteError::ForwardToLeader(fwd))) => {
                if fwd.reason != ForwardReason::NotLeader {
                    return Err(Error::TryAgain(
                        "MetaRaft leadership transfer in progress".into(),
                    ));
                }
                let Some(leader_id) = fwd.leader_id.filter(|&id| id != self.inner.node_id) else {
                    return Err(Error::TryAgain(
                        "MetaRaft leader election in progress".into(),
                    ));
                };
                match self
                    .inner
                    .rpc_pool
                    .call(
                        leader_id,
                        ChannelKind::Replication,
                        &RpcRequest::ProposeMeta(cmd),
                    )
                    .await?
                {
                    RpcResponse::ProposeMeta(Ok(v)) => Ok(v),
                    RpcResponse::ProposeMeta(Err(msg)) => Err(Error::Cluster(msg)),
                    RpcResponse::Err(msg) => Err(Error::Cluster(msg)),
                    _ => Err(Error::Cluster("unexpected ProposeMeta RPC response".into())),
                }
            }
            Err(err) => Err(Error::Cluster(err.to_string())),
        }
    }

    /// 带有限重试的 `MetaRaft` 提案 (最多 10 次 × 50ms, 吸收选主或转发瞬态错误).
    pub(crate) async fn propose_meta_retry(&self, cmd: MetaCommand) -> Result<u64> {
        let mut last_err = Error::Cluster("propose_meta retry exhausted".into());
        for _ in 0..10 {
            match self.propose_meta(cmd.clone()).await {
                Ok(v) => return Ok(v),
                Err(Error::TryAgain(msg)) => last_err = Error::TryAgain(msg),
                Err(Error::Cluster(msg)) if msg.contains("forward") || msg.contains("leader") => {
                    last_err = Error::Cluster(msg);
                }
                Err(err) => return Err(err),
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        Err(last_err)
    }

    /// 事件驱动等待本地 `RouteSnapshot` 推进至 `target_ver`.
    pub(crate) async fn wait_route_version(
        &self,
        target_ver: u64,
        timeout: Duration,
    ) -> Result<()> {
        self.inner
            .route_store
            .wait_version(target_ver, timeout)
            .await
    }

    /// 查询本地是否承载指定共识组及其当前实时 Leader (`None` = 未承载该组).
    pub(crate) fn group_live_leader(&self, group_id: GroupId) -> Option<Option<NodeId>> {
        let raft = self.inner.registry.get(group_id)?;
        Some(raft.metrics().borrow_watched().current_leader)
    }

    /// 优先采用本地承载组的实时已提交 Leader (`Some(None)` 选主中不回退过期快照),
    /// 仅当本节点未承载该组时回退 `RouteSnapshot`.
    pub(crate) fn resolve_group_leader(
        &self,
        snap: &RouteSnapshot,
        group_id: GroupId,
    ) -> Option<NodeId> {
        match self.group_live_leader(group_id) {
            Some(live) => live,
            None => snap.groups.get(&group_id).and_then(|g| g.leader),
        }
    }

    /// 获取指定共识组当前有效 Leader, 若未知则返回 `Error::TryAgain`.
    pub(crate) fn require_group_leader(&self, group_id: GroupId) -> Result<NodeId> {
        let snap = self.inner.route_store.load();
        self.resolve_group_leader(&snap, group_id)
            .ok_or_else(|| Error::TryAgain(format!("group {group_id} has no leader")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn route_store_wait_version_wakes_on_publish_and_times_out() {
        let store = RouteStore::new(RouteSnapshot::new_empty());
        store
            .wait_version(0, Duration::from_millis(50))
            .await
            .expect("ver 0 immediate");

        let s2 = store.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(15)).await;
            let mut next = RouteSnapshot::new_empty();
            next.version = 3;
            s2.publish(next);
        });
        store
            .wait_version(3, Duration::from_secs(1))
            .await
            .expect("woken by publish");

        let err = store
            .wait_version(99, Duration::from_millis(20))
            .await
            .unwrap_err();
        assert!(matches!(err, Error::TryAgain(_)));
    }
}
