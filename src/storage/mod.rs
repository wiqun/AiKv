//! 业务存储底座: `DataDB` 装配, `StoreView`, `TxOverlay`, `SegmentCache`, 异步 GC 与 `Slot` 快照.

mod batch;
mod data_db;
mod filters;
mod hot_cache;
mod io;
mod segment_cache;
mod slot_snapshot;
mod view;

pub(crate) use batch::{CfKind, EncodedStorageOp, StorageBatch, StorageOp};
pub(crate) use data_db::{DataDB, DataSnapshot, OwnedDataSnapshot};
pub(crate) use hot_cache::CacheInvalidation;
pub(crate) use segment_cache::SegmentCache;
pub(crate) use slot_snapshot::{
    append_slot_range_deletes, export_slot_ranges_staged, install_slot_range_from_ssts,
    scan_live_slot_keys, unload_slot_ranges_ssts,
};
pub(crate) use view::{StoreView, TxOverlay};

#[cfg(test)]
pub(crate) use slot_snapshot::export_slot_range_to_ssts;
#[cfg(test)]
pub(crate) use view::tests::MemStoreView;
