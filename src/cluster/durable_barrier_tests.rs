use std::sync::Arc;
use std::time::Duration;

use openraft::storage::RaftLogStorage;
use openraft::vote::RaftLeaderId;
use tempfile::tempdir;

use super::*;
use crate::cluster::raft_log_db::RaftLogDB;
use crate::cluster::types::{ClusterLeaderId, decode_bin};
use crate::codec::MetaValue;
use crate::common::AiKvConfig;
use crate::storage::{StorageBatch, StorageOp, StoreView};

fn test_log_id(index: u64) -> ClusterLogId {
    ClusterLogId::new(ClusterLeaderId::new(1, 1), index)
}

fn put_no_wal(db: &DataDB, key: &[u8], value: &[u8]) {
    let mut batch = StorageBatch::new();
    batch.push(StorageOp::Put {
        cf: CfKind::Meta,
        key: key.to_vec(),
        value: value.to_vec(),
    });
    db.apply_batch(&batch, false).expect("apply");
}

async fn wait_last_purged(store: &mut crate::cluster::raft_log_db::GroupLogStore, index: u64) {
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let state = store.get_log_state().await.expect("log state");
            if state
                .last_purged_log_id
                .is_some_and(|id| id.index() >= index)
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("deferred purge completed");
}

#[test]
fn barrier_flushes_data_then_marker_and_rejects_purge_ahead_of_applied() {
    let dir = tempdir().expect("dir");
    let cfg = AiKvConfig::for_testing().storage;
    {
        let db =
            Arc::new(DataDB::open_with_wal_mode(dir.path(), &cfg, true).expect("open no-wal db"));
        let barrier = DurableApplyBarrier::new(Arc::clone(&db), true);
        put_no_wal(&db, b"barrier-key", b"barrier-val");
        barrier.note_group_applied(1, Some(test_log_id(7)), None);
        assert!(
            barrier.flush_group_until(1, 8).is_err(),
            "purge ahead of applied watermark must be rejected"
        );
        barrier
            .flush_group_until(1, 7)
            .expect("barrier persists data and marker");
    }

    let reopened = DataDB::open_with_wal_mode(dir.path(), &cfg, true).expect("reopen no-wal db");
    assert_eq!(
        reopened
            .get_pinned(CfKind::Meta, b"barrier-key")
            .expect("get"),
        Some(bytes::Bytes::from_static(b"barrier-val"))
    );
    let raw = reopened
        .get_pinned(CfKind::RaftMeta, &data_meta_key(1))
        .expect("meta")
        .expect("persisted marker");
    let applied: Option<ClusterLogId> = decode_bin(&raw).expect("decode");
    assert_eq!(applied.map(|id| id.index()), Some(7));
}

