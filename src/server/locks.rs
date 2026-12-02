//! `SlotLock` -> 升序 `KeyLock` 两级无死锁并发写锁管理器 (`LockManager`).

use std::sync::Arc;

use parking_lot::{Mutex as SyncMutex, MutexGuard as SyncMutexGuard};
use tokio::sync::{
    Mutex, OwnedMutexGuard, OwnedRwLockReadGuard, OwnedRwLockWriteGuard, RwLock, RwLockReadGuard,
};

use crate::common::{SLOT_COUNT, key_slot};

#[allow(dead_code)]
enum SlotReadGuards {
    None,
    One(OwnedRwLockReadGuard<()>),
    Many(Vec<OwnedRwLockReadGuard<()>>),
}

#[allow(dead_code)]
enum KeyGuards {
    None,
    One(OwnedMutexGuard<()>),
    Many(Vec<OwnedMutexGuard<()>>),
}

#[allow(dead_code)]
enum SlotWriteGuards {
    None,
    One(OwnedRwLockWriteGuard<()>),
    Many(Vec<OwnedRwLockWriteGuard<()>>),
}

/// 写锁守卫; 字段顺序确保析构时先释放 `KeyLock`, 再释放 `SlotLock`.
pub struct WriteLockGuard {
    _key_guards: KeyGuards,
    _slot_read_guards: SlotReadGuards,
    _slot_write_guards: SlotWriteGuards,
}

/// 同步直通写锁守卫 (不跨 `.await` 持有); 析构先释放 `KeyLock`, 再释放 `SlotLock`.
pub struct SyncWriteLockGuard<'a> {
    _key_guards: SyncKeyGuards<'a>,
    _slot_guards: SyncSlotReadGuards<'a>,
}

#[allow(dead_code)]
enum SyncKeyGuards<'a> {
    One(SyncMutexGuard<'a, ()>),
    Many(Vec<SyncMutexGuard<'a, ()>>),
}

#[allow(dead_code)]
enum SyncSlotReadGuards<'a> {
    One(RwLockReadGuard<'a, ()>),
    Many(Vec<RwLockReadGuard<'a, ()>>),
}

/// 两级固定全序写锁管理器 (`SlotLock` -> 去重升序 `KeyLock`).
pub struct LockManager {
    slot_locks: Vec<Arc<RwLock<()>>>,
    key_locks: Vec<Arc<Mutex<()>>>,
    sync_key_locks: Vec<SyncMutex<()>>,
    stripe_mask: usize,
}

impl LockManager {
    pub fn new(key_lock_buckets: usize) -> Self {
        let stripes = key_lock_buckets.max(64).next_power_of_two();
        let slot_locks = (0..SLOT_COUNT as usize)
            .map(|_| Arc::new(RwLock::new(())))
            .collect();
        let key_locks = (0..stripes).map(|_| Arc::new(Mutex::new(()))).collect();
        let sync_key_locks = (0..stripes).map(|_| SyncMutex::new(())).collect();
        Self {
            slot_locks,
            key_locks,
            sync_key_locks,
            stripe_mask: stripes - 1,
        }
    }

    pub(crate) fn stripe_index(&self, key: &[u8]) -> usize {
        fnv1a_64(key) as usize & self.stripe_mask
    }

    /// 尝试零 `.await` 同步获取单键写锁 (`SlotLock::try_read` + `SyncKeyLock::try_lock`).
    #[inline]
    pub fn try_lock_single_sync(&self, key: &[u8]) -> Option<SyncWriteLockGuard<'_>> {
        let slot_guard = self.slot_locks[key_slot(key) as usize].try_read().ok()?;
        let key_guard = self.sync_key_locks[self.stripe_index(key)].try_lock()?;
        Some(SyncWriteLockGuard {
            _key_guards: SyncKeyGuards::One(key_guard),
            _slot_guards: SyncSlotReadGuards::One(slot_guard),
        })
    }

    /// 尝试零 `.await` 同步获取多键写锁 (`SlotLock::try_read` 全部命中时阻塞等待 `SyncKeyLock`, 遇写型 Lua 互斥返回 `None`).
    pub fn try_lock_keys_write_sync(&self, keys: &[&[u8]]) -> Option<SyncWriteLockGuard<'_>> {
        if let [single] = keys {
            let slot_guard = self.slot_locks[key_slot(single) as usize].try_read().ok()?;
            let key_guard = self.sync_key_locks[self.stripe_index(single)].lock();
            return Some(SyncWriteLockGuard {
                _key_guards: SyncKeyGuards::One(key_guard),
                _slot_guards: SyncSlotReadGuards::One(slot_guard),
            });
        }
        let slots = sorted_unique_slots(keys);
        let mut slot_guards = Vec::with_capacity(slots.len());
        for s in slots {
            slot_guards.push(self.slot_locks[s as usize].try_read().ok()?);
        }
        let stripes = sorted_unique_stripes(keys, self.stripe_mask);
        let mut key_guards = Vec::with_capacity(stripes.len());
        for idx in stripes {
            key_guards.push(self.sync_key_locks[idx].lock());
        }
        Some(SyncWriteLockGuard {
            _key_guards: SyncKeyGuards::Many(key_guards),
            _slot_guards: SyncSlotReadGuards::Many(slot_guards),
        })
    }

    /// 异步等待全部目标 `SlotLock::read` (用于单机直通遇写型 Lua 互斥后的回退).
    pub async fn lock_slot_reads_async(&self, keys: &[&[u8]]) -> Vec<OwnedRwLockReadGuard<()>> {
        let slots = sorted_unique_slots(keys);
        let mut guards = Vec::with_capacity(slots.len());
        for s in slots {
            guards.push(Arc::clone(&self.slot_locks[s as usize]).read_owned().await);
        }
        guards
    }

    /// 在已持有 `SlotLock::read` 的前提下同步获取去重升序 `SyncKeyLock` (不跨 `.await`).
    pub fn lock_sync_keys_only(&self, keys: &[&[u8]]) -> Vec<SyncMutexGuard<'_, ()>> {
        let stripes = sorted_unique_stripes(keys, self.stripe_mask);
        let mut guards = Vec::with_capacity(stripes.len());
        for idx in stripes {
            guards.push(self.sync_key_locks[idx].lock());
        }
        guards
    }

    /// 显式目标键写: 获取去重升序 `SlotLock::read`, 再获取去重升序 `KeyLock`.
    pub async fn lock_keys_write(&self, keys: &[&[u8]]) -> WriteLockGuard {
        if keys.is_empty() {
            return empty_guard();
        }
        if let [single] = keys {
            let slot_guard = Arc::clone(&self.slot_locks[key_slot(single) as usize])
                .read_owned()
                .await;
            let key_guard = Arc::clone(&self.key_locks[self.stripe_index(single)])
                .lock_owned()
                .await;
            return WriteLockGuard {
                _key_guards: KeyGuards::One(key_guard),
                _slot_read_guards: SlotReadGuards::One(slot_guard),
                _slot_write_guards: SlotWriteGuards::None,
            };
        }
        let slots = sorted_unique_slots(keys);
        let mut slot_read_guards = Vec::with_capacity(slots.len());
        for s in slots {
            slot_read_guards.push(Arc::clone(&self.slot_locks[s as usize]).read_owned().await);
        }
        let stripes = sorted_unique_stripes(keys, self.stripe_mask);
        let mut key_guards = Vec::with_capacity(stripes.len());
        for idx in stripes {
            key_guards.push(Arc::clone(&self.key_locks[idx]).lock_owned().await);
        }
        WriteLockGuard {
            _key_guards: KeyGuards::Many(key_guards),
            _slot_read_guards: SlotReadGuards::Many(slot_read_guards),
            _slot_write_guards: SlotWriteGuards::None,
        }
    }

    /// 写型 `Lua` 脚本: 获取去重升序 `SlotLock::write`, 覆盖脚本内动态派生的同槽键.
    pub async fn lock_slots_exclusive(&self, keys: &[&[u8]]) -> WriteLockGuard {
        if keys.is_empty() {
            return empty_guard();
        }
        if let [single] = keys {
            let slot_guard = Arc::clone(&self.slot_locks[key_slot(single) as usize])
                .write_owned()
                .await;
            return WriteLockGuard {
                _key_guards: KeyGuards::None,
                _slot_read_guards: SlotReadGuards::None,
                _slot_write_guards: SlotWriteGuards::One(slot_guard),
            };
        }
        let slots = sorted_unique_slots(keys);
        let mut slot_write_guards = Vec::with_capacity(slots.len());
        for s in slots {
            slot_write_guards.push(Arc::clone(&self.slot_locks[s as usize]).write_owned().await);
        }
        WriteLockGuard {
            _key_guards: KeyGuards::None,
            _slot_read_guards: SlotReadGuards::None,
            _slot_write_guards: SlotWriteGuards::Many(slot_write_guards),
        }
    }
}

