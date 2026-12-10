use tempfile::TempDir;

use super::*;
use crate::codec::{MetaValue, SubkeyTag, encode_meta_key, encode_subkey};
use crate::common::AiKvConfig;
use crate::storage::batch::StorageOp;

#[test]
fn data_db_three_cf_batch_snapshot_reopen_and_cache() {
    let dir = TempDir::new().expect("tempdir");
    let mut cfg = AiKvConfig::for_testing().storage;
    cfg.data_dir = dir.path().to_string_lossy().into_owned();

    let db = DataDB::open(dir.path(), &cfg).expect("open");
    let mut batch = StorageBatch::new();
    batch.push(StorageOp::Put {
        cf: CfKind::Meta,
        key: encode_meta_key(b"k1"),
        value: MetaValue::InlineString {
            expire_ms: 0,
            data: b"v1".to_vec(),
        }
        .encode(),
    });
    batch.push(StorageOp::Put {
        cf: CfKind::Subkey,
        key: encode_subkey(b"k1", 1, SubkeyTag::Hash, b"f1"),
        value: b"fv1".to_vec(),
    });
    batch.push(StorageOp::Put {
        cf: CfKind::RaftMeta,
        key: b"applied".to_vec(),
        value: b"10".to_vec(),
    });
    db.apply_batch(&batch, true).expect("apply");

    let snap = db.snapshot();
    let mut b2 = StorageBatch::new();
    b2.push(StorageOp::Delete {
        cf: CfKind::Meta,
        key: encode_meta_key(b"k1"),
    });
    db.apply_batch(&b2, false).expect("delete");
    assert!(
        snap.get_pinned(CfKind::Meta, &encode_meta_key(b"k1"))
            .expect("snap")
            .is_some()
    );
    assert_eq!(
        db.get_pinned(CfKind::Meta, &encode_meta_key(b"k1"))
            .expect("live"),
        None
    );
    drop(snap);

    db.flush_all().expect("flush");
    drop(db);

    let db2 = DataDB::open(dir.path(), &cfg).expect("reopen");
    assert_eq!(
        db2.get_pinned(CfKind::RaftMeta, b"applied").expect("raft"),
        Some(Bytes::from_static(b"10"))
    );
    assert_eq!(
        db2.get_pinned(
            CfKind::Subkey,
            &encode_subkey(b"k1", 1, SubkeyTag::Hash, b"f1")
        )
        .expect("sub"),
        Some(Bytes::from_static(b"fv1"))
    );
    assert!(db2.block_cache_stats().lookups > 0);
}

#[test]
fn data_db_compaction_gc_drops_expired_and_orphan_subkeys() {
    let dir = TempDir::new().expect("tempdir");
    let mut cfg = AiKvConfig::for_testing().storage;
    cfg.tombstone_grace_secs = 300;
    let clock = Arc::new(AtomicU64::new(100_000));
    let db = DataDB::open_with_clock(dir.path(), &cfg, Arc::clone(&clock)).expect("open");

    let mut base = StorageBatch::new();
    base.push(StorageOp::Put {
        cf: CfKind::Meta,
        key: encode_meta_key(b"{gc}:alive"),
        value: MetaValue::Hash {
            expire_ms: 0,
            version: 1,
            size: 1,
        }
        .encode(),
    });
    base.push(StorageOp::Put {
        cf: CfKind::Subkey,
        key: encode_subkey(b"{gc}:alive", 0, SubkeyTag::Hash, b"stale"),
        value: b"old".to_vec(),
    });
    base.push(StorageOp::Put {
        cf: CfKind::Subkey,
        key: encode_subkey(b"{gc}:deleted", 2, SubkeyTag::Hash, b"orphan"),
        value: b"gone".to_vec(),
    });
    db.apply_batch(&base, true).expect("apply base");
    db.flush_all().expect("flush base");
    db.compact_all().expect("compact base to Lmax");

    let mut delta = StorageBatch::new();
    delta.push(StorageOp::Put {
        cf: CfKind::Subkey,
        key: encode_subkey(b"{gc}:00", 0, SubkeyTag::Hash, b"a"),
        value: b"1".to_vec(),
    });
    delta.push(StorageOp::Put {
        cf: CfKind::Subkey,
        key: encode_subkey(b"{gc}:alive", 1, SubkeyTag::Hash, b"f1"),
        value: b"ok".to_vec(),
    });
    delta.push(StorageOp::Put {
        cf: CfKind::Meta,
        key: encode_meta_key(b"{gc}:ttl_key"),
        value: MetaValue::Hash {
            expire_ms: 150_000,
            version: 3,
            size: 1,
        }
        .encode(),
    });
    delta.push(StorageOp::Put {
        cf: CfKind::Subkey,
        key: encode_subkey(b"{gc}:ttl_key", 3, SubkeyTag::Hash, b"f_ttl"),
        value: b"exp".to_vec(),
    });
    delta.push(StorageOp::Put {
        cf: CfKind::Meta,
        key: encode_meta_key(b"{gc}:zzzzzzzzzz"),
        value: MetaValue::InlineString {
            expire_ms: 0,
            data: b"1".to_vec(),
        }
        .encode(),
    });
    delta.push(StorageOp::Put {
        cf: CfKind::Subkey,
        key: encode_subkey(b"{gc}:zzzzzzzzzz", 9, SubkeyTag::Hash, b"z"),
        value: b"1".to_vec(),
    });
    db.apply_batch(&delta, true).expect("apply delta");

    clock.store(500_000, std::sync::atomic::Ordering::Relaxed);
    db.compact_all().expect("compact merge");

    assert!(
        db.get_pinned(
            CfKind::Subkey,
            &encode_subkey(b"{gc}:alive", 1, SubkeyTag::Hash, b"f1")
        )
        .expect("alive")
        .is_some()
    );
    assert_eq!(
        db.get_pinned(
            CfKind::Subkey,
            &encode_subkey(b"{gc}:alive", 0, SubkeyTag::Hash, b"stale")
        )
        .expect("stale"),
        None
    );
    assert_eq!(
        db.get_pinned(
            CfKind::Subkey,
            &encode_subkey(b"{gc}:deleted", 2, SubkeyTag::Hash, b"orphan")
        )
        .expect("orphan"),
        None
    );
    assert_eq!(
        db.get_pinned(CfKind::Meta, &encode_meta_key(b"{gc}:ttl_key"))
            .expect("ttl_meta"),
        None
    );
    assert_eq!(
        db.get_pinned(
            CfKind::Subkey,
            &encode_subkey(b"{gc}:ttl_key", 3, SubkeyTag::Hash, b"f_ttl")
        )
        .expect("ttl_sub"),
        None
    );
}

