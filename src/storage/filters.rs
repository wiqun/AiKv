//! `MetaFilter` 与 `SubkeyFilter` 异步 GC.

use std::cell::RefCell;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use aidb::{CompactionFilter, CompactionPointReader, FilterDecision};

use crate::codec::{decode_meta_header, decode_meta_version, decode_subkey, encode_meta_key};

fn current_ms(clock: Option<&Arc<AtomicU64>>) -> u64 {
    match clock {
        Some(c) => c.load(Ordering::Relaxed),
        None => SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_millis() as u64),
    }
}

/// `MetaCF` 压实过滤器: 丢弃已过期元键, 损坏记录保守保留.
pub struct MetaFilter {
    clock: Option<Arc<AtomicU64>>,
}

impl MetaFilter {
    pub fn new() -> Self {
        Self { clock: None }
    }

    pub fn with_clock(clock: Arc<AtomicU64>) -> Self {
        Self { clock: Some(clock) }
    }
}

impl Default for MetaFilter {
    fn default() -> Self {
        Self::new()
    }
}

impl CompactionFilter for MetaFilter {
    fn filter(&self, _level: usize, _user_key: &[u8], value: &[u8]) -> FilterDecision {
        let Ok(hdr) = decode_meta_header(value) else {
            return FilterDecision::Keep;
        };
        if hdr.expire_ms > 0 && current_ms(self.clock.as_ref()) >= hdr.expire_ms {
            FilterDecision::Remove
        } else {
            FilterDecision::Keep
        }
    }
}

#[derive(Clone)]
enum CachedParent {
    Missing,
    CorruptedOrError,
    Active {
        version: Option<u64>,
        expire_ms: u64,
    },
}

struct ParentCacheEntry {
    reader_id: usize,
    meta_key: Vec<u8>,
    state: CachedParent,
}

thread_local! {
    static LAST_PARENT_CACHE: RefCell<Option<ParentCacheEntry>> = const { RefCell::new(None) };
}

/// `SubkeyCF` 压实过滤器: 跨 CF 点查 `MetaCF` 并带 `5` 分钟过期宽限期与单线程父键缓存.
pub struct SubkeyFilter {
    meta_cf_id: u32,
    grace_ms: u64,
    clock: Option<Arc<AtomicU64>>,
}

impl SubkeyFilter {
    pub fn new(meta_cf_id: u32, grace_ms: u64, clock: Option<Arc<AtomicU64>>) -> Self {
        Self {
            meta_cf_id,
            grace_ms,
            clock,
        }
    }

    fn lookup_parent(&self, reader: &dyn CompactionPointReader, meta_key: &[u8]) -> CachedParent {
        let reader_id = std::ptr::from_ref(reader).cast::<()>() as usize;
        if let Some(cached) = LAST_PARENT_CACHE.with(|cell| {
            let guard = cell.borrow();
            guard
                .as_ref()
                .filter(|e| e.reader_id == reader_id && e.meta_key.as_slice() == meta_key)
                .map(|e| e.state.clone())
        }) {
            return cached;
        }
        let state = match reader.get_cf(self.meta_cf_id, meta_key) {
            Ok(None) => CachedParent::Missing,
            Ok(Some(raw)) => parse_parent_state(&raw),
            Err(_) => CachedParent::CorruptedOrError,
        };
        LAST_PARENT_CACHE.with(|cell| {
            *cell.borrow_mut() = Some(ParentCacheEntry {
                reader_id,
                meta_key: meta_key.to_vec(),
                state: state.clone(),
            });
        });
        state
    }
}

fn parse_parent_state(raw: &[u8]) -> CachedParent {
    let Ok(hdr) = decode_meta_header(raw) else {
        return CachedParent::CorruptedOrError;
    };
    let Ok(version) = decode_meta_version(raw) else {
        return CachedParent::CorruptedOrError;
    };
    CachedParent::Active {
        version,
        expire_ms: hdr.expire_ms,
    }
}

impl CompactionFilter for SubkeyFilter {
    fn filter(&self, _level: usize, _user_key: &[u8], _value: &[u8]) -> FilterDecision {
        FilterDecision::Keep
    }

