//! `MetaRaft` 状态机 (`group_id = 0`): 持久化并原子发布权威 `RouteSnapshot`.

use std::io;
use std::io::Cursor;
use std::sync::Arc;

use futures_util::{Stream, TryStreamExt};
use openraft::storage::{EntryResponder, RaftSnapshotBuilder, RaftStateMachine};
use openraft::{EntryPayload, OptionalSend, Snapshot, SnapshotMeta, StoredMembership};
use serde::{Deserialize, Serialize};

use crate::cluster::migration::SlotOwnerFence;
use crate::cluster::route::{RouteSnapshot, RouteStore, apply_meta_command};
use crate::cluster::types::{
    ClusterLogId, ClusterMembership, ClusterSnapshot, ClusterSnapshotMeta, ClusterTypeConfig,
    RaftPayload, RaftResponse, RaftSnapshotPayload, SnapshotCursor, decode_bin, encode_bin,
};
use crate::common::Result;
use crate::storage::{CfKind, DataDB, StorageBatch, StorageOp, StoreView};

const META_SM_KEY: &[u8] = b"meta:0:state";

#[derive(Serialize, Deserialize)]
struct PersistedMetaState {
    last_applied: Option<ClusterLogId>,
    last_membership: ClusterMembership,
    snapshot: RouteSnapshot,
}

/// `MetaRaft` 状态机, 持久化于 `DataDB` `RaftMetaCF`.
pub(crate) struct MetaStateMachine {
    db: Arc<DataDB>,
    route_store: RouteStore,
    slot_fence: Arc<SlotOwnerFence>,
    last_applied: Option<ClusterLogId>,
    last_membership: ClusterMembership,
    snapshot: RouteSnapshot,
    current_snap: Option<(ClusterSnapshotMeta, Vec<u8>)>,
}

impl MetaStateMachine {
    pub(crate) fn open(
        db: Arc<DataDB>,
        route_store: RouteStore,
        slot_fence: Arc<SlotOwnerFence>,
    ) -> Result<Self> {
        let persisted = match db.get_pinned(CfKind::RaftMeta, META_SM_KEY)? {
            Some(raw) => Some(decode_bin::<PersistedMetaState>(&raw)?),
            None => None,
        };
        let (last_applied, last_membership, snapshot) = match persisted {
            Some(st) => (st.last_applied, st.last_membership, st.snapshot),
            None => (
                None,
                StoredMembership::default(),
                RouteSnapshot::new_empty(),
            ),
        };
        slot_fence.sync_from_route(&snapshot);
        route_store.publish(snapshot.clone());
        Ok(Self {
            db,
            route_store,
            slot_fence,
            last_applied,
            last_membership,
            snapshot,
            current_snap: None,
        })
    }

    async fn persist_state(&self) -> io::Result<()> {
        let state = PersistedMetaState {
            last_applied: self.last_applied,
            last_membership: self.last_membership.clone(),
            snapshot: self.snapshot.clone(),
        };
        let raw = encode_bin(&state).map_err(|e| io::Error::other(e.to_string()))?;
        let mut batch = StorageBatch::new();
        batch.push(StorageOp::Put {
            cf: CfKind::RaftMeta,
            key: META_SM_KEY.to_vec(),
            value: raw,
        });
        let db = Arc::clone(&self.db);
        tokio::task::spawn_blocking(move || db.apply_batch(&batch, true))
            .await
            .map_err(|e| io::Error::other(e.to_string()))?
            .map_err(|e| io::Error::other(e.to_string()))
    }
}

impl RaftSnapshotBuilder<ClusterTypeConfig> for MetaStateMachine {
    type SnapshotData = SnapshotCursor;

    async fn build_snapshot(&mut self) -> std::result::Result<ClusterSnapshot, io::Error> {
        let snap_bytes = encode_bin(&self.snapshot).map_err(|e| io::Error::other(e.to_string()))?;
        let payload = encode_bin(&RaftSnapshotPayload::Meta(snap_bytes))
            .map_err(|e| io::Error::other(e.to_string()))?;
        let meta = SnapshotMeta {
            last_log_id: self.last_applied,
            last_membership: self.last_membership.clone(),
        };
        self.current_snap = Some((meta.clone(), payload.clone()));
        Ok(Snapshot {
            meta,
            snapshot: Cursor::new(payload),
        })
    }
}

