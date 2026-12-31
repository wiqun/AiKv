//! 语义层有界分片热点缓存 (`HotKeyCache`): 点查原始字节读穿透 + 提交后按分片代际精确失效.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, AtomicUsize, Ordering};

use bytes::Bytes;
use parking_lot::RwLock;
use rustc_hash::{FxHashMap, FxHasher};

use crate::storage::batch::CfKind;

const SHARDS_PER_CF: usize = 32;
const CACHE_CFS: usize = 2;
const FREQ_WIDTH: usize = 256;
const FREQ_AGE_THRESHOLD: u64 = FREQ_WIDTH as u64 * 16;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct HotCacheStats {
    pub enabled: bool,
    pub bytes: usize,
    pub entries: usize,
    pub hits: u64,
    pub misses: u64,
    pub insertions: u64,
    pub evictions: u64,
    pub invalidations: u64,
    pub skipped_large: u64,
    pub skipped_epoch: u64,
    pub skipped_admission: u64,
}

#[derive(Debug, Clone)]
pub(crate) enum CacheInvalidation {
    ClearCf(CfKind),
    Key(CfKind, Bytes),
    UpdateIfPresent(CfKind, Bytes, Bytes),
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct HotCacheToken {
    index: usize,
    epoch: u64,
    freq: u8,
    hash: u64,
}

pub(crate) enum HotCacheLookup {
    Hit(Bytes),
    Miss(HotCacheToken),
}

struct Entry {
    id: u64,
    value: Bytes,
    referred: AtomicBool,
    size: usize,
    hash: u64,
}

#[derive(Default)]
struct ShardState {
    map: FxHashMap<Bytes, Entry>,
    order: VecDeque<(u64, Bytes)>,
    bytes: usize,
    next_id: u64,
}

#[derive(Default)]
struct ShardCounters {
    hits: AtomicU64,
    misses: AtomicU64,
    insertions: AtomicU64,
    evictions: AtomicU64,
    invalidations: AtomicU64,
    skipped_epoch: AtomicU64,
    skipped_admission: AtomicU64,
}

struct FreqSketch {
    counters: Box<[AtomicU8]>,
    total: AtomicU64,
}

impl FreqSketch {
    fn new() -> Self {
        let counters = (0..FREQ_WIDTH)
            .map(|_| AtomicU8::new(0))
            .collect::<Vec<_>>()
            .into_boxed_slice();
        Self {
            counters,
            total: AtomicU64::new(0),
        }
    }

    fn indices(hash: u64) -> (usize, usize) {
        let mask = FREQ_WIDTH - 1;
        let i1 = (hash as usize) & mask;
        let mut i2 = ((hash.rotate_left(32) ^ (hash >> 17)) as usize) & mask;
        if i2 == i1 {
            i2 = (i2 + 1) & mask;
        }
        (i1, i2)
    }

    fn increment(&self, hash: u64) -> u8 {
        let (i1, i2) = Self::indices(hash);
        let c1 = increment_saturating(&self.counters[i1]);
        let c2 = increment_saturating(&self.counters[i2]);
        self.total.fetch_add(1, Ordering::Relaxed);
        c1.min(c2)
    }

    fn estimate(&self, hash: u64) -> u8 {
        let (i1, i2) = Self::indices(hash);
        self.counters[i1]
            .load(Ordering::Relaxed)
            .min(self.counters[i2].load(Ordering::Relaxed))
    }

