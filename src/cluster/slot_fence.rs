//! 迁槽写门控排空 (`SlotWriteGate`) 与共享 `DataDB` 归属版本围栏 (`SlotOwnerFence`).

use parking_lot::RwLock as SyncRwLock;
use tokio::sync::{RwLock as AsyncRwLock, RwLockReadGuard};

use crate::cluster::route::RouteSnapshot;
use crate::cluster::types::GroupId;
use crate::common::SLOT_COUNT;
use crate::storage::StorageOp;

const WRITE_GATE_STRIPES: usize = 64;

#[derive(Clone, Copy)]
struct SlotFenceEntry {
    owner_group: GroupId,
    version: u64,
}

/// 共享 `DataDB` 场景下的 `Slot` 归属版本围栏, 拦截延迟旧源组日志与乱序旧 SST 安装.
pub(crate) struct SlotOwnerFence {
    entries: SyncRwLock<Vec<SlotFenceEntry>>,
}

impl SlotOwnerFence {
    pub(crate) fn new() -> Self {
        Self {
            entries: SyncRwLock::new(vec![
                SlotFenceEntry {
                    owner_group: 0,
                    version: 0,
                };
                SLOT_COUNT as usize
            ]),
        }
    }

    pub(crate) fn sync_from_route(&self, route: &RouteSnapshot) {
        if route.version == 0 {
            return;
        }
        let mut guard = self.entries.write();
        for (slot, entry) in route.slots.iter().enumerate() {
            if entry.group_id > 0
                && let Some(cur) = guard.get_mut(slot)
                && route.version >= cur.version
            {
                cur.owner_group = entry.group_id;
                cur.version = route.version;
            }
        }
    }

    pub(crate) fn advance_range(
        &self,
        slot_start: u16,
        slot_end: u16,
        owner_group: GroupId,
        version: u64,
    ) {
        let mut guard = self.entries.write();
        let end = slot_end.min(SLOT_COUNT) as usize;
        for cur in guard.iter_mut().take(end).skip(slot_start as usize) {
            if version >= cur.version {
                cur.owner_group = owner_group;
                cur.version = version;
            }
        }
    }

    pub(crate) fn should_apply_op(&self, group_id: GroupId, op: &StorageOp) -> bool {
        let Some(slot) = op.single_slot() else {
            return true;
        };
        let guard = self.entries.read();
        !matches!(
            guard.get(slot as usize),
            Some(cur) if cur.owner_group != 0 && cur.owner_group != group_id
        )
    }

    pub(crate) fn should_install_sst(
        &self,
        group_id: GroupId,
        slot_start: u16,
        slot_end: u16,
        version: u64,
    ) -> bool {
        let guard = self.entries.read();
        let end = slot_end.min(SLOT_COUNT) as usize;
        for cur in guard.iter().take(end).skip(slot_start as usize) {
            if cur.owner_group != 0 && cur.owner_group != group_id && cur.version > version {
                return false;
            }
        }
        true
    }
}

/// 64 条带 `Slot` 写门控: 写提案持条带读锁, 迁槽切主导出前按升序写锁排空在途写入.
pub(crate) struct SlotWriteGate {
    stripes: [AsyncRwLock<()>; WRITE_GATE_STRIPES],
}

impl SlotWriteGate {
    pub(crate) fn new() -> Self {
        Self {
            stripes: std::array::from_fn(|_| AsyncRwLock::new(())),
        }
    }

    pub(crate) async fn enter_writes(&self, slots: &[u16]) -> Vec<RwLockReadGuard<'_, ()>> {
        let mut indices: Vec<usize> = slots
            .iter()
            .map(|&s| (s as usize) % WRITE_GATE_STRIPES)
            .collect();
        indices.sort_unstable();
        indices.dedup();
        let mut guards = Vec::with_capacity(indices.len());
        for idx in indices {
            guards.push(self.stripes[idx].read().await);
        }
        guards
    }

    pub(crate) async fn drain_range(&self, slot_start: u16, slot_end: u16) {
        let mut indices: Vec<usize> = (slot_start..slot_end.min(SLOT_COUNT))
            .map(|s| (s as usize) % WRITE_GATE_STRIPES)
            .collect();
        indices.sort_unstable();
        indices.dedup();
        for idx in indices {
            let _guard = self.stripes[idx].write().await;
        }
    }
}
