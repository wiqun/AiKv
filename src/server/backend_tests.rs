use tempfile::tempdir;

use super::*;
use crate::codec::{MetaValue, encode_meta_key};
use crate::common::{ServerMetrics, StorageConfig, lookup_bytes};
use crate::storage::{CfKind, StorageBatch, StorageOp};

#[tokio::test]
async fn srv_backend_01_dbsize_and_flush_offload_to_io_pool() {
    let dir = tempdir().expect("tmp");
    let db = Arc::new(DataDB::open(dir.path(), &StorageConfig::default()).expect("open"));
    let io_pool = Arc::new(StorageWorkerPool::start(2).expect("pool"));
    let pubsub = Arc::new(PubSubHub::new());
    let engine = Arc::new(CommandEngine::new(1).expect("engine"));
    let locks = Arc::new(LockManager::new_standalone(64));
    let backend = StandaloneBackend::new(
        db,
        Arc::clone(&io_pool),
        pubsub,
        Arc::clone(&engine),
        locks,
        false,
        ScriptKeyValidation::Warn,
    );

    let set_meta = lookup_bytes(b"SET").expect("SET");
    let get_meta = lookup_bytes(b"GET").expect("GET");
    let dbsize_meta = lookup_bytes(b"DBSIZE").expect("DBSIZE");
    let flushdb_meta = lookup_bytes(b"FLUSHDB").expect("FLUSHDB");
    let flushall_meta = lookup_bytes(b"FLUSHALL").expect("FLUSHALL");

    assert_eq!(
        backend
            .execute_data_cmd(set_meta, &[Bytes::from("k1"), Bytes::from("v1")])
            .await
            .expect("set"),
        RespValue::SimpleString("OK".into())
    );
    assert_eq!(
        backend
            .execute_data_cmd(get_meta, &[Bytes::from("k1")])
            .await
            .expect("get"),
        RespValue::BulkString(Some(Bytes::from("v1")))
    );
    assert_eq!(io_pool.dispatched_count(), 0);

    assert_eq!(
        backend
            .execute_data_cmd(dbsize_meta, &[])
            .await
            .expect("dbsize 1"),
        RespValue::Integer(1)
    );
    assert_eq!(engine.keyspace_scan_snapshot().keys, 1);
    assert_eq!(io_pool.dispatched_count(), 1);

    assert_eq!(
        backend
            .execute_data_cmd(flushdb_meta, &[])
            .await
            .expect("flushdb"),
        RespValue::SimpleString("OK".into())
    );
    assert_eq!(io_pool.dispatched_count(), 2);

    assert_eq!(
        backend
            .execute_data_cmd(dbsize_meta, &[])
            .await
            .expect("dbsize 0"),
        RespValue::Integer(0)
    );
    assert_eq!(io_pool.dispatched_count(), 3);

    assert_eq!(
        backend
            .execute_data_cmd(flushall_meta, &[])
            .await
            .expect("flushall"),
        RespValue::SimpleString("OK".into())
    );
    assert_eq!(io_pool.dispatched_count(), 4);
}

