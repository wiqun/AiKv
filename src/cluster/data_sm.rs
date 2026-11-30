//! `DataGroup` 状态机 (`group_id = 1..=N`): 跨列族原子 `apply()` 与安全在线 SST `Snapshot`.

use std::io::{self, Cursor};
use std::path::PathBuf;
use std::sync::Arc;

use futures_util::{Stream, TryStreamExt};
use openraft::storage::{EntryResponder, RaftSnapshotBuilder, RaftStateMachine};
use openraft::{EntryPayload, OptionalSend, Snapshot, SnapshotMeta, StoredMembership};
use serde::{Deserialize, Serialize};

use crate::cluster::meta_sm::MetaStateMachine;
use crate::cluster::route::RouteStore;
use crate::cluster::types::{
    ClusterLogId, ClusterMembership, ClusterSnapshot, ClusterSnapshotMeta, ClusterTypeConfig,
    GroupId, RaftPayload, RaftResponse, RaftSnapshotPayload, SlotRangeSstBytes, SnapshotCursor,
    decode_bin, encode_bin,
};
use crate::common::Result;
use crate::storage::{
    CfKind, DataDB, StorageBatch, StorageOp, StoreView, export_slot_range_to_ssts,
    install_slot_range_from_ssts,
};

#[derive(Serialize, Deserialize)]
struct PersistedDataMeta {
    last_applied: Option<ClusterLogId>,
    last_membership: ClusterMembership,
}

fn data_meta_key(group_id: GroupId) -> Vec<u8> {
    format!("data:{group_id}:meta").into_bytes()
}

/// `DataGroup` 状态机: 合并 `StorageBatch` 与 `RaftMetaCF` 单次原子提交, 复用安全 SST 快照管线.
pub(crate) struct DataStateMachine {
    group_id: GroupId,
    db: Arc<DataDB>,
    route_store: RouteStore,
    snap_dir: PathBuf,
    last_applied: Option<ClusterLogId>,
    last_membership: ClusterMembership,
    current_snap: Option<(ClusterSnapshotMeta, Vec<u8>)>,
}

impl DataStateMachine {
    pub(crate) fn open(
        group_id: GroupId,
        db: Arc<DataDB>,
        route_store: RouteStore,
        snap_dir: PathBuf,
    ) -> Result<Self> {
        let persisted = match db.get_pinned(CfKind::RaftMeta, &data_meta_key(group_id))? {
            Some(raw) => Some(decode_bin::<PersistedDataMeta>(&raw)?),
            None => None,
        };
        let (last_applied, last_membership) = match persisted {
            Some(st) => (st.last_applied, st.last_membership),
            None => (None, StoredMembership::default()),
        };
        Ok(Self {
            group_id,
            db,
            route_store,
            snap_dir,
            last_applied,
            last_membership,
            current_snap: None,
        })
    }
}

impl RaftSnapshotBuilder<ClusterTypeConfig> for DataStateMachine {
    type SnapshotData = SnapshotCursor;

    async fn build_snapshot(&mut self) -> std::result::Result<ClusterSnapshot, io::Error> {
        let route = self.route_store.load();
        if route.version == 0 {
            return Err(io::Error::other("route snapshot not initialized"));
        }
        let ranges = route.group_slot_ranges(self.group_id);
        let db = Arc::clone(&self.db);
        let dir = self.snap_dir.join(format!(
            "g{}-build-{}",
            self.group_id,
            self.last_applied.map_or(0, |id| id.index())
        ));
        let payload = tokio::task::spawn_blocking(move || build_sst_payload(&db, &ranges, &dir))
            .await
            .map_err(io_err)??;
        let bytes = encode_bin(&payload).map_err(io_err)?;
        let meta = SnapshotMeta {
            last_log_id: self.last_applied,
            last_membership: self.last_membership.clone(),
        };
        self.current_snap = Some((meta.clone(), bytes.clone()));
        Ok(Snapshot {
            meta,
            snapshot: Cursor::new(bytes),
        })
    }
}