impl RaftStateMachine<ClusterTypeConfig> for MetaStateMachine {
    type SnapshotData = SnapshotCursor;
    type SnapshotBuilder = Self;

    async fn applied_state(
        &mut self,
    ) -> std::result::Result<(Option<ClusterLogId>, ClusterMembership), io::Error> {
        Ok((self.last_applied, self.last_membership.clone()))
    }

    async fn apply<Strm>(&mut self, mut entries: Strm) -> std::result::Result<(), io::Error>
    where
        Strm: Stream<Item = std::result::Result<EntryResponder<ClusterTypeConfig>, io::Error>>
            + Unpin
            + OptionalSend,
    {
        let mut responders = Vec::new();
        while let Some((entry, responder)) = entries.try_next().await? {
            self.last_applied = Some(entry.log_id);
            match entry.payload {
                EntryPayload::Blank => {}
                EntryPayload::Normal(RaftPayload::Meta(cmd)) => {
                    apply_meta_command(&mut self.snapshot, &cmd);
                }
                EntryPayload::Normal(
                    RaftPayload::DataBatch(_)
                    | RaftPayload::InstallSlotRange { .. }
                    | RaftPayload::PurgeMigratedSlot { .. },
                ) => {}
                EntryPayload::Membership(mem) => {
                    self.last_membership = StoredMembership::new(Some(entry.log_id), mem);
                }
            }
            if let Some(r) = responder {
                responders.push((r, RaftResponse::TopologyVersion(self.snapshot.version)));
            }
        }
        self.persist_state().await?;
        self.slot_fence.sync_from_route(&self.snapshot);
        self.route_store.publish(self.snapshot.clone());
        for (r, resp) in responders {
            r.send(resp);
        }
        Ok(())
    }

    async fn get_snapshot_builder(&mut self) -> Self::SnapshotBuilder {
        Self {
            db: Arc::clone(&self.db),
            route_store: self.route_store.clone(),
            slot_fence: Arc::clone(&self.slot_fence),
            last_applied: self.last_applied,
            last_membership: self.last_membership.clone(),
            snapshot: self.snapshot.clone(),
            current_snap: self.current_snap.clone(),
        }
    }

