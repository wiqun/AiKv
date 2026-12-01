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

    fn persist_sync(&self) -> io::Result<()> {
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
        self.db
            .apply_batch(&batch, true)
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
        self.persist_sync()?;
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
        self.persist_sync()?;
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
