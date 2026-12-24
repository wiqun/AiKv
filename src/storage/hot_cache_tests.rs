use std::sync::Arc;
use std::thread;

use super::*;

fn lookup_miss(cache: &HotKeyCache, cf: CfKind, key: &[u8]) -> HotCacheToken {
    let Some(HotCacheLookup::Miss(token)) = cache.lookup(cf, key) else {
        panic!("expected miss token");
    };
    token
}

fn insert_twice(cache: &HotKeyCache, cf: CfKind, key: &[u8], value: Bytes) {
    let first = lookup_miss(cache, cf, key);
    cache.insert_if_current(cf, key, value.clone(), first);
    let second = lookup_miss(cache, cf, key);
    cache.insert_if_current(cf, key, value, second);
}

fn admit_with_freq(cache: &HotKeyCache, cf: CfKind, key: &[u8], value: Bytes, freq: u8) {
    let hash = HotKeyCache::key_hash(cf, key);
    let index = HotKeyCache::index_from_hash(cf, hash);
    let epoch = cache.shard(index).epoch.load(Ordering::Acquire);
    cache.insert_if_current(cf, key, value, HotCacheToken { index, epoch, freq });
}

#[test]
fn cache_hit_miss_epoch_rejection_and_large_skip() {
    let cache = HotKeyCache::new(64 * 1024, 1024);
    let key = b"k1".to_vec();
    insert_twice(&cache, CfKind::Meta, &key, Bytes::from_static(b"v1"));
    let Some(HotCacheLookup::Hit(value)) = cache.lookup(CfKind::Meta, &key) else {
        panic!("expected cache hit");
    };
    assert_eq!(value.as_ref(), b"v1");

    // 失效后旧 token 回填必须被代际拦下
    cache.invalidate_key(CfKind::Meta, &key);
    assert!(matches!(
        cache.lookup(CfKind::Meta, &key),
        Some(HotCacheLookup::Miss(_))
    ));
    let _first = lookup_miss(&cache, CfKind::Meta, &key);
    let stale = lookup_miss(&cache, CfKind::Meta, &key);
    cache.invalidate_key(CfKind::Meta, &key);
    cache.insert_if_current(CfKind::Meta, &key, Bytes::from_static(b"stale"), stale);
    assert!(matches!(
        cache.lookup(CfKind::Meta, &key),
        Some(HotCacheLookup::Miss(_))
    ));
    assert!(cache.stats().skipped_epoch > 0);

    // RaftMeta 与超过条目上限的大值跳过缓存
    assert!(cache.lookup(CfKind::RaftMeta, b"m").is_none());
    let big = vec![b'y'; 2048];
    assert!(cache.lookup(CfKind::Meta, &big).is_none());
    assert!(cache.stats().skipped_large > 0);
    let big_value_key = b"big-value-key".to_vec();
    let token = lookup_miss(&cache, CfKind::Meta, &big_value_key);
    cache.insert_if_current(
        CfKind::Meta,
        &big_value_key,
        Bytes::from(vec![b'z'; 2048]),
        token,
    );
    assert!(cache.stats().skipped_large > 0);
    assert!(matches!(
        cache.lookup(CfKind::Meta, &big_value_key),
        Some(HotCacheLookup::Miss(_))
    ));
    assert_eq!(cache.stats().entries, 0);
}

#[test]
fn cache_requires_second_touch_and_is_bounded_by_bytes() {
    let cache = HotKeyCache::new(64 * 1024, 4096);
    let key = b"admission-key".to_vec();
    let first = lookup_miss(&cache, CfKind::Meta, &key);
    cache.insert_if_current(CfKind::Meta, &key, Bytes::from_static(b"v"), first);
    assert!(cache.stats().skipped_admission > 0);
    assert_eq!(cache.stats().entries, 0);
    let second = lookup_miss(&cache, CfKind::Meta, &key);
    cache.insert_if_current(CfKind::Meta, &key, Bytes::from_static(b"v"), second);
    assert_eq!(cache.stats().entries, 1);

    let total_shards = SHARDS_PER_CF * CACHE_CFS;
    let bounded = HotKeyCache::new(total_shards * 64, 64);
    for i in 0..200u32 {
        let key = format!("k-{i}").into_bytes();
        let value = Bytes::from(vec![b'v'; 16]);
        admit_with_freq(&bounded, CfKind::Meta, &key, value, 2);
    }
    let stats = bounded.stats();
    assert!(stats.bytes <= total_shards * 64);
    assert!(stats.entries > 0);
    assert!(stats.evictions > 0);
}

#[test]
fn concurrent_readers_cannot_repopulate_stale_value_after_invalidation() {
    let cache = Arc::new(HotKeyCache::new(64 * 1024, 4096));
    let key = Arc::new(b"race-key".to_vec());
    let mut handles = Vec::new();
    for t in 0..4u32 {
        let cache = Arc::clone(&cache);
        let key = Arc::clone(&key);
        handles.push(thread::spawn(move || {
            for i in 0..500u32 {
                if let Some(HotCacheLookup::Miss(token)) = cache.lookup(CfKind::Meta, &key) {
                    cache.insert_if_current(
                        CfKind::Meta,
                        &key,
                        Bytes::from(format!("v-{t}-{i}").into_bytes()),
                        token,
                    );
                }
            }
        }));
    }
    for i in 0..500u32 {
        cache.invalidate_key(CfKind::Meta, &key);
        if i % 5 == 0 {
            cache.clear_cf(CfKind::Meta);
        }
    }
    for handle in handles {
        handle.join().expect("join");
    }
    let stats = cache.stats();
    assert!(stats.misses > 0);
    assert!(stats.bytes <= 64 * 1024);
}

#[test]
fn invalidation_batch_clears_cf_and_keys() {
    let cache = HotKeyCache::new(64 * 1024, 4096);
    for (cf, key) in [
        (CfKind::Meta, b"a".as_slice()),
        (CfKind::Subkey, b"b".as_slice()),
    ] {
        insert_twice(&cache, cf, key, Bytes::from_static(b"v"));
    }
    cache.apply_invalidations(&[
        CacheInvalidation::Key(CfKind::Meta, Bytes::from_static(b"a")),
        CacheInvalidation::ClearCf(CfKind::Subkey),
    ]);
    let stats = cache.stats();
    assert_eq!(stats.entries, 0);
    assert_eq!(stats.invalidations, 2);
}