#[test]
fn datadb_shared_statistics_tracks_block_cache_wal_and_table_cache() {
    let dir = TempDir::new().expect("tempdir");
    let db = DataDB::open(dir.path(), &StorageConfig::default()).expect("open");
    let mut batch = StorageBatch::default();
    batch.push(StorageOp::Put {
        cf: CfKind::Meta,
        key: encode_meta_key(b"{stat}:k1"),
        value: MetaValue::InlineString {
            expire_ms: 0,
            data: b"val1".to_vec(),
        }
        .encode(),
    });
    db.apply_batch(&batch, false).expect("apply");
    db.flush_all().expect("flush");

    let mk = encode_meta_key(b"{stat}:k1");
    assert!(db.get_pinned(CfKind::Meta, &mk).expect("get1").is_some());
    assert!(db.get_pinned(CfKind::Meta, &mk).expect("get2").is_some());

    let snap = db.statistics_snapshot();
    assert!(snap.logical_write_bytes > 0);
    assert!(snap.wal_written_bytes > 0);
    assert!(snap.flush_written_bytes > 0);
    assert!(snap.block_cache_data_hits + snap.block_cache_data_misses > 0);

    let tc = db.table_cache_stats();
    assert!(tc.hits + tc.misses > 0);
}

fn count_scan(view: &dyn StoreView, uncached: bool) -> usize {
    let mut count = 0usize;
    let mut visit = |_: &[u8], _: &[u8]| {
        count += 1;
        Ok(true)
    };
    if uncached {
        view.scan_range_uncached(CfKind::Meta, &[], None, false, &mut visit)
    } else {
        view.scan_range(CfKind::Meta, &[], None, false, &mut visit)
    }
    .expect("scan");
    count
}

#[test]
fn datadb_scan_range_uncached_skips_block_cache_fill() {
    let dir = TempDir::new().expect("tempdir");
    let db = Arc::new(DataDB::open(dir.path(), &StorageConfig::default()).expect("open"));
    let mut batch = StorageBatch::default();
    let payload = vec![b'x'; 2048];
    for i in 0..64u32 {
        let key = format!("{{uc}}:k{i:02}");
        batch.push(StorageOp::Put {
            cf: CfKind::Meta,
            key: encode_meta_key(key.as_bytes()),
            value: MetaValue::InlineString {
                expire_ms: 0,
                data: payload.clone(),
            }
            .encode(),
        });
    }
    db.apply_batch(&batch, false).expect("apply");
    db.flush_all().expect("flush");

    // 预热 SSTableReader 与 Index/Filter HighPri 块, 隔离 DataBlock 插入统计
    assert!(
        db.get_pinned(CfKind::Meta, &encode_meta_key(b"{uc}:k00"))
            .expect("warmup")
            .is_some()
    );
    let ins_before = db.block_cache_stats().insertions;
    let usage_before = db.block_cache_usage_bytes();

    assert_eq!(count_scan(db.as_ref(), true), 64);
    assert_eq!(db.block_cache_stats().insertions, ins_before);
    assert_eq!(db.block_cache_usage_bytes(), usage_before);

    let snap = db.snapshot();
    assert_eq!(count_scan(&snap, true), 64);
    assert_eq!(db.block_cache_stats().insertions, ins_before);

    let owned = db.owned_snapshot();
    assert_eq!(count_scan(&owned, true), 64);
    assert_eq!(db.block_cache_stats().insertions, ins_before);

    let mut ov = crate::storage::TxOverlay::new(&snap);
    ov.put(
        CfKind::Meta,
        encode_meta_key(b"{uc}:k_new"),
        MetaValue::InlineString {
            expire_ms: 0,
            data: b"v".to_vec(),
        }
        .encode(),
    );
    ov.delete(CfKind::Meta, encode_meta_key(b"{uc}:k01"));
    assert_eq!(count_scan(&ov, true), 64);
    assert_eq!(db.block_cache_stats().insertions, ins_before);

    // 正对照: scan_range (fill_cache=true) 必须真实填充 BlockCache
    assert_eq!(count_scan(db.as_ref(), false), 64);
    assert!(db.block_cache_stats().insertions >= ins_before + 10);
    assert!(db.block_cache_usage_bytes() > usage_before);
}
