//! `RaftLogDB` 每组内存热尾缓存.

use std::collections::BTreeMap;

use openraft::EntryPayload;
use openraft::entry::RaftEntry;

use crate::cluster::types::{ClusterEntry, RaftPayload};

const HOT_CACHE_CAP: usize = 256;
/// 单组热尾缓存的数据载荷预算. 超过后优先淘汰已落盘的最旧条目,
/// 避免大 `DataBatch` 在多组缓存中长期驻留.
const HOT_CACHE_BYTES: usize = 8 * 1024 * 1024;

#[derive(Default)]
pub(super) struct GroupCache {
    pub(super) entries: BTreeMap<u64, ClusterEntry>,
    bytes: usize,
    persisted_upto: u64,
    contiguous_from: Option<u64>,
}

fn entry_weight(entry: &ClusterEntry) -> usize {
    let payload = match &entry.payload {
        EntryPayload::Normal(RaftPayload::DataBatch(raw)) => raw.len(),
        _ => 128,
    };
    payload.saturating_add(64)
}

impl GroupCache {
    pub(super) fn insert_batch(&mut self, items: &[ClusterEntry]) {
        let Some(first) = items.first() else {
            return;
        };
        let first_idx = first.index();
        let prev_last = self.entries.last_key_value().map(|(&k, _)| k);
        let sequential_append = prev_last == Some(first_idx.saturating_sub(1)) && first_idx > 0;
        if sequential_append {
            if self.contiguous_from.is_none() {
                self.contiguous_from = Some(first_idx);
            }
        } else if let Some(prev) = prev_last
            && first_idx > prev.saturating_add(1)
        {
            self.entries.clear();
            self.bytes = 0;
            self.contiguous_from = Some(first_idx);
        } else {
            let removed = self.entries.split_off(&first_idx);
            self.bytes = self
                .bytes
                .saturating_sub(removed.values().map(entry_weight).sum());
            if self.contiguous_from.is_none() {
                self.contiguous_from = Some(first_idx);
            }
        }
        for entry in items {
            if let Some(old) = self.entries.insert(entry.index(), entry.clone()) {
                self.bytes = self.bytes.saturating_sub(entry_weight(&old));
            }
            self.bytes = self.bytes.saturating_add(entry_weight(entry));
        }
    }

    pub(super) fn len(&self) -> usize {
        self.entries.len()
    }

    pub(super) fn bytes(&self) -> usize {
        self.bytes
    }

    pub(super) fn on_persisted(&mut self, max_idx: u64) {
        self.persisted_upto = self.persisted_upto.max(max_idx);
        self.evict_old();
    }

    fn evict_old(&mut self) {
        while self.entries.len() > HOT_CACHE_CAP || self.bytes > HOT_CACHE_BYTES {
            let Some(&first_k) = self.entries.keys().next() else {
                break;
            };
            if first_k > self.persisted_upto {
                break;
            }
            if let Some(entry) = self.entries.remove(&first_k) {
                self.bytes = self.bytes.saturating_sub(entry_weight(&entry));
            }
        }
        self.contiguous_from = self.entries.keys().next().copied();
    }

    pub(super) fn on_truncate_after(&mut self, start_idx: u64) {
        let removed = self.entries.split_off(&start_idx);
        self.bytes = self
            .bytes
            .saturating_sub(removed.values().map(entry_weight).sum());
        if self.persisted_upto >= start_idx {
            self.persisted_upto = start_idx.saturating_sub(1);
        }
        self.contiguous_from = self.entries.keys().next().copied();
    }

    pub(super) fn on_purge(&mut self, upto_idx: u64) {
        let kept = self.entries.split_off(&(upto_idx.saturating_add(1)));
        self.bytes = kept.values().map(entry_weight).sum();
        self.entries = kept;
        self.persisted_upto = self.persisted_upto.max(upto_idx);
        self.contiguous_from = self.entries.keys().next().copied();
    }

    pub(super) fn clear(&mut self) {
        self.entries.clear();
        self.bytes = 0;
        self.persisted_upto = 0;
        self.contiguous_from = None;
    }

    pub(super) fn try_get_range(&self, start_idx: u64, end_idx: u64) -> Option<Vec<ClusterEntry>> {
        if start_idx > end_idx {
            return Some(Vec::new());
        }
        let c_from = self.contiguous_from?;
        if c_from > start_idx
            || !self.entries.contains_key(&start_idx)
            || !self.entries.contains_key(&end_idx)
        {
            return None;
        }
        let expected = usize::try_from(end_idx - start_idx + 1).ok()?;
        let out: Vec<ClusterEntry> = self
            .entries
            .range(start_idx..=end_idx)
            .map(|(_, e)| e.clone())
            .collect();
        if out.len() == expected {
            Some(out)
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cluster::types::ClusterLeaderId;
    use openraft::vote::RaftLeaderId;

    fn data_entry(index: u64, payload_bytes: usize) -> ClusterEntry {
        let log_id = crate::cluster::types::ClusterLogId::new(ClusterLeaderId::new(1, 1), index);
        let payload = EntryPayload::Normal(RaftPayload::DataBatch(bytes::Bytes::from(vec![
            0u8;
            payload_bytes
        ])));
        ClusterEntry { log_id, payload }
    }

    #[test]
    fn group_cache_bounds_entries_and_bytes_after_persist() {
        let mut cache = GroupCache::default();
        let entries: Vec<_> = (1..=300).map(|idx| data_entry(idx, 64 * 1024)).collect();
        cache.insert_batch(&entries);
        assert_eq!(cache.len(), 300);
        assert!(cache.bytes() > HOT_CACHE_BYTES);

        cache.on_persisted(300);
        assert!(cache.len() <= HOT_CACHE_CAP);
        assert!(cache.bytes() <= HOT_CACHE_BYTES);
        assert_eq!(cache.try_get_range(1, 300), None);
        assert!(cache.try_get_range(300, 300).is_some());
    }

    #[test]
    fn group_cache_replaces_and_truncates_accounting() {
        let mut cache = GroupCache::default();
        cache.insert_batch(&[data_entry(1, 1024)]);
        let before = cache.bytes();
        cache.insert_batch(&[data_entry(1, 128)]);
        assert!(cache.bytes() < before);
        cache.insert_batch(&[data_entry(2, 128), data_entry(3, 128)]);
        cache.on_purge(2);
        assert_eq!(cache.len(), 1);
        assert_eq!(cache.try_get_range(3, 3).map(|v| v.len()), Some(1));
        cache.clear();
        assert_eq!(cache.len(), 0);
        assert_eq!(cache.bytes(), 0);
    }
}