    fn maybe_age(&self) {
        if self.total.load(Ordering::Relaxed) >= FREQ_AGE_THRESHOLD {
            for counter in &self.counters {
                let value = counter.load(Ordering::Relaxed);
                counter.store(value >> 1, Ordering::Relaxed);
            }
            self.total.store(0, Ordering::Relaxed);
        }
    }
}

fn increment_saturating(counter: &AtomicU8) -> u8 {
    let mut current = counter.load(Ordering::Relaxed);
    while current < u8::MAX {
        match counter.compare_exchange_weak(
            current,
            current + 1,
            Ordering::Relaxed,
            Ordering::Relaxed,
        ) {
            Ok(_) => return current + 1,
            Err(actual) => current = actual,
        }
    }
    current
}

#[repr(align(64))]
struct Shard {
    state: RwLock<ShardState>,
    limit_bytes: usize,
    epoch: AtomicU64,
    entries: AtomicUsize,
    freq: FreqSketch,
    counters: ShardCounters,
}

pub(crate) struct HotKeyCache {
    shards: Vec<Shard>,
    max_entry_bytes: usize,
    skipped_large: AtomicU64,
}

impl HotKeyCache {
    pub(crate) fn new(total_bytes: usize, max_entry_bytes: usize) -> Self {
        let total_shards = SHARDS_PER_CF * CACHE_CFS;
        let limit_bytes = total_bytes.div_ceil(total_shards).max(1);
        let shards = (0..total_shards)
            .map(|_| Shard {
                state: RwLock::new(ShardState::default()),
                limit_bytes,
                epoch: AtomicU64::new(0),
                entries: AtomicUsize::new(0),
                freq: FreqSketch::new(),
                counters: ShardCounters::default(),
            })
            .collect();
        Self {
            shards,
            max_entry_bytes,
            skipped_large: AtomicU64::new(0),
        }
    }

    fn cacheable(cf: CfKind) -> bool {
        matches!(cf, CfKind::Meta | CfKind::Subkey)
    }

    fn key_hash(cf: CfKind, key: &[u8]) -> u64 {
        use std::hash::Hasher;
        let mut hasher = FxHasher::default();
        hasher.write_u8(cf as u8);
        hasher.write(key);
        hasher.finish()
    }

    fn index_from_hash(cf: CfKind, hash: u64) -> usize {
        let bank = cf as usize % CACHE_CFS;
        bank * SHARDS_PER_CF + (hash as usize & (SHARDS_PER_CF - 1))
    }

    fn shard(&self, index: usize) -> &Shard {
        &self.shards[index]
    }

    pub(crate) fn lookup(&self, cf: CfKind, key: &[u8]) -> Option<HotCacheLookup> {
        if !Self::cacheable(cf) {
            return None;
        }
        let entry_size = key.len().saturating_add(64);
        if entry_size > self.max_entry_bytes {
            self.skipped_large.fetch_add(1, Ordering::Relaxed);
            return None;
        }
        let hash = Self::key_hash(cf, key);
        let index = Self::index_from_hash(cf, hash);
        let shard = self.shard(index);
        let guard = shard.state.read();
        if let Some(entry) = guard.map.get(key) {
            if !entry.referred.load(Ordering::Relaxed) {
                entry.referred.store(true, Ordering::Relaxed);
            }
            let value = entry.value.clone();
            drop(guard);
            shard.counters.hits.fetch_add(1, Ordering::Relaxed);
            return Some(HotCacheLookup::Hit(value));
        }
        let epoch = shard.epoch.load(Ordering::Acquire);
        drop(guard);
        let freq = shard.freq.increment(hash);
        shard.freq.maybe_age();
        shard.counters.misses.fetch_add(1, Ordering::Relaxed);
        Some(HotCacheLookup::Miss(HotCacheToken {
            index,
            epoch,
            freq,
            hash,
        }))
    }

