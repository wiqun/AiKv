use tempfile::TempDir;

use super::*;
use crate::codec::{MetaValue, SubkeyTag, encode_meta_key, encode_subkey};
use crate::common::{AiKvConfig, IoBackend};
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
fn data_db_snapshot_multi_get_pinned_forwarding_and_isolation() {
    let dir = TempDir::new().expect("tempdir");
    let cfg = StorageConfig::default();
    let db = Arc::new(DataDB::open(dir.path(), &cfg).expect("open"));
    let k1 = encode_meta_key(b"{t59}:k1");
    let k2 = encode_meta_key(b"{t59}:k2");
    let missing = encode_meta_key(b"{t59}:missing");
    let val = |data: &[u8]| {
        MetaValue::InlineString {
            expire_ms: 0,
            data: data.to_vec(),
        }
        .encode()
    };
    let mut base_batch = StorageBatch::default();
    base_batch.push(StorageOp::Put {
        cf: CfKind::Meta,
        key: k1.clone(),
        value: val(b"v1"),
    });
    base_batch.push(StorageOp::Put {
        cf: CfKind::Meta,
        key: k2.clone(),
        value: val(b"v2"),
    });
    db.apply_batch(&base_batch, false).expect("seed");

    let snap = db.snapshot();
    let owned = db.owned_snapshot();
    let mut update = StorageBatch::default();
    update.push(StorageOp::Put {
        cf: CfKind::Meta,
        key: k1.clone(),
        value: val(b"v3"),
    });
    update.push(StorageOp::Put {
        cf: CfKind::Meta,
        key: k2.clone(),
        value: val(b"v4"),
    });
    db.apply_batch(&update, false).expect("update");

    let refs = [k1.as_slice(), k2.as_slice(), missing.as_slice()];
    let expected_old = vec![
        Some(Bytes::from(val(b"v1"))),
        Some(Bytes::from(val(b"v2"))),
        None,
    ];
    assert_eq!(
        snap.multi_get_pinned(CfKind::Meta, &refs)
            .expect("snap multi"),
        expected_old
    );
    assert_eq!(
        owned
            .multi_get_pinned(CfKind::Meta, &refs)
            .expect("owned multi"),
        expected_old
    );
    assert_eq!(
        db.multi_get_pinned(CfKind::Meta, &refs)
            .expect("live multi"),
        vec![
            Some(Bytes::from(val(b"v3"))),
            Some(Bytes::from(val(b"v4"))),
            None,
        ]
    );
}

