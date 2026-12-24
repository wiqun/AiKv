use tempfile::tempdir;

use super::*;
use crate::common::{StorageConfig, lookup_bytes};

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