    pub(crate) fn insert_if_current(
        &self,
        cf: CfKind,
        key: &[u8],
        value: Bytes,
        token: HotCacheToken,
    ) {
        if !Self::cacheable(cf) {
            return;
        }
        let size = key.len().saturating_add(value.len()).saturating_add(16);
        if size > self.max_entry_bytes {
            self.skipped_large.fetch_add(1, Ordering::Relaxed);
            return;
        }
        let hash = token.hash;
        let index = Self::index_from_hash(cf, hash);
        if index != token.index {
            return;
        }
        if token.freq < 2 {
            self.shard(index)
                .counters
                .skipped_admission
                .fetch_add(1, Ordering::Relaxed);
            return;
        }
        let shard = self.shard(index);
        if size > shard.limit_bytes {
            self.skipped_large.fetch_add(1, Ordering::Relaxed);
            return;
        }
        let key_bytes = Bytes::copy_from_slice(key);
        let mut guard = shard.state.write();
        if shard.epoch.load(Ordering::Acquire) != token.epoch {
            shard.counters.skipped_epoch.fetch_add(1, Ordering::Relaxed);
            return;
        }
        let mut evicted_entries = 0u64;
        if guard.bytes.saturating_add(size) > shard.limit_bytes {
            let mut scanned = 0usize;
            let max_scan = guard.order.len().saturating_mul(2).saturating_add(1);
            let mut admitted = true;
            while guard.bytes.saturating_add(size) > shard.limit_bytes && scanned < max_scan {
                let Some((queued_id, queued_key)) = guard.order.pop_front() else {
                    admitted = false;
                    break;
                };
                scanned += 1;
                let Some(entry) = guard
                    .map
                    .get(&queued_key)
                    .filter(|entry| entry.id == queued_id)
                else {
                    continue;
                };
                if entry.referred.swap(false, Ordering::Relaxed) {
                    guard.order.push_back((queued_id, queued_key));
                    continue;
                }
                let victim_freq = shard.freq.estimate(entry.hash);
                if token.freq <= victim_freq {
                    guard.order.push_back((queued_id, queued_key));
                    admitted = false;
                    break;
                }
                if let Some(removed) = guard.map.remove(&queued_key) {
                    guard.bytes = guard.bytes.saturating_sub(removed.size);
                    evicted_entries += 1;
                }
            }
            if !admitted {
                if evicted_entries > 0 {
                    shard
                        .counters
                        .evictions
                        .fetch_add(evicted_entries, Ordering::Relaxed);
                }
                shard.entries.store(guard.map.len(), Ordering::Relaxed);
                shard
                    .counters
                    .skipped_admission
                    .fetch_add(1, Ordering::Relaxed);
                return;
            }
        }
        if evicted_entries > 0 {
            shard
                .counters
                .evictions
                .fetch_add(evicted_entries, Ordering::Relaxed);
        }
        if guard.bytes.saturating_add(size) > shard.limit_bytes {
            shard
                .counters
                .skipped_admission
                .fetch_add(1, Ordering::Relaxed);
            shard.entries.store(guard.map.len(), Ordering::Relaxed);
            return;
        }
        if let Some(old) = guard.map.remove(key) {
            guard.bytes = guard.bytes.saturating_sub(old.size);
        }
        let id = guard.next_id;
        guard.next_id = guard.next_id.wrapping_add(1);
        guard.bytes = guard.bytes.saturating_add(size);
        guard.order.push_back((id, key_bytes.clone()));
        guard.map.insert(
            key_bytes,
            Entry {
                id,
                value,
                referred: AtomicBool::new(false),
                size,
                hash,
            },
        );
        shard.entries.store(guard.map.len(), Ordering::Relaxed);
        shard.counters.insertions.fetch_add(1, Ordering::Relaxed);
        let ShardState { map, order, .. } = &mut *guard;
        if order.len() > map.len().saturating_mul(2).saturating_add(64) {
            order.retain(|(id, key)| map.get(key).is_some_and(|entry| entry.id == *id));
        }
    }

    pub(crate) fn update_if_present(&self, cf: CfKind, key: &[u8], value: Bytes) {
        if !Self::cacheable(cf) {
            return;
        }
        let hash = Self::key_hash(cf, key);
        let index = Self::index_from_hash(cf, hash);
        let shard = self.shard(index);
        shard.epoch.fetch_add(1, Ordering::AcqRel);
        if shard.entries.load(Ordering::Relaxed) == 0 {
            return;
        }
        let present = shard.state.read().map.contains_key(key);
        if !present {
            return;
        }
        let new_size = key.len().saturating_add(value.len()).saturating_add(16);
        let mut guard = shard.state.write();
        let Some(old_size) = guard.map.get(key).map(|entry| entry.size) else {
            return;
        };
        let remaining_bytes = guard.bytes.saturating_sub(old_size);
        let fits = new_size <= self.max_entry_bytes
            && remaining_bytes.saturating_add(new_size) <= shard.limit_bytes;
        if fits {
            if let Some(entry) = guard.map.get_mut(key) {
                entry.value = value;
                entry.size = new_size;
            }
            guard.bytes = guard
                .bytes
                .saturating_sub(old_size)
                .saturating_add(new_size);
            shard.counters.invalidations.fetch_add(1, Ordering::Relaxed);
        } else if let Some(old) = guard.map.remove(key) {
            guard.bytes = guard.bytes.saturating_sub(old.size);
            shard.entries.store(guard.map.len(), Ordering::Relaxed);
            shard.counters.invalidations.fetch_add(1, Ordering::Relaxed);
        }
    }