#[test]
fn data_db_wal_disabled_mode_skips_local_wal_and_requires_explicit_flush() {
    let dir = TempDir::new().expect("tempdir");
    let cfg = AiKvConfig::for_testing().storage;
    {
        let db = DataDB::open_with_wal_mode(dir.path(), &cfg, true).expect("open");
        assert!(db.wal_disabled());
        let mut batch = StorageBatch::new();
        batch.push(StorageOp::Put {
            cf: CfKind::Meta,
            key: encode_meta_key(b"{nowal}:k1"),
            value: MetaValue::InlineString {
                expire_ms: 0,
                data: b"v1".to_vec(),
            }
            .encode(),
        });
        batch.push(StorageOp::Put {
            cf: CfKind::Subkey,
            key: encode_subkey(b"{nowal}:k1", 1, SubkeyTag::Hash, b"f1"),
            value: b"fv1".to_vec(),
        });
        batch.push(StorageOp::Put {
            cf: CfKind::RaftMeta,
            key: b"marker".to_vec(),
            value: b"9".to_vec(),
        });
        db.apply_batch(&batch, false).expect("apply");
        assert_eq!(
            db.statistics_snapshot().wal_written_bytes,
            0,
            "cluster no-WAL DataDB must not append local WAL"
        );
        assert_eq!(
            db.raw_db().storage_metrics().total_wal_bytes,
            0,
            "no-WAL DataDB must not expose live WAL bytes"
        );
        db.flush_data_cfs().expect("flush data cfs");
    }
    {
        let reopened = DataDB::open_with_wal_mode(dir.path(), &cfg, true).expect("reopen data");
        assert!(
            reopened
                .get_pinned(CfKind::Meta, &encode_meta_key(b"{nowal}:k1"))
                .expect("meta")
                .is_some()
        );
        assert!(
            reopened
                .get_pinned(
                    CfKind::Subkey,
                    &encode_subkey(b"{nowal}:k1", 1, SubkeyTag::Hash, b"f1")
                )
                .expect("sub")
                .is_some()
        );
        assert_eq!(
            reopened
                .get_pinned(CfKind::RaftMeta, b"marker")
                .expect("marker before flush"),
            None
        );
        let mut batch = StorageBatch::new();
        batch.push(StorageOp::Put {
            cf: CfKind::RaftMeta,
            key: b"marker".to_vec(),
            value: b"9".to_vec(),
        });
        reopened.apply_batch(&batch, false).expect("apply marker");
        reopened.flush_raft_meta_cf().expect("flush raft meta");
    }
    let reopened = DataDB::open_with_wal_mode(dir.path(), &cfg, true).expect("reopen2");
    assert_eq!(
        reopened
            .get_pinned(CfKind::RaftMeta, b"marker")
            .expect("marker"),
        Some(Bytes::from_static(b"9"))
    );
}