impl RaftStateMachine<ClusterTypeConfig> for DataStateMachine {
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
        let mut combined = StorageBatch::new();
        let mut responders = Vec::new();
        while let Some((entry, responder)) = entries.try_next().await? {
            self.last_applied = Some(entry.log_id);
            match entry.payload {
                EntryPayload::Blank => {}
                EntryPayload::Normal(RaftPayload::DataBatch(raw)) => {
                    let sub = StorageBatch::decode(&raw).map_err(io_err)?;
                    for op in sub.ops() {
                        combined.push(op.clone());
                    }
                }
                EntryPayload::Normal(RaftPayload::Meta(_)) => {}
                EntryPayload::Membership(mem) => {
                    self.last_membership = StoredMembership::new(Some(entry.log_id), mem);
                }
            }
            if let Some(r) = responder {
                responders.push(r);
            }
        }
        let meta_val = encode_bin(&PersistedDataMeta {
            last_applied: self.last_applied,
            last_membership: self.last_membership.clone(),
        })
        .map_err(io_err)?;
        combined.push(StorageOp::Put {
            cf: CfKind::RaftMeta,
            key: data_meta_key(self.group_id),
            value: meta_val,
        });
        let db = Arc::clone(&self.db);
        tokio::task::spawn_blocking(move || db.apply_batch(&combined, false))
            .await
            .map_err(io_err)?
            .map_err(io_err)?;
        for r in responders {
            r.send(RaftResponse::Ok);
        }
        Ok(())
    }

    async fn get_snapshot_builder(&mut self) -> Self::SnapshotBuilder {
        Self {
            group_id: self.group_id,
            db: Arc::clone(&self.db),
            route_store: self.route_store.clone(),
            snap_dir: self.snap_dir.clone(),
            last_applied: self.last_applied,
            last_membership: self.last_membership.clone(),
            current_snap: self.current_snap.clone(),
        }
    }

    async fn install_snapshot(
        &mut self,
        meta: &ClusterSnapshotMeta,
        snapshot: SnapshotCursor,
    ) -> std::result::Result<(), io::Error> {
        let bytes = snapshot.into_inner();
        let payload: RaftSnapshotPayload = decode_bin(&bytes).map_err(io_err)?;
        let RaftSnapshotPayload::DataSst(ranges) = payload else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "expected DataSst snapshot payload",
            ));
        };
        let db = Arc::clone(&self.db);
        let dir = self.snap_dir.join(format!("g{}-install", self.group_id));
        let meta_val = encode_bin(&PersistedDataMeta {
            last_applied: meta.last_log_id,
            last_membership: meta.last_membership.clone(),
        })
        .map_err(io_err)?;
        let meta_key = data_meta_key(self.group_id);
        tokio::task::spawn_blocking(move || {
            install_sst_payload(&db, &ranges, &dir, meta_key, meta_val)
        })
        .await
        .map_err(io_err)??;

        self.last_applied = meta.last_log_id;
        self.last_membership = meta.last_membership.clone();
        self.current_snap = Some((meta.clone(), bytes));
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
        if self.last_applied.is_some() && self.route_store.load().version > 0 {
            return self.build_snapshot().await.map(Some);
        }
        Ok(None)
    }
}

fn build_sst_payload(
    db: &DataDB,
    ranges: &[(u16, u16)],
    dir: &std::path::Path,
) -> io::Result<RaftSnapshotPayload> {
    let mut out = Vec::with_capacity(ranges.len());
    for &(slot_start, slot_end) in ranges {
        let sub_dir = dir.join(format!("{slot_start}_{slot_end}"));
        let exported =
            export_slot_range_to_ssts(db, slot_start, slot_end, &sub_dir).map_err(io_err)?;
        let meta_sst = match exported.meta_sst {
            Some(p) => Some(std::fs::read(p)?),
            None => None,
        };
        let subkey_sst = match exported.subkey_sst {
            Some(p) => Some(std::fs::read(p)?),
            None => None,
        };
        out.push(SlotRangeSstBytes {
            slot_start,
            slot_end,
            meta_sst,
            subkey_sst,
        });
    }
    let _ = std::fs::remove_dir_all(dir);
    Ok(RaftSnapshotPayload::DataSst(out))
}