#[tokio::test]
async fn durable_barrier_purge_flushes_no_wal_data_before_log_delete() {
    let data_dir = tempdir().expect("data tmp");
    let log_dir = tempdir().expect("log tmp");
    let mut cfg = AiKvConfig::for_testing();
    cfg.cluster.disable_data_wal = true;
    let group_id = 1u64;
    let log_id = test_log_id(5);
    let key = b"{barrier_purge}:k1".to_vec();
    let expected = MetaValue::InlineString {
        expire_ms: 0,
        data: b"must-survive-purge".to_vec(),
    }
    .encode();
    {
        let db = Arc::new(
            DataDB::open_with_wal_mode(data_dir.path(), &cfg.storage, true).expect("open no-wal"),
        );
        put_no_wal(
            &db,
            &key,
            &MetaValue::InlineString {
                expire_ms: 0,
                data: b"must-survive-purge".to_vec(),
            }
            .encode(),
        );
        let barrier = DurableApplyBarrier::new(Arc::clone(&db), true);
        barrier.note_group_applied(group_id, Some(log_id), None);
        let log_db = Arc::new(
            RaftLogDB::open_with_barrier(log_dir.path(), &cfg.cluster, None, Some(barrier))
                .expect("open log db"),
        );
        let mut store = log_db.group_log_store(group_id);
        store
            .purge(log_id)
            .await
            .expect("purge enqueues deferred durability barrier");
        wait_last_purged(&mut store, log_id.index()).await;
        drop(store);
        drop(log_db);
    }

    let reopened = DataDB::open_with_wal_mode(data_dir.path(), &cfg.storage, true).expect("reopen");
    assert_eq!(
        reopened.get_pinned(CfKind::Meta, &key).expect("get key"),
        Some(bytes::Bytes::from(expected))
    );
    let raw = reopened
        .get_pinned(CfKind::RaftMeta, &data_meta_key(group_id))
        .expect("marker")
        .expect("persisted applied marker");
    let applied: Option<ClusterLogId> = decode_bin(&raw).expect("decode marker");
    assert_eq!(applied.map(|id| id.index()), Some(5));
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn purge_returns_without_waiting_for_slow_flush() {
    let data_dir = tempdir().expect("data tmp");
    let log_dir = tempdir().expect("log tmp");
    let mut cfg = AiKvConfig::for_testing();
    cfg.cluster.disable_data_wal = true;
    let group_id = 1u64;
    let log_id = test_log_id(6);
    let db = Arc::new(
        DataDB::open_with_wal_mode(data_dir.path(), &cfg.storage, true).expect("open no-wal"),
    );
    put_no_wal(&db, b"{slow_flush}:k", b"v");
    let barrier = DurableApplyBarrier::new(Arc::clone(&db), true);
    barrier.note_group_applied(group_id, Some(log_id), None);
    let log_db = Arc::new(
        RaftLogDB::open_with_barrier(log_dir.path(), &cfg.cluster, None, Some(barrier.clone()))
            .expect("open log db"),
    );
    let mut store = log_db.group_log_store(group_id);

    // 持有刷盘锁模拟慢刷盘; purge 仍应快速返回, 实际日志回收等待后台持久化.
    let guard = barrier.inner.shared.flush_lock.lock();
    tokio::time::timeout(Duration::from_millis(100), store.purge(log_id))
        .await
        .expect("purge must not block on slow flush")
        .expect("enqueue purge");
    assert!(
        store
            .get_log_state()
            .await
            .expect("state")
            .last_purged_log_id
            .is_none(),
        "physical log purge must wait for durability barrier"
    );
    drop(guard);
    wait_last_purged(&mut store, log_id.index()).await;
    let raw = db
        .get_pinned(CfKind::RaftMeta, &data_meta_key(group_id))
        .expect("marker")
        .expect("marker persisted");
    let decoded: Option<ClusterLogId> = decode_bin(&raw).expect("decode");
    assert_eq!(decoded, Some(log_id));
    drop(store);
    drop(log_db);
    drop(barrier);
    drop(db);
}

#[tokio::test]
async fn barrier_flush_failure_retains_logs_and_retry_succeeds() {
    let data_dir = tempdir().expect("data tmp");
    let log_dir = tempdir().expect("log tmp");
    let mut cfg = AiKvConfig::for_testing();
    cfg.cluster.disable_data_wal = true;
    let group_id = 1u64;
    let log_id = test_log_id(8);
    let db = Arc::new(
        DataDB::open_with_wal_mode(data_dir.path(), &cfg.storage, true).expect("open no-wal"),
    );
    put_no_wal(&db, b"{fail_retry}:k", b"v");
    let barrier = DurableApplyBarrier::new(Arc::clone(&db), true);
    barrier.note_group_applied(group_id, Some(log_id), None);
    let log_db = Arc::new(
        RaftLogDB::open_with_barrier(log_dir.path(), &cfg.cluster, None, Some(barrier.clone()))
            .expect("open log db"),
    );
    let mut store = log_db.group_log_store(group_id);

    barrier
        .inner
        .shared
        .fail_next_flush
        .store(true, Ordering::SeqCst);
    store.purge(log_id).await.expect("enqueue first purge");
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let (_, failures, _, _) = barrier.barrier_stats();
            if failures > 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("flush failure recorded");
    assert!(
        store
            .get_log_state()
            .await
            .expect("state")
            .last_purged_log_id
            .is_none(),
        "failed flush must not purge logs"
    );

    store.purge(log_id).await.expect("enqueue retry purge");
    wait_last_purged(&mut store, log_id.index()).await;
    let (batches, _, _, _) = barrier.barrier_stats();
    assert!(batches >= 1);
}

#[test]
fn barrier_is_noop_when_disabled() {
    let dir = tempdir().expect("dir");
    let cfg = AiKvConfig::for_testing().storage;
    let db = Arc::new(DataDB::open_with_wal_mode(dir.path(), &cfg, true).expect("open no-wal db"));
    let barrier = DurableApplyBarrier::new(db, false);
    assert!(!barrier.is_enabled());
    barrier.note_group_applied(1, Some(test_log_id(1)), None);
    barrier.flush_group_until(1, 999).expect("disabled noop");
    barrier.flush_group_latest(1).expect("disabled noop");
    barrier.flush_meta().expect("disabled noop");
    assert!(
        !barrier.enqueue_group_purge(1, 1, tokio::sync::oneshot::channel().0),
        "disabled barrier must not accept deferred purge"
    );
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn coalesces_multiple_group_purges_into_one_flush_batch() {
    let data_dir = tempdir().expect("data tmp");
    let log_dir = tempdir().expect("log tmp");
    let mut cfg = AiKvConfig::for_testing();
    cfg.cluster.disable_data_wal = true;
    let db = Arc::new(
        DataDB::open_with_wal_mode(data_dir.path(), &cfg.storage, true).expect("open no-wal"),
    );
    put_no_wal(&db, b"{coalesce1}:k", b"v1");
    put_no_wal(&db, b"{coalesce2}:k", b"v2");
    let barrier = DurableApplyBarrier::new(Arc::clone(&db), true);
    barrier.note_group_applied(1, Some(test_log_id(4)), None);
    barrier.note_group_applied(2, Some(test_log_id(6)), None);
    let log_db = Arc::new(
        RaftLogDB::open_with_barrier(log_dir.path(), &cfg.cluster, None, Some(barrier.clone()))
            .expect("open log db"),
    );
    let mut g1 = log_db.group_log_store(1);
    let mut g2 = log_db.group_log_store(2);

    // 持有刷盘锁确保两个组请求都进入后台合批窗口后再实际刷盘.
    let guard = barrier.inner.shared.flush_lock.lock();
    g1.purge(test_log_id(4)).await.expect("purge g1");
    g2.purge(test_log_id(6)).await.expect("purge g2");
    drop(guard);
    wait_last_purged(&mut g1, 4).await;
    wait_last_purged(&mut g2, 6).await;
    let stats = barrier.stats();
    assert_eq!(
        stats.flush_batches, 1,
        "two groups purged in same window must share one data+marker flush batch"
    );
    assert_eq!(stats.flush_failures, 0);
}
