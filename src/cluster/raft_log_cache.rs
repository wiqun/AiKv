//! `RaftLogDB` 每组内存热尾缓存.

use std::collections::BTreeMap;

use openraft::entry::RaftEntry;

use crate::cluster::types::ClusterEntry;

const HOT_CACHE_CAP: usize = 256;

#[derive(Default)]
pub(super) struct GroupCache {
    pub(super) entries: BTreeMap<u64, ClusterEntry>,
    persisted_upto: u64,
    contiguous_from: Option<u64>,
}

impl GroupCache {
    pub(super) fn insert_batch(&mut self, items: &[ClusterEntry]) {
        let Some(first) = items.first() else {
            return;
        };
        let first_idx = first.index();
        let prev_last = self.entries.last_key_value().map(|(&k, _)| k);
        if let Some(prev) = prev_last
            && first_idx > prev.saturating_add(1)
        {
            self.entries.clear();
            self.contiguous_from = Some(first_idx);
        } else {
            let _ = self.entries.split_off(&first_idx);
            if self.contiguous_from.is_none() {
                self.contiguous_from = Some(first_idx);
            }
        }
        for entry in items {
            self.entries.insert(entry.index(), entry.clone());
        }
    }

    pub(super) fn on_persisted(&mut self, max_idx: u64) {
        self.persisted_upto = self.persisted_upto.max(max_idx);
        self.evict_old();
    }

    fn evict_old(&mut self) {
        while self.entries.len() > HOT_CACHE_CAP {
            let Some(&first_k) = self.entries.keys().next() else {
                break;
            };
            if first_k > self.persisted_upto {
                break;
            }
            self.entries.remove(&first_k);
        }
        self.contiguous_from = self.entries.keys().next().copied();
    }

    pub(super) fn on_truncate_after(&mut self, start_idx: u64) {
        let _ = self.entries.split_off(&start_idx);
        if self.persisted_upto >= start_idx {
            self.persisted_upto = start_idx.saturating_sub(1);
        }
        self.contiguous_from = self.entries.keys().next().copied();
    }

    pub(super) fn on_purge(&mut self, upto_idx: u64) {
        let kept = self.entries.split_off(&(upto_idx.saturating_add(1)));
        self.entries = kept;
        self.persisted_upto = self.persisted_upto.max(upto_idx);
        self.contiguous_from = self.entries.keys().next().copied();
    }

    pub(super) fn clear(&mut self) {
        self.entries.clear();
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