    async fn install_snapshot(
        &mut self,
        meta: &ClusterSnapshotMeta,
        snapshot: SnapshotCursor,
    ) -> std::result::Result<(), io::Error> {
        let bytes = snapshot.into_inner();
        let payload: RaftSnapshotPayload =
            decode_bin(&bytes).map_err(|e| io::Error::other(e.to_string()))?;
        let RaftSnapshotPayload::Meta(route_raw) = payload else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "expected Meta snapshot payload",
            ));
        };
        let route: RouteSnapshot =
            decode_bin(&route_raw).map_err(|e| io::Error::other(e.to_string()))?;
        self.last_applied = meta.last_log_id;
        self.last_membership = meta.last_membership.clone();
        self.snapshot = route;
        self.current_snap = Some((meta.clone(), bytes));
        self.persist_state().await?;
        self.slot_fence.sync_from_route(&self.snapshot);
        self.route_store.publish(self.snapshot.clone());
        Ok(())
    }

    async fn get_current_snapshot(
        &mut self,
    ) -> std::result::Result<Option<ClusterSnapshot>, io::Error> {
        if let Some((m, b)) = &self.current_snap {
            return Ok(Some(Snapshot {
                meta: m.clone(),
                snapshot: Cursor::new(b.clone()),
            }));
        }
        if self.last_applied.is_some() {
            return self.build_snapshot().await.map(Some);
        }
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::pin::pin;
    use std::time::Duration;

    use openraft::Entry;
    use openraft::vote::RaftLeaderId;
    use tempfile::tempdir;

    use super::*;
    use crate::cluster::route::MetaCommand;
    use crate::cluster::types::{ClusterLeaderId, NodeEndpoint};
    use crate::common::StorageConfig;

    #[test]
    fn meta_sm_apply_and_install_snapshot_offload_to_blocking_pool() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .max_blocking_threads(1)
            .build()
            .expect("build runtime");
        rt.block_on(async {
            let dir = tempdir().expect("tmp");
            let db = Arc::new(DataDB::open(dir.path(), &StorageConfig::default()).expect("open"));
            let route_store = RouteStore::new(RouteSnapshot::new_empty());
            let fence = Arc::new(SlotOwnerFence::new());
            let mut sm =
                MetaStateMachine::open(Arc::clone(&db), route_store.clone(), Arc::clone(&fence))
                    .expect("open sm");

            let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
            let (release_tx, release_rx) = std::sync::mpsc::channel();
            let blocker = tokio::task::spawn_blocking(move || {
                let _ = entered_tx.send(());
                let _ = release_rx.recv();
            });
            entered_rx.await.expect("blocker entered");

            let mut nodes = BTreeMap::new();
            nodes.insert(
                1,
                NodeEndpoint {
                    node_id: 1,
                    client_addr: "127.0.0.1:7001".into(),
                    raft_addr: "127.0.0.1:17001".into(),
                },
            );
            let route = RouteSnapshot::new_uniform(nodes, 2);
            let entry = Entry {
                log_id: ClusterLogId::new(ClusterLeaderId::new(1, 1), 1),
                payload: EntryPayload::Normal(RaftPayload::Meta(MetaCommand::InitTopology(
                    route.clone(),
                ))),
            };

            let res = {
                let mut fut = pin!(sm.apply(futures_util::stream::iter(vec![Ok((entry, None))])));
                tokio::time::timeout(Duration::from_millis(50), &mut fut).await
            };
            assert!(
                res.is_err(),
                "apply must wait on spawn_blocking when blocking pool is saturated"
            );
            let _ = release_tx.send(());
            blocker.await.expect("blocker join");

            // 重新创建未饱和池后的第二次验证与持久化检查
            let entry2 = Entry {
                log_id: ClusterLogId::new(ClusterLeaderId::new(1, 1), 2),
                payload: EntryPayload::Normal(RaftPayload::Meta(MetaCommand::InitTopology(
                    route.clone(),
                ))),
            };
            sm.apply(futures_util::stream::iter(vec![Ok((entry2, None))]))
                .await
                .expect("apply after release");
            assert!(route_store.load().version >= 1);

            let reopened = MetaStateMachine::open(
                Arc::clone(&db),
                RouteStore::new(RouteSnapshot::new_empty()),
                Arc::clone(&fence),
            )
            .expect("reopen sm");
            assert!(reopened.snapshot.version >= 1);

            // 验证 install_snapshot 同样卸载至 blocking 池
            let (entered_tx2, entered_rx2) = tokio::sync::oneshot::channel();
            let (release_tx2, release_rx2) = std::sync::mpsc::channel();
            let blocker2 = tokio::task::spawn_blocking(move || {
                let _ = entered_tx2.send(());
                let _ = release_rx2.recv();
            });
            entered_rx2.await.expect("blocker2 entered");

            let snap_payload = encode_bin(&RaftSnapshotPayload::Meta(
                encode_bin(&route).expect("enc route"),
            ))
            .expect("enc snap");
            let meta = SnapshotMeta {
                last_log_id: Some(ClusterLogId::new(ClusterLeaderId::new(1, 1), 3)),
                last_membership: ClusterMembership::default(),
            };
            let res2 = {
                let mut fut2 = pin!(sm.install_snapshot(&meta, Cursor::new(snap_payload.clone())));
                tokio::time::timeout(Duration::from_millis(50), &mut fut2).await
            };
            assert!(
                res2.is_err(),
                "install_snapshot must wait on spawn_blocking when blocking pool is saturated"
            );
            let _ = release_tx2.send(());
            blocker2.await.expect("blocker2 join");

            sm.install_snapshot(&meta, Cursor::new(snap_payload))
                .await
                .expect("install after release");
            let reopened2 =
                MetaStateMachine::open(db, RouteStore::new(RouteSnapshot::new_empty()), fence)
                    .expect("reopen2");
            assert_eq!(reopened2.last_applied, meta.last_log_id);
        });
    }
}