fn empty_guard() -> WriteLockGuard {
    WriteLockGuard {
        _key_guards: KeyGuards::None,
        _slot_read_guards: SlotReadGuards::None,
        _slot_write_guards: SlotWriteGuards::None,
    }
}

fn sorted_unique_slots(keys: &[&[u8]]) -> Vec<u16> {
    let mut slots: Vec<u16> = keys.iter().map(|k| key_slot(k)).collect();
    slots.sort_unstable();
    slots.dedup();
    slots
}

fn sorted_unique_stripes(keys: &[&[u8]], mask: usize) -> Vec<usize> {
    let mut stripes: Vec<usize> = keys.iter().map(|k| fnv1a_64(k) as usize & mask).collect();
    stripes.sort_unstable();
    stripes.dedup();
    stripes
}

fn fnv1a_64(data: &[u8]) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for &b in data {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use super::*;

    #[tokio::test]
    async fn ab_ba_multi_key_and_slot_exclusive_no_deadlock() {
        let mgr = Arc::new(LockManager::new(64));
        let counter = Arc::new(AtomicUsize::new(0));
        let mut tasks = Vec::new();
        for tid in 0..8usize {
            let m = Arc::clone(&mgr);
            let c = Arc::clone(&counter);
            tasks.push(tokio::spawn(async move {
                for round in 0..40usize {
                    let g = if (tid + round).is_multiple_of(2) {
                        m.lock_keys_write(&[b"{s}:k1", b"{s}:k2"]).await
                    } else {
                        m.lock_keys_write(&[b"{s}:k2", b"{s}:k1"]).await
                    };
                    let cur = c.load(Ordering::Relaxed);
                    c.store(cur + 1, Ordering::Relaxed);
                    drop(g);
                }
            }));
        }
        let ex = {
            let m = Arc::clone(&mgr);
            tokio::spawn(async move {
                let _g = m.lock_slots_exclusive(&[b"{s}:lua"]).await;
                tokio::time::sleep(Duration::from_millis(5)).await;
            })
        };
        tokio::time::timeout(Duration::from_secs(3), async {
            ex.await.expect("ex");
            for t in tasks {
                t.await.expect("task");
            }
        })
        .await
        .expect("must not deadlock");
        assert_eq!(counter.load(Ordering::Relaxed), 320);
    }
}