#[tokio::test]
async fn srv_backend_03_readonly_get_pipeline_batch_preserves_order_metrics_and_wrongtype() {
    let dir = tempdir().expect("tmp");
    let db = Arc::new(DataDB::open(dir.path(), &StorageConfig::default()).expect("open"));
    let io_pool = Arc::new(StorageWorkerPool::start(2).expect("pool"));
    let pubsub = Arc::new(PubSubHub::new());
    let metrics = Arc::new(ServerMetrics::new());
    let engine = Arc::new(CommandEngine::with_metrics(1, Arc::clone(&metrics)).expect("engine"));
    let locks = Arc::new(LockManager::new_standalone(64));
    let backend = StandaloneBackend::new(
        db,
        Arc::clone(&io_pool),
        pubsub,
        Arc::clone(&engine),
        locks,
        false,
        ScriptKeyValidation::Warn,
    );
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
        cf: CfKind::Meta,
        key: encode_meta_key(b"hk"),
        value: MetaValue::Hash {
            expire_ms: 0,
            version: 1,
            size: 0,
        }
        .encode(),
    });
    batch.push(StorageOp::Put {
        cf: CfKind::Meta,
        key: encode_meta_key(b"kexp"),
        value: MetaValue::InlineString {
            expire_ms: 1,
            data: b"expired".to_vec(),
        }
        .encode(),
    });
    backend.db.apply_batch(&batch, false).expect("seed");

    let get_meta = lookup_bytes(b"GET").expect("GET");
    let items = vec![
        (get_meta, vec![Bytes::from_static(b"k1")]),
        (get_meta, vec![Bytes::from_static(b"missing")]),
        (get_meta, vec![Bytes::from_static(b"hk")]),
        (get_meta, vec![Bytes::from_static(b"kexp")]),
        (get_meta, vec![Bytes::from_static(b"k1")]),
    ];
    let out = backend
        .execute_pipeline_batch(items, false)
        .await
        .expect("pipeline");
    assert_eq!(out.len(), 5);
    assert_eq!(
        out[0].as_ref().expect("first"),
        &RespValue::BulkString(Some(Bytes::from_static(b"v1")))
    );
    assert_eq!(
        out[1].as_ref().expect("missing"),
        &RespValue::BulkString(None)
    );
    assert!(matches!(out[2], Err(Error::WrongType)));
    assert_eq!(
        out[3].as_ref().expect("expired"),
        &RespValue::BulkString(None)
    );
    assert_eq!(
        out[4].as_ref().expect("last"),
        &RespValue::BulkString(Some(Bytes::from_static(b"v1")))
    );
    let snap = metrics.snapshot();
    assert_eq!(snap.keyspace_hits, 3);
    assert_eq!(snap.keyspace_misses, 2);
}