    pub(crate) fn invalidate_key(&self, cf: CfKind, key: &[u8]) {
        if !Self::cacheable(cf) {
            return;
        }
        let hash = Self::key_hash(cf, key);
        let index = Self::index_from_hash(cf, hash);
        let shard = self.shard(index);
        shard.epoch.fetch_add(1, Ordering::AcqRel);
        if shard.entries.load(Ordering::Relaxed) == 0 {
            return;
        }
        let present = shard.state.read().map.contains_key(key);
        if !present {
            return;
        }
        let mut guard = shard.state.write();
        if let Some(old) = guard.map.remove(key) {
            guard.bytes = guard.bytes.saturating_sub(old.size);
            shard.entries.store(guard.map.len(), Ordering::Relaxed);
            shard.counters.invalidations.fetch_add(1, Ordering::Relaxed);
        }
    }

    pub(crate) fn clear_cf(&self, cf: CfKind) {
        if !Self::cacheable(cf) {
            return;
        }
        let bank = cf as usize % CACHE_CFS;
        for shard in &self.shards[bank * SHARDS_PER_CF..(bank + 1) * SHARDS_PER_CF] {
            shard.epoch.fetch_add(1, Ordering::AcqRel);
            let mut guard = shard.state.write();
            let shard_removed = guard.map.len() as u64;
            guard.map.clear();
            guard.order.clear();
            guard.bytes = 0;
            shard.entries.store(0, Ordering::Relaxed);
            if shard_removed > 0 {
                shard
                    .counters
                    .invalidations
                    .fetch_add(shard_removed, Ordering::Relaxed);
            }
        }
    }

    pub(crate) fn clear_all(&self) {
        self.clear_cf(CfKind::Meta);
        self.clear_cf(CfKind::Subkey);
    }

    pub(crate) fn apply_invalidations(&self, invalidations: &[CacheInvalidation]) {
        for invalidation in invalidations {
            match invalidation {
                CacheInvalidation::ClearCf(cf) => self.clear_cf(*cf),
                CacheInvalidation::Key(cf, key) => self.invalidate_key(*cf, key),
                CacheInvalidation::UpdateIfPresent(cf, key, value) => {
                    self.update_if_present(*cf, key, value.clone());
                }
            }
        }
    }

    pub(crate) fn stats(&self) -> HotCacheStats {
        let mut entries = 0usize;
        let mut bytes = 0usize;
        let mut hits = 0u64;
        let mut misses = 0u64;
        let mut insertions = 0u64;
        let mut evictions = 0u64;
        let mut invalidations = 0u64;
        let mut skipped_epoch = 0u64;
        let mut skipped_admission = 0u64;
        for shard in &self.shards {
            let guard = shard.state.read();
            entries = entries.saturating_add(guard.map.len());
            bytes = bytes.saturating_add(guard.bytes);
            let counters = &shard.counters;
            hits = hits.saturating_add(counters.hits.load(Ordering::Relaxed));
            misses = misses.saturating_add(counters.misses.load(Ordering::Relaxed));
            insertions = insertions.saturating_add(counters.insertions.load(Ordering::Relaxed));
            evictions = evictions.saturating_add(counters.evictions.load(Ordering::Relaxed));
            invalidations =
                invalidations.saturating_add(counters.invalidations.load(Ordering::Relaxed));
            skipped_epoch =
                skipped_epoch.saturating_add(counters.skipped_epoch.load(Ordering::Relaxed));
            skipped_admission = skipped_admission
                .saturating_add(counters.skipped_admission.load(Ordering::Relaxed));
        }
        HotCacheStats {
            enabled: true,
            bytes,
            entries,
            hits,
            misses,
            insertions,
            evictions,
            invalidations,
            skipped_large: self.skipped_large.load(Ordering::Relaxed),
            skipped_epoch,
            skipped_admission,
        }
    }
}

#[cfg(test)]
#[path = "hot_cache_tests.rs"]
mod tests;