#[test]
fn data_db_hot_cache_read_through_precise_invalidation_multi_get_and_snapshot_bypass() {
    let dir = TempDir::new().expect("tempdir");
    let mut cfg = AiKvConfig::for_testing().storage;
    cfg.hot_cache_bytes = 64 * 1024;
    cfg.hot_cache_max_entry_bytes = 4096;
    let db = DataDB::open(dir.path(), &cfg).expect("open");
    assert!(db.hot_cache_enabled());
    let meta_key = encode_meta_key(b"{hotcache}:k1");
    let meta_val = |v: &[u8]| {
        MetaValue::InlineString {
            expire_ms: 0,
            data: v.to_vec(),
        }
        .encode()
    };
    let mut batch = StorageBatch::new();
    batch.push(StorageOp::Put {
        cf: CfKind::Meta,
        key: meta_key.clone(),
        value: meta_val(b"v1"),
    });
    db.apply_batch(&batch, false).expect("apply v1");

    assert_eq!(
        db.get_pinned(CfKind::Meta, &meta_key).expect("get miss"),
        Some(Bytes::from(meta_val(b"v1")))
    );
    assert_eq!(
        db.get_pinned(CfKind::Meta, &meta_key).expect("second miss"),
        Some(Bytes::from(meta_val(b"v1")))
    );
    assert_eq!(
        db.get_pinned(CfKind::Meta, &meta_key).expect("get hit"),
        Some(Bytes::from(meta_val(b"v1")))
    );
    let stats = db.hot_cache_stats();
    assert!(stats.enabled);
    assert!(stats.hits >= 1 && stats.misses >= 1 && stats.entries >= 1);

    // 本地提交后精确失效, 读到新值
    let mut update = StorageBatch::new();
    update.push(StorageOp::Put {
        cf: CfKind::Meta,
        key: meta_key.clone(),
        value: meta_val(b"v2"),
    });
    db.apply_batch(&update, false).expect("apply v2");
    assert_eq!(
        db.get_pinned(CfKind::Meta, &meta_key).expect("get v2"),
        Some(Bytes::from(meta_val(b"v2")))
    );
    assert!(db.hot_cache_stats().invalidations >= 1);
    assert_eq!(db.hot_cache_stats().entries, 1);

    // apply_batch_owned 路径同样失效
    let mut update_owned = StorageBatch::new();
    update_owned.push(StorageOp::Put {
        cf: CfKind::Meta,
        key: meta_key.clone(),
        value: meta_val(b"v3"),
    });
    db.apply_batch_owned(update_owned, false).expect("v3");
    assert_eq!(
        db.get_pinned(CfKind::Meta, &meta_key).expect("get v3"),
        Some(Bytes::from(meta_val(b"v3")))
    );

    // multi_get 混合命中与未命中保持顺序
    let k2 = encode_meta_key(b"{hotcache}:k2");
    let mut batch2 = StorageBatch::new();
    batch2.push(StorageOp::Put {
        cf: CfKind::Meta,
        key: k2.clone(),
        value: meta_val(b"other"),
    });
    db.apply_batch(&batch2, false).expect("apply k2");
    assert!(
        db.get_pinned(CfKind::Meta, &meta_key)
            .expect("refresh hot entry")
            .is_some()
    );
    let got = db
        .multi_get_pinned(CfKind::Meta, &[&meta_key, &k2, b"{hotcache}:missing"])
        .expect("multi get");
    assert_eq!(got.len(), 3);
    assert_eq!(got[0], Some(Bytes::from(meta_val(b"v3"))));
    assert_eq!(got[1], Some(Bytes::from(meta_val(b"other"))));
    assert_eq!(got[2], None);

    // 快照读绕过实时缓存并保持历史版本隔离
    let snap = db.snapshot();
    let mut delete = StorageBatch::new();
    delete.push(StorageOp::Delete {
        cf: CfKind::Meta,
        key: meta_key.clone(),
    });
    db.apply_batch(&delete, false).expect("delete");
    assert_eq!(
        db.get_pinned(CfKind::Meta, &meta_key).expect("deleted"),
        None
    );
    assert_eq!(
        snap.get_pinned(CfKind::Meta, &meta_key).expect("snapshot"),
        Some(Bytes::from(meta_val(b"v3")))
    );
    drop(snap);

    // DeleteRange 清空对应列族缓存
    let mut range = StorageBatch::new();
    range.push(StorageOp::DeleteRange {
        cf: CfKind::Meta,
        start: encode_meta_key(b"{hotcache}:a"),
        end: encode_meta_key(b"{hotcache}:z"),
    });
    db.apply_batch(&range, false).expect("delete range");
    assert_eq!(db.get_pinned(CfKind::Meta, &k2).expect("k2 gone"), None);
    assert_eq!(db.hot_cache_stats().entries, 0);

    // 大值跳过缓存
    let large_key = encode_meta_key(b"{hotcache}:large");
    let mut large_batch = StorageBatch::new();
    large_batch.push(StorageOp::Put {
        cf: CfKind::Meta,
        key: large_key.clone(),
        value: meta_val(&vec![b'L'; 5000]),
    });
    db.apply_batch(&large_batch, false).expect("large");
    let before = db.hot_cache_stats();
    assert!(
        db.get_pinned(CfKind::Meta, &large_key)
            .expect("large get")
            .is_some()
    );
    let after = db.hot_cache_stats();
    assert_eq!(after.entries, before.entries);
    assert!(after.skipped_large > before.skipped_large);

    // raw batch 回退保护: 未知变更保守清空缓存
    let k3 = encode_meta_key(b"{hotcache}:k3");
    let mut b3 = StorageBatch::new();
    b3.push(StorageOp::Put {
        cf: CfKind::Meta,
        key: k3.clone(),
        value: meta_val(b"raw"),
    });
    db.apply_batch(&b3, false).expect("k3");
    assert!(
        db.get_pinned(CfKind::Meta, &k3)
            .expect("cache k3")
            .is_some()
    );
    let mut wb = db.new_write_batch(1);
    wb.put_cf(db.cf_handle(CfKind::Meta), &k3, &meta_val(b"raw2"));
    db.write_raw_batch(wb, false).expect("raw");
    assert_eq!(
        db.get_pinned(CfKind::Meta, &k3).expect("raw value"),
        Some(Bytes::from(meta_val(b"raw2")))
    );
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

#[test]
fn data_db_direct_and_io_uring_backends_read_sst_multi_get() {
    for backend in [IoBackend::Direct, IoBackend::IoUring] {
        let dir = TempDir::new().expect("tempdir");
        let mut cfg = AiKvConfig::for_testing().storage;
        cfg.data_dir = dir.path().to_string_lossy().into_owned();
        cfg.io_backend = backend;
        cfg.io_queue_depth = 8;
        cfg.block_cache_bytes = 1024 * 1024;
        cfg.meta_cf_write_buffer_bytes = 64 * 1024;
        cfg.subkey_cf_write_buffer_bytes = 64 * 1024;
        let keys: Vec<Vec<u8>> = (0..128)
            .map(|i| {
                encode_subkey(
                    b"{io}:hash",
                    1,
                    SubkeyTag::Hash,
                    format!("f{i:03}").as_bytes(),
                )
            })
            .collect();
        let values: Vec<Bytes> = (0..128)
            .map(|i| Bytes::from(vec![(i as u8).wrapping_mul(7); 512 + i]))
            .collect();
        {
            let db = DataDB::open(dir.path(), &cfg).expect("open");
            let mut batch = StorageBatch::new();
            for (k, v) in keys.iter().zip(values.iter()) {
                batch.push(StorageOp::Put {
                    cf: CfKind::Subkey,
                    key: k.clone(),
                    value: v.to_vec(),
                });
            }
            db.apply_batch(&batch, true).expect("apply");
            db.flush_all().expect("flush");
        }
        let db = DataDB::open(dir.path(), &cfg).expect("reopen");
        let key_refs: Vec<&[u8]> = keys.iter().map(Vec::as_slice).collect();
        let got = db
            .multi_get_pinned(CfKind::Subkey, &key_refs)
            .expect("multi get");
        assert_eq!(got.len(), values.len());
        for (idx, (got, expected)) in got.iter().zip(values.iter()).enumerate() {
            assert_eq!(
                got.as_ref(),
                Some(expected),
                "backend {backend:?} key {idx}"
            );
        }
        let io = db.io_runtime();
        assert_eq!(io.backend_name(), backend.as_str());
        let stats = io.stats();
        assert_eq!(
            stats.direct_open_successes + stats.direct_open_fallbacks,
            1,
            "one SST should be opened through the adapter for {backend:?}"
        );
        assert!(stats.batch_read_calls >= 1, "multi_get should batch reads");
        assert!(stats.batch_read_requests >= 2);
        if backend == IoBackend::IoUring {
            if io.effective_name() == "io_uring" {
                assert!(stats.io_uring_batches >= 1);
                assert!(stats.io_uring_requests >= 1);
            } else {
                assert_eq!(io.effective_name(), "direct_sync");
                assert!(stats.io_uring_fallbacks >= 1);
            }
        }
    }
}

#[test]
fn data_db_per_level_compression_policy_uses_lz4_middle_and_bottommost_zstd() {
    let cfg = crate::common::StorageConfig {
        compression: aidb::CompressionType::Lz4,
        bottommost_compression: aidb::CompressionType::Zstd,
        ..Default::default()
    };
    let descs = build_cf_descriptors(&cfg, None, 1);
    let meta = &descs[0].options;
    let subkey = &descs[1].options;
    let max_levels = aidb::ColumnFamilyOptions::default().max_levels;
    let expected: Vec<aidb::CompressionType> = (0..max_levels)
        .map(|level| {
            if level == 0 {
                aidb::CompressionType::None
            } else if level + 1 == max_levels {
                aidb::CompressionType::Zstd
            } else {
                aidb::CompressionType::Lz4
            }
        })
        .collect();
    assert_eq!(meta.compression_per_level, expected);
    assert_eq!(subkey.compression_per_level, expected);
    assert!(descs[2].options.compression_per_level.is_empty());
}