#[tokio::test]
async fn srv_backend_04_write_batch_direct_indexed_read_your_writes_and_error_isolation() {
    let dir = tempdir().expect("tmp");
    let db = Arc::new(DataDB::open(dir.path(), &StorageConfig::default()).expect("open"));
    let io_pool = Arc::new(StorageWorkerPool::start(2).expect("pool"));
    let pubsub = Arc::new(PubSubHub::new());
    let engine = Arc::new(CommandEngine::new(1).expect("engine"));
    let locks = Arc::new(LockManager::new_standalone(64));
    let backend = StandaloneBackend::new(
        Arc::clone(&db),
        Arc::clone(&io_pool),
        pubsub,
        Arc::clone(&engine),
        locks,
        false,
        ScriptKeyValidation::Warn,
    );

    let set_meta = lookup_bytes(b"SET").expect("SET");
    let incr_meta = lookup_bytes(b"INCR").expect("INCR");
    let get_meta = lookup_bytes(b"GET").expect("GET");
    let hset_meta = lookup_bytes(b"HSET").expect("HSET");
    let hget_meta = lookup_bytes(b"HGET").expect("HGET");
    let zadd_meta = lookup_bytes(b"ZADD").expect("ZADD");
    let zscore_meta = lookup_bytes(b"ZSCORE").expect("ZSCORE");

    let items = vec![
        (
            set_meta,
            vec![Bytes::from_static(b"a"), Bytes::from_static(b"10")],
        ),
        (incr_meta, vec![Bytes::from_static(b"a")]),
        (get_meta, vec![Bytes::from_static(b"a")]),
        (
            set_meta,
            vec![
                Bytes::from_static(b"bad"),
                Bytes::from_static(b"1"),
                Bytes::from_static(b"NX"),
                Bytes::from_static(b"XX"),
            ],
        ),
        (
            hset_meta,
            vec![
                Bytes::from_static(b"h"),
                Bytes::from_static(b"f"),
                Bytes::from_static(b"v"),
            ],
        ),
        (incr_meta, vec![Bytes::from_static(b"h")]),
        (get_meta, vec![Bytes::from_static(b"h")]),
        (
            zadd_meta,
            vec![
                Bytes::from_static(b"z"),
                Bytes::from_static(b"1"),
                Bytes::from_static(b"m"),
            ],
        ),
        (
            set_meta,
            vec![Bytes::from_static(b"c"), Bytes::from_static(b"3")],
        ),
    ];
    let out = backend
        .execute_pipeline_batch(items, true)
        .await
        .expect("write pipeline");
    assert_eq!(out.len(), 9);
    assert_eq!(
        out[0].as_ref().expect("set"),
        &RespValue::SimpleString("OK".into())
    );
    assert_eq!(out[1].as_ref().expect("incr"), &RespValue::Integer(11));
    assert_eq!(
        out[2].as_ref().expect("get sees prior write"),
        &RespValue::BulkString(Some(Bytes::from_static(b"11")))
    );
    assert!(matches!(out[3], Err(Error::Syntax(_))));
    assert_eq!(out[4].as_ref().expect("hset"), &RespValue::Integer(1));
    assert!(matches!(out[5], Err(Error::WrongType)));
    assert!(matches!(out[6], Err(Error::WrongType)));
    assert_eq!(out[7].as_ref().expect("zadd"), &RespValue::Integer(1));
    assert_eq!(
        out[8].as_ref().expect("post-error set"),
        &RespValue::SimpleString("OK".into())
    );

    let get = backend
        .execute_data_cmd(get_meta, &[Bytes::from_static(b"a")])
        .await
        .expect("final get a");
    assert_eq!(get, RespValue::BulkString(Some(Bytes::from_static(b"11"))));
    assert_eq!(
        backend
            .execute_data_cmd(get_meta, &[Bytes::from_static(b"bad")])
            .await
            .expect("final get bad"),
        RespValue::BulkString(None)
    );
    assert_eq!(
        backend
            .execute_data_cmd(
                hget_meta,
                &[Bytes::from_static(b"h"), Bytes::from_static(b"f")]
            )
            .await
            .expect("final hget"),
        RespValue::BulkString(Some(Bytes::from_static(b"v")))
    );
    assert_eq!(
        backend
            .execute_data_cmd(
                zscore_meta,
                &[Bytes::from_static(b"z"), Bytes::from_static(b"m")]
            )
            .await
            .expect("final zscore"),
        RespValue::BulkString(Some(Bytes::from_static(b"1")))
    );
    assert_eq!(
        backend
            .execute_data_cmd(get_meta, &[Bytes::from_static(b"c")])
            .await
            .expect("final get c"),
        RespValue::BulkString(Some(Bytes::from_static(b"3")))
    );
}