fn install_sst_payload(
    db: &DataDB,
    ranges: &[SlotRangeSstBytes],
    dir: &std::path::Path,
    meta_key: Vec<u8>,
    meta_val: Vec<u8>,
) -> io::Result<()> {
    let _ = std::fs::remove_dir_all(dir);
    std::fs::create_dir_all(dir)?;
    for r in ranges {
        let sub_dir = dir.join(format!("{}_{}", r.slot_start, r.slot_end));
        std::fs::create_dir_all(&sub_dir)?;
        let meta_path = match &r.meta_sst {
            Some(bytes) => {
                let p = sub_dir.join("meta.sst");
                std::fs::write(&p, bytes)?;
                Some(p)
            }
            None => None,
        };
        let subkey_path = match &r.subkey_sst {
            Some(bytes) => {
                let p = sub_dir.join("subkey.sst");
                std::fs::write(&p, bytes)?;
                Some(p)
            }
            None => None,
        };
        install_slot_range_from_ssts(
            db,
            r.slot_start,
            r.slot_end,
            meta_path.as_deref(),
            subkey_path.as_deref(),
        )
        .map_err(io_err)?;
    }
    let _ = std::fs::remove_dir_all(dir);
    let mut batch = StorageBatch::new();
    batch.push(StorageOp::Put {
        cf: CfKind::RaftMeta,
        key: meta_key,
        value: meta_val,
    });
    db.apply_batch(&batch, true).map_err(io_err)
}

/// 统一 `MetaRaft` 与 `DataGroup` 状态机包装枚举, 供 `ClusterRaft` 共享使用.
pub(crate) enum GroupStateMachine {
    Meta(MetaStateMachine),
    Data(DataStateMachine),
}

impl RaftSnapshotBuilder<ClusterTypeConfig> for GroupStateMachine {
    type SnapshotData = SnapshotCursor;

    async fn build_snapshot(&mut self) -> std::result::Result<ClusterSnapshot, io::Error> {
        match self {
            Self::Meta(m) => m.build_snapshot().await,
            Self::Data(d) => d.build_snapshot().await,
        }
    }
}

impl RaftStateMachine<ClusterTypeConfig> for GroupStateMachine {
    type SnapshotData = SnapshotCursor;
    type SnapshotBuilder = Self;

    async fn applied_state(
        &mut self,
    ) -> std::result::Result<(Option<ClusterLogId>, ClusterMembership), io::Error> {
        match self {
            Self::Meta(m) => m.applied_state().await,
            Self::Data(d) => d.applied_state().await,
        }
    }

    async fn apply<Strm>(&mut self, entries: Strm) -> std::result::Result<(), io::Error>
    where
        Strm: Stream<Item = std::result::Result<EntryResponder<ClusterTypeConfig>, io::Error>>
            + Unpin
            + OptionalSend,
    {
        match self {
            Self::Meta(m) => m.apply(entries).await,
            Self::Data(d) => d.apply(entries).await,
        }
    }

    async fn get_snapshot_builder(&mut self) -> Self::SnapshotBuilder {
        match self {
            Self::Meta(m) => Self::Meta(m.get_snapshot_builder().await),
            Self::Data(d) => Self::Data(d.get_snapshot_builder().await),
        }
    }

    async fn install_snapshot(
        &mut self,
        meta: &ClusterSnapshotMeta,
        snapshot: SnapshotCursor,
    ) -> std::result::Result<(), io::Error> {
        match self {
            Self::Meta(m) => m.install_snapshot(meta, snapshot).await,
            Self::Data(d) => d.install_snapshot(meta, snapshot).await,
        }
    }

    async fn get_current_snapshot(
        &mut self,
    ) -> std::result::Result<Option<ClusterSnapshot>, io::Error> {
        match self {
            Self::Meta(m) => m.get_current_snapshot().await,
            Self::Data(d) => d.get_current_snapshot().await,
        }
    }
}

fn io_err(err: impl std::fmt::Display) -> io::Error {
    io::Error::other(err.to_string())
}
