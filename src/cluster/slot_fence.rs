//! 迁槽写门控排空 (`SlotWriteGate`) 与无锁 `Slot` 归属版本围栏 (`SlotOwnerFence`).

use std::sync::atomic::{AtomicU64, Ordering};

use parking_lot::RwLock as SyncRwLock;
use tokio::sync::{RwLock as AsyncRwLock, RwLockReadGuard};

use crate::cluster::route::RouteSnapshot;
use crate::cluster::types::GroupId;
use crate::common::SLOT_COUNT;
#[cfg(test)]
use crate::storage::StorageOp;

const WRITE_GATE_STRIPES: usize = 64;

#[derive(Clone, Copy)]
struct SlotFenceEntry {
    owner_group: GroupId,
    version: u64,
}

/// 共享 `DataDB` 场景下的 `Slot` 归属版本围栏, 热路径经原子数组无锁判权, 拦截延迟旧源组日志与乱序旧 SST 安装.
pub(crate) struct SlotOwnerFence {
    entries: SyncRwLock<Vec<SlotFenceEntry>>,
    owner_groups: Box<[AtomicU64]>,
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
            owner_groups: (0..SLOT_COUNT as usize)
                .map(|_| AtomicU64::new(0))
                .collect(),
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
                self.owner_groups[slot].store(entry.group_id, Ordering::Release);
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
        let start = slot_start as usize;
        let end = slot_end.min(SLOT_COUNT) as usize;
        for (slot, cur) in guard.iter_mut().enumerate().take(end).skip(start) {
            if version >= cur.version {
                cur.owner_group = owner_group;
                cur.version = version;
                if let Some(cell) = self.owner_groups.get(slot) {
                    cell.store(owner_group, Ordering::Release);
                }
            }
        }
    }

    #[inline]
    pub(crate) fn should_apply_slot(&self, group_id: GroupId, slot: Option<u16>) -> bool {
        let Some(s) = slot else {
            return true;
        };
        let Some(cell) = self.owner_groups.get(s as usize) else {
            return true;
        };
        let owner = cell.load(Ordering::Acquire);
        owner == 0 || owner == group_id
    }

    #[cfg(test)]
    pub(crate) fn should_apply_op(&self, group_id: GroupId, op: &StorageOp) -> bool {
        self.should_apply_slot(group_id, op.single_slot())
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

/// 槽位写门控持锁守卫: 单条带零堆分配快速路径, 多条带按位掩码升序持锁.
#[allow(dead_code)]
pub(crate) enum SlotGateGuard<'a> {
    Empty,
    One(RwLockReadGuard<'a, ()>),
    Many(Vec<RwLockReadGuard<'a, ()>>),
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

    pub(crate) async fn enter_writes(&self, slots: &[u16]) -> SlotGateGuard<'_> {
        let mut mask = 0u64;
        for &s in slots {
            mask |= 1u64 << ((s as usize) % WRITE_GATE_STRIPES);
        }
        let count = mask.count_ones() as usize;
        if count == 0 {
            return SlotGateGuard::Empty;
        }
        if count == 1 {
            let idx = mask.trailing_zeros() as usize;
            let stripe = &self.stripes[idx];
            return match stripe.try_read() {
                Ok(guard) => SlotGateGuard::One(guard),
                Err(_) => SlotGateGuard::One(stripe.read().await),
            };
        }
        let mut guards = Vec::with_capacity(count);
        while mask != 0 {
            let idx = mask.trailing_zeros() as usize;
            guards.push(self.stripes[idx].read().await);
            mask &= mask - 1;
        }
        SlotGateGuard::Many(guards)
    }

    pub(crate) async fn drain_range(&self, slot_start: u16, slot_end: u16) {
        let mut mask = 0u64;
        for s in slot_start..slot_end.min(SLOT_COUNT) {
            mask |= 1u64 << ((s as usize) % WRITE_GATE_STRIPES);
        }
        while mask != 0 {
            let idx = mask.trailing_zeros() as usize;
            let _guard = self.stripes[idx].write().await;
            mask &= mask - 1;
        }
    }
}