#[tokio::test]
async fn srv_backend_02_dbsize_stale_while_revalidate_and_scan_subcommand() {
    let dir = tempdir().expect("tmp");
    let clock = Arc::new(crate::engine::ManualClock::new(10_000));
    let db = Arc::new(DataDB::open(dir.path(), &StorageConfig::default()).expect("open"));
    let io_pool = Arc::new(StorageWorkerPool::start(2).expect("pool"));
    let pubsub = Arc::new(PubSubHub::new());
    let engine = Arc::new(
        CommandEngine::with_clock_and_metrics(1, clock.clone(), None)
            .expect("engine")
            .with_dbsize_cache_ttl_ms(10_000),
    );
    let locks = Arc::new(LockManager::new_standalone(64));
    let backend = StandaloneBackend::new(
        db,
        Arc::clone(&io_pool),
        pubsub,
        Arc::clone(&engine),
        locks,
        false,
        ScriptKeyValidation::Warn,
    );

    let set_meta = lookup_bytes(b"SET").expect("SET");
    let dbsize_meta = lookup_bytes(b"DBSIZE").expect("DBSIZE");
    let flushdb_meta = lookup_bytes(b"FLUSHDB").expect("FLUSHDB");

    for i in 0..5u32 {
        backend
            .execute_data_cmd(set_meta, &[Bytes::from(format!("k{i}")), Bytes::from("v")])
            .await
            .expect("set");
    }

    // 1. 首次连续 10 次并发/顺序调用 DBSIZE: 立即返回且 Singleflight 仅派发 1 次
    let mut futs = Vec::new();
    for _ in 0..10 {
        futs.push(backend.execute_data_cmd(dbsize_meta, &[]));
    }
    for f in futs {
        let RespValue::Integer(n) = f.await.expect("dbsize") else {
            panic!("expected integer");
        };
        assert!(n >= 5, "expected >= 5, got {n}");
    }
    assert_eq!(io_pool.dispatched_count(), 1);

    let wait_completed = |prev: u64| {
        let eng = Arc::clone(&engine);
        async move {
            for _ in 0..200 {
                if eng.keyspace_last_completed_ms() > prev {
                    return;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            panic!("timed out waiting for background DBSIZE scan");
        }
    };
    wait_completed(0).await;
    assert_eq!(engine.keyspace_scan_snapshot().keys, 5);

    // 2. TTL 窗口内 (5s < 10s) 零后台派发, O(1) 返回 5
    clock.advance_ms(5_000);
    for _ in 0..5 {
        assert_eq!(
            backend
                .execute_data_cmd(dbsize_meta, &[])
                .await
                .expect("cached dbsize"),
            RespValue::Integer(5)
        );
    }
    assert_eq!(io_pool.dispatched_count(), 1);

    // 3. 写入 2 键并推进过 TTL (累计 11s >= 10s): 立即返回旧快照 5 且仅触发 1 次刷新
    for i in 5..7u32 {
        backend
            .execute_data_cmd(set_meta, &[Bytes::from(format!("k{i}")), Bytes::from("v")])
            .await
            .expect("set more");
    }
    let prev_done = engine.keyspace_last_completed_ms();
    clock.advance_ms(6_000);
    assert_eq!(
        backend
            .execute_data_cmd(dbsize_meta, &[])
            .await
            .expect("stale dbsize"),
        RespValue::Integer(5)
    );
    assert_eq!(io_pool.dispatched_count(), 2);
    wait_completed(prev_done).await;
    assert_eq!(
        backend
            .execute_data_cmd(dbsize_meta, &[])
            .await
            .expect("refreshed dbsize"),
        RespValue::Integer(7)
    );
    assert_eq!(io_pool.dispatched_count(), 2);

    // 4. TTL 窗口内 DBSIZE SCAN 强制刷新并返回 OK
    backend
        .execute_data_cmd(set_meta, &[Bytes::from("k7"), Bytes::from("v")])
        .await
        .expect("set k7");
    let prev_done2 = engine.keyspace_last_completed_ms();
    clock.advance_ms(1_000);
    assert_eq!(
        backend
            .execute_data_cmd(dbsize_meta, &[Bytes::from("SCAN")])
            .await
            .expect("dbsize scan"),
        RespValue::SimpleString("OK".into())
    );
    assert_eq!(io_pool.dispatched_count(), 3);
    wait_completed(prev_done2).await;
    assert_eq!(
        backend
            .execute_data_cmd(dbsize_meta, &[])
            .await
            .expect("dbsize 8"),
        RespValue::Integer(8)
    );

    // 5. 非法参数返回 Syntax 错误; FLUSHDB 重置缓存为 0
    assert!(matches!(
        backend
            .execute_data_cmd(dbsize_meta, &[Bytes::from("BOGUS")])
            .await,
        Err(Error::Syntax(_))
    ));
    assert!(matches!(
        backend
            .execute_data_cmd(dbsize_meta, &[Bytes::from("SCAN"), Bytes::from("EXTRA")])
            .await,
        Err(Error::Syntax(_))
    ));
    backend
        .execute_data_cmd(flushdb_meta, &[])
        .await
        .expect("flushdb");
    assert_eq!(
        backend
            .execute_data_cmd(dbsize_meta, &[])
            .await
            .expect("dbsize 0"),
        RespValue::Integer(0)
    );
}