    fn filter_with_reader(
        &self,
        _level: usize,
        user_key: &[u8],
        _value: &[u8],
        reader: &dyn CompactionPointReader,
    ) -> FilterDecision {
        let Ok(sub) = decode_subkey(user_key) else {
            return FilterDecision::Keep;
        };
        let meta_key = encode_meta_key(sub.user_key);
        match self.lookup_parent(reader, &meta_key) {
            CachedParent::Missing => FilterDecision::Remove,
            CachedParent::CorruptedOrError => FilterDecision::Keep,
            CachedParent::Active { version, expire_ms } => {
                if version != Some(sub.version) {
                    return FilterDecision::Remove;
                }
                if expire_ms > 0
                    && current_ms(self.clock.as_ref()) >= expire_ms.saturating_add(self.grace_ms)
                {
                    FilterDecision::Remove
                } else {
                    FilterDecision::Keep
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::atomic::AtomicUsize;

    use parking_lot::Mutex;

    use super::*;
    use crate::codec::{MetaValue, SubkeyTag, encode_meta_key, encode_subkey};

    fn make_ik(user_key: &[u8]) -> Vec<u8> {
        user_key.to_vec()
    }

    struct MockReader {
        data: Mutex<BTreeMap<Vec<u8>, Vec<u8>>>,
        gets: AtomicUsize,
        fail: bool,
    }

    impl MockReader {
        fn new(fail: bool) -> Self {
            Self {
                data: Mutex::new(BTreeMap::new()),
                gets: AtomicUsize::new(0),
                fail,
            }
        }
    }

    impl CompactionPointReader for MockReader {
        fn get(&self, _user_key: &[u8]) -> aidb::Result<Option<Vec<u8>>> {
            Ok(None)
        }

        fn get_cf(&self, _cf_id: u32, user_key: &[u8]) -> aidb::Result<Option<Vec<u8>>> {
            self.gets.fetch_add(1, Ordering::Relaxed);
            if self.fail {
                return Err(aidb::Error::InvalidState("injected".into()));
            }
            Ok(self.data.lock().get(user_key).cloned())
        }
    }

    #[test]
    fn meta_filter_drops_expired_and_keeps_corrupted() {
        let clock = Arc::new(AtomicU64::new(10_000));
        let f = MetaFilter::with_clock(Arc::clone(&clock));

        let no_exp = MetaValue::InlineString {
            expire_ms: 0,
            data: b"a".to_vec(),
        }
        .encode();
        let alive = MetaValue::InlineString {
            expire_ms: 20_000,
            data: b"b".to_vec(),
        }
        .encode();
        let expired = MetaValue::InlineString {
            expire_ms: 9_999,
            data: b"c".to_vec(),
        }
        .encode();
        let mk = make_ik(&encode_meta_key(b"k1"));

        assert_eq!(f.filter(0, &mk, &no_exp), FilterDecision::Keep);
        assert_eq!(f.filter(0, &mk, &alive), FilterDecision::Keep);
        assert_eq!(f.filter(0, &mk, &expired), FilterDecision::Remove);
        assert_eq!(f.filter(0, &mk, b"bad"), FilterDecision::Keep);
    }

    #[test]
    fn subkey_filter_cross_cf_grace_period_and_cache() {
        let clock = Arc::new(AtomicU64::new(100_000));
        let filter = SubkeyFilter::new(0, 300_000, Some(Arc::clone(&clock)));
        let reader = MockReader::new(false);

        let k_alive = b"h_alive";
        let meta_alive = MetaValue::Hash {
            expire_ms: 0,
            version: 10,
            size: 1,
        }
        .encode();
        reader
            .data
            .lock()
            .insert(encode_meta_key(k_alive), meta_alive);

        for i in 0..10u8 {
            let sub_ok = make_ik(&encode_subkey(k_alive, 10, SubkeyTag::Hash, &[i]));
            assert_eq!(
                filter.filter_with_reader(1, &sub_ok, b"v", &reader),
                FilterDecision::Keep
            );
        }
        assert_eq!(reader.gets.load(Ordering::Relaxed), 1);

        let sub_stale = make_ik(&encode_subkey(k_alive, 9, SubkeyTag::Hash, b"f"));
        assert_eq!(
            filter.filter_with_reader(1, &sub_stale, b"v", &reader),
            FilterDecision::Remove
        );

        let sub_orphan = make_ik(&encode_subkey(b"missing", 1, SubkeyTag::Hash, b"f"));
        assert_eq!(
            filter.filter_with_reader(1, &sub_orphan, b"v", &reader),
            FilterDecision::Remove
        );

        let k_exp = b"h_exp";
        let meta_exp = MetaValue::Hash {
            expire_ms: 50_000,
            version: 20,
            size: 1,
        }
        .encode();
        reader.data.lock().insert(encode_meta_key(k_exp), meta_exp);
        let sub_exp = make_ik(&encode_subkey(k_exp, 20, SubkeyTag::Hash, b"f"));
        assert_eq!(
            filter.filter_with_reader(1, &sub_exp, b"v", &reader),
            FilterDecision::Keep
        );

        clock.store(400_000, Ordering::Relaxed);
        let reader2 = MockReader::new(false);
        reader2.data.lock().insert(
            encode_meta_key(k_exp),
            MetaValue::Hash {
                expire_ms: 50_000,
                version: 20,
                size: 1,
            }
            .encode(),
        );
        assert_eq!(
            filter.filter_with_reader(1, &sub_exp, b"v", &reader2),
            FilterDecision::Remove
        );

        let err_reader = MockReader::new(true);
        assert_eq!(
            filter.filter_with_reader(1, &sub_exp, b"v", &err_reader),
            FilterDecision::Keep
        );
    }
}
