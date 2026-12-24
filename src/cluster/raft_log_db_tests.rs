//! `RaftLogDB` 单元测试 (`CLU-LOG-01` ~ `CLU-LOG-06`).

use aidb::{PosixFs, ReadOptions, SSTableOpenOptions, SSTableReader, WriteBatch, WriteOptions};
use openraft::type_config::TypeConfigExt;
use openraft::vote::RaftLeaderId;
use tempfile::tempdir;

use super::*;
use crate::cluster::types::ClusterLeaderId;
use crate::common::AiKvConfig;

#[tokio::test]
async fn clu_log_01_batch_sync_truncate_purge_and_reopen() {
    let dir = tempdir().expect("tmp");
    let cfg = AiKvConfig::for_testing().cluster;
    let log_db = Arc::new(RaftLogDB::open(dir.path(), &cfg, None).expect("open"));
    let mut g1 = log_db.group_log_store(1);

    let vote = ClusterVote::new(1, 1);
    g1.save_vote(&vote).await.expect("vote");
    assert_eq!(g1.read_vote().await.expect("read vote"), Some(vote));

    let mut wb = WriteBatch::new();
    for i in 1..=5 {
        let entry = ClusterEntry::new_blank(ClusterLogId::new(ClusterLeaderId::new(1, 1), i));
        let val = encode_bin(&entry).expect("enc");
        wb.put_cf(&log_db.cf, &encode_entry_key(1, i), &val);
    }
    log_db
        .db
        .write(&WriteOptions::default(), wb)
        .expect("write");
    log_db.db.sync_wal().expect("sync_wal");

    g1.truncate_after(Some(ClusterLogId::new(ClusterLeaderId::new(1, 1), 3)))
        .await
        .expect("truncate");
    g1.purge(ClusterLogId::new(ClusterLeaderId::new(1, 1), 1))
        .await
        .expect("purge");

    let state = g1.get_log_state().await.expect("state");
    assert_eq!(state.last_purged_log_id.expect("purged").index(), 1);
    assert_eq!(state.last_log_id.expect("last").index(), 3);
    let got = g1.try_get_log_entries(2..=3).await.expect("range");
    assert_eq!(got.len(), 2);

    drop(g1);
    drop(log_db);
    let reopened = Arc::new(RaftLogDB::open(dir.path(), &cfg, None).expect("reopen"));
    let mut g1_b = reopened.group_log_store(1);
    assert_eq!(g1_b.read_vote().await.expect("vote2"), Some(vote));
    assert_eq!(
        g1_b.get_log_state()
            .await
            .expect("state2")
            .last_log_id
            .expect("last2")
            .index(),
        3
    );
}

#[tokio::test]
async fn clu_log_02_concurrent_cross_group_batch_append_and_cache_read() {
    let dir = tempdir().expect("tmp2");
    let cfg = AiKvConfig::for_testing().cluster;
    let log_db = Arc::new(RaftLogDB::open(dir.path(), &cfg, None).expect("open"));

    let mut handles = Vec::new();
    for gid in 1..=16u64 {
        let mut store = log_db.group_log_store(gid);
        handles.push(tokio::spawn(async move {
            let mut rxs = Vec::new();
            for idx in 1..=10u64 {
                let entry =
                    ClusterEntry::new_blank(ClusterLogId::new(ClusterLeaderId::new(1, 1), idx));
                let (tx, rx) = ClusterTypeConfig::oneshot();
                let cb = IOFlushed::signal(tx);
                store
                    .append(std::iter::once(entry), cb)
                    .await
                    .expect("append");
                rxs.push(rx);
            }
            // 追加返回后应立即命中内存缓存可读
            let hot = store.try_get_log_entries(1..=10).await.expect("hot read");
            assert_eq!(hot.len(), 10);
            for rx in rxs {
                rx.await.expect("cb").expect("io ok");
            }
            let committed = ClusterLogId::new(ClusterLeaderId::new(1, 1), 10);
            store.save_committed(Some(committed)).await.expect("comm");
        }));
    }
    for h in handles {
        h.await.expect("join");
    }
    // 屏障操作确认队列排空并验证重启恢复无空洞
    let mut g1 = log_db.group_log_store(1);
    g1.save_vote(&ClusterVote::new(1, 1))
        .await
        .expect("barrier");
    assert_eq!(
        g1.read_committed()
            .await
            .expect("committed")
            .map(|l| l.index()),
        Some(10)
    );
    drop(g1);
    drop(log_db);

    let reopened = Arc::new(RaftLogDB::open(dir.path(), &cfg, None).expect("reopen"));
    for gid in 1..=16u64 {
        let mut store = reopened.group_log_store(gid);
        let st = store.get_log_state().await.expect("state");
        assert_eq!(st.last_log_id.map(|l| l.index()), Some(10));
        let cold = store.try_get_log_entries(1..=10).await.expect("cold read");
        assert_eq!(cold.len(), 10);
    }
}

#[tokio::test]
async fn clu_log_03_purge_half_open_bound_u64_max_and_group_isolation() {
    let dir = tempdir().expect("tmp3");
    let cfg = AiKvConfig::for_testing().cluster;
    let log_db = Arc::new(RaftLogDB::open(dir.path(), &cfg, None).expect("open"));

    let mut g1 = log_db.group_log_store(1);
    let mut g2 = log_db.group_log_store(2);
    let mut wb = WriteBatch::new();
    for idx in [1u64, 5, 6, u64::MAX] {
        let e1 = ClusterEntry::new_blank(ClusterLogId::new(ClusterLeaderId::new(1, 1), idx));
        wb.put_cf(
            &log_db.cf,
            &encode_entry_key(1, idx),
            &encode_bin(&e1).unwrap(),
        );
    }
    let e2 = ClusterEntry::new_blank(ClusterLogId::new(ClusterLeaderId::new(1, 1), 1));
    wb.put_cf(
        &log_db.cf,
        &encode_entry_key(2, 1),
        &encode_bin(&e2).unwrap(),
    );
    log_db.db.write(&WriteOptions::default(), wb).unwrap();

    // purge(5) 必须删除 idx=5 但保留 idx=6
    g1.purge(ClusterLogId::new(ClusterLeaderId::new(1, 1), 5))
        .await
        .expect("purge 5");
    assert!(g1.try_get_log_entries(1..=5).await.unwrap().is_empty());
    let got6 = g1.try_get_log_entries(6..=6).await.unwrap();
    assert_eq!(got6.len(), 1);
    assert_eq!(got6[0].index(), 6);

    // purge(u64::MAX) 必须清理 u64::MAX 且绝不误删 group 2
    g1.purge(ClusterLogId::new(ClusterLeaderId::new(1, 1), u64::MAX))
        .await
        .expect("purge max");
    assert!(
        g1.try_get_log_entries(0..=u64::MAX)
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(g2.try_get_log_entries(1..=1).await.unwrap().len(), 1);
}

#[test]
fn clu_log_04_bounded_async_backpressure_does_not_deadlock_two_thread_runtime() {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let dir = tempdir().unwrap();
        let cfg = AiKvConfig::for_testing().cluster;
        let log_db = Arc::new(RaftLogDB::open(dir.path(), &cfg, None).unwrap());
        let mut store = log_db.group_log_store(1);
        let mut rxs = Vec::with_capacity(512);
        for idx in 1..=512u64 {
            let entry = ClusterEntry::new_blank(ClusterLogId::new(ClusterLeaderId::new(1, 1), idx));
            let (tx, rx) = ClusterTypeConfig::oneshot();
            store
                .append(std::iter::once(entry), IOFlushed::signal(tx))
                .await
                .unwrap();
            rxs.push(rx);
        }
        for rx in rxs {
            rx.await.unwrap().unwrap();
        }
        assert_eq!(
            store
                .get_log_state()
                .await
                .unwrap()
                .last_log_id
                .map(|l| l.index()),
            Some(512)
        );
    });
}

#[tokio::test]
async fn clu_log_05_appends_inside_coalesce_window_confirm_together() {
    let dir = tempdir().expect("tmp5");
    let mut cfg = AiKvConfig::for_testing().cluster;
    cfg.raft_log_coalesce_ms = 80;
    let log_db = Arc::new(RaftLogDB::open(dir.path(), &cfg, None).expect("open"));
    let mut store = log_db.group_log_store(1);

    let (tx1, mut rx1) = ClusterTypeConfig::oneshot();
    let started = std::time::Instant::now();
    store
        .append(
            std::iter::once(ClusterEntry::new_blank(ClusterLogId::new(
                ClusterLeaderId::new(1, 1),
                1,
            ))),
            IOFlushed::signal(tx1),
        )
        .await
        .expect("append 1");

    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    assert!(
        rx1.try_recv().is_err(),
        "首条追加在合批窗口结束前不能单独确认"
    );

    let (tx2, rx2) = ClusterTypeConfig::oneshot();
    store
        .append(
            std::iter::once(ClusterEntry::new_blank(ClusterLogId::new(
                ClusterLeaderId::new(1, 1),
                2,
            ))),
            IOFlushed::signal(tx2),
        )
        .await
        .expect("append 2");

    rx1.await.expect("cb1").expect("io1");
    rx2.await.expect("cb2").expect("io2");
    let elapsed = started.elapsed();
    assert!(
        elapsed >= std::time::Duration::from_millis(80),
        "合批窗口应保持到 {elapsed:?}"
    );

    let got = store.try_get_log_entries(1..=2).await.expect("read");
    assert_eq!(got.len(), 2);
    assert_eq!(got[0].index(), 1);
    assert_eq!(got[1].index(), 2);
}

#[tokio::test]
async fn clu_log_06_barrier_does_not_wait_out_coalesce_window() {
    let dir = tempdir().expect("tmp6");
    let mut cfg = AiKvConfig::for_testing().cluster;
    cfg.raft_log_coalesce_ms = 80;
    let log_db = Arc::new(RaftLogDB::open(dir.path(), &cfg, None).expect("open"));
    let mut store = log_db.group_log_store(1);

    let (tx1, rx1) = ClusterTypeConfig::oneshot();
    let started = std::time::Instant::now();
    store
        .append(
            std::iter::once(ClusterEntry::new_blank(ClusterLogId::new(
                ClusterLeaderId::new(1, 1),
                1,
            ))),
            IOFlushed::signal(tx1),
        )
        .await
        .expect("append 1");

    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    store
        .truncate_after(Some(ClusterLogId::new(ClusterLeaderId::new(1, 1), 1)))
        .await
        .expect("truncate");
    rx1.await.expect("cb1").expect("io1");
    let elapsed = started.elapsed();
    assert!(
        elapsed < std::time::Duration::from_millis(60),
        "屏障不应等到合批窗口结束, 实际 {elapsed:?}"
    );

    let got = store.try_get_log_entries(1..=1).await.expect("read");
    assert_eq!(got.len(), 1);
    assert_eq!(got[0].index(), 1);
}

#[test]
fn raft_log_db_metrics_snapshot_reflects_writes() {
    let dir = tempfile::tempdir().expect("tmp");
    let cfg = crate::common::AiKvConfig::for_testing().cluster;
    let log_db =
        crate::cluster::raft_log_db::RaftLogDB::open(dir.path(), &cfg, None).expect("open");
    let m = log_db.metrics_snapshot();
    assert!(!m.storage.column_families.is_empty());
    assert!(m.block_cache_usage_bytes <= cfg.raft_block_cache_bytes);
}

#[tokio::test]
async fn clu_log_07_microsecond_coalesce_async_sync_log_and_nonblocking_purge() {
    let dir = tempdir().expect("tmp7");
    let mut cfg = AiKvConfig::for_testing().cluster;
    cfg.raft_log_coalesce_us = 3_000;
    cfg.raft_sync_log = false;

    let log_db = Arc::new(RaftLogDB::open(dir.path(), &cfg, None).expect("open"));
    let mut g1 = log_db.group_log_store(1);
    let mut g2 = log_db.group_log_store(2);

    let mut rxs = Vec::new();
    for idx in 1..=20u64 {
        let e1 = ClusterEntry::new_blank(ClusterLogId::new(ClusterLeaderId::new(1, 1), idx));
        let (tx1, rx1) = ClusterTypeConfig::oneshot();
        g1.append(std::iter::once(e1), IOFlushed::signal(tx1))
            .await
            .expect("g1 append");
        rxs.push(rx1);

        let e2 = ClusterEntry::new_blank(ClusterLogId::new(ClusterLeaderId::new(1, 1), idx));
        let (tx2, rx2) = ClusterTypeConfig::oneshot();
        g2.append(std::iter::once(e2), IOFlushed::signal(tx2))
            .await
            .expect("g2 append");
        rxs.push(rx2);
    }
    for rx in rxs {
        rx.await.expect("cb").expect("io ok");
    }
    g1.save_committed(Some(ClusterLogId::new(ClusterLeaderId::new(1, 1), 20)))
        .await
        .expect("save committed g1");

    // Purge g1 到 index=10 并立即向 g2 追加 index=21, 验证 purge 同步提交墓碑且不阻塞其它组
    g1.purge(ClusterLogId::new(ClusterLeaderId::new(1, 1), 10))
        .await
        .expect("purge g1");
    let (tx21, rx21) = ClusterTypeConfig::oneshot();
    g2.append(
        std::iter::once(ClusterEntry::new_blank(ClusterLogId::new(
            ClusterLeaderId::new(1, 1),
            21,
        ))),
        IOFlushed::signal(tx21),
    )
    .await
    .expect("g2 append 21");
    rx21.await.expect("cb21").expect("io21");

    assert!(
        g1.try_get_log_entries(1..=10)
            .await
            .expect("purged")
            .is_empty()
    );
    assert_eq!(
        g1.try_get_log_entries(11..=20).await.expect("kept").len(),
        10
    );

    drop(g1);
    drop(g2);
    drop(log_db);

    let reopened = Arc::new(RaftLogDB::open(dir.path(), &cfg, None).expect("reopen"));
    let mut g1_r = reopened.group_log_store(1);
    let mut g2_r = reopened.group_log_store(2);
    assert_eq!(
        g1_r.read_committed()
            .await
            .expect("comm")
            .map(|l| l.index()),
        Some(20)
    );
    assert_eq!(
        g1_r.get_log_state()
            .await
            .expect("st1")
            .last_log_id
            .map(|l| l.index()),
        Some(20)
    );
    assert_eq!(
        g2_r.get_log_state()
            .await
            .expect("st2")
            .last_log_id
            .map(|l| l.index()),
        Some(21)
    );
}

#[tokio::test]
async fn clu_log_08_purge_meta_watermark_remains_monotonic() {
    let dir = tempdir().expect("tmp8");
    let cfg = AiKvConfig::for_testing().cluster;
    let log_db = Arc::new(RaftLogDB::open(dir.path(), &cfg, None).expect("open"));
    let mut g1 = log_db.group_log_store(1);
    for idx in 1..=20u64 {
        let entry = ClusterEntry::new_blank(ClusterLogId::new(ClusterLeaderId::new(1, 1), idx));
        let (tx, rx) = ClusterTypeConfig::oneshot();
        g1.append(std::iter::once(entry), IOFlushed::signal(tx))
            .await
            .expect("append");
        rx.await.expect("cb").expect("io ok");
    }
    g1.purge(ClusterLogId::new(ClusterLeaderId::new(1, 1), 10))
        .await
        .expect("purge 10");
    g1.purge(ClusterLogId::new(ClusterLeaderId::new(1, 1), 5))
        .await
        .expect("stale lower purge");
    let state = g1.get_log_state().await.expect("state");
    assert_eq!(
        state.last_purged_log_id.map(|id| id.index()),
        Some(10),
        "out-of-order lower purge must not regress TAG_PURGED"
    );
    assert_eq!(
        g1.try_get_log_entries(11..=20).await.expect("kept").len(),
        10
    );
}

#[tokio::test]
async fn clu_log_09_stale_deferred_purge_after_group_remove_is_ignored() {
    let dir = tempdir().expect("tmp9");
    let cfg = AiKvConfig::for_testing().cluster;
    let log_db = Arc::new(RaftLogDB::open(dir.path(), &cfg, None).expect("open"));
    let mut g1_old = log_db.group_log_store(1);
    let entry = ClusterEntry::new_blank(ClusterLogId::new(ClusterLeaderId::new(1, 1), 5));
    let (tx, rx) = ClusterTypeConfig::oneshot();
    g1_old
        .append(std::iter::once(entry), IOFlushed::signal(tx))
        .await
        .expect("append");
    rx.await.expect("cb").expect("io ok");
    log_db.purge_group_all(1).await.expect("remove group all");
    g1_old
        .purge(ClusterLogId::new(ClusterLeaderId::new(1, 1), 5))
        .await
        .expect("stale purge skipped");
    let raw = log_db
        .db
        .get_cf(
            &ReadOptions::default(),
            &log_db.cf,
            &encode_meta_key(1, TAG_PURGED),
        )
        .expect("read purged meta");
    assert!(
        raw.is_none(),
        "stale cache purge must not recreate TAG_PURGED"
    );
}

#[tokio::test]
async fn clu_log_10_coalesced_signal_callbacks_all_complete_and_persist() {
    let dir = tempfile::tempdir().expect("tmp10");
    let mut cfg = crate::common::AiKvConfig::for_testing().cluster;
    cfg.raft_log_coalesce_us = 20_000;
    let log_db = Arc::new(RaftLogDB::open(dir.path(), &cfg, None).expect("open"));
    let mut g1 = log_db.group_log_store(1);
    let mut rxs = Vec::new();
    for idx in 1..=8u64 {
        let entry = ClusterEntry::new_blank(ClusterLogId::new(ClusterLeaderId::new(1, 1), idx));
        let (tx, rx) = ClusterTypeConfig::oneshot();
        g1.append(std::iter::once(entry), IOFlushed::signal(tx))
            .await
            .expect("append");
        rxs.push(rx);
    }
    for rx in rxs {
        rx.await.expect("signal callback").expect("io ok");
    }
    g1.save_committed(Some(ClusterLogId::new(ClusterLeaderId::new(1, 1), 8)))
        .await
        .expect("commit");
    g1.save_vote(&ClusterVote::new(1, 1))
        .await
        .expect("barrier");
    drop(g1);
    drop(log_db);

    let reopened = Arc::new(RaftLogDB::open(dir.path(), &cfg, None).expect("reopen"));
    let mut g1_r = reopened.group_log_store(1);
    assert_eq!(
        g1_r.get_log_state()
            .await
            .expect("state")
            .last_log_id
            .map(|l| l.index()),
        Some(8)
    );
    assert_eq!(
        g1_r.read_committed()
            .await
            .expect("committed")
            .map(|l| l.index()),
        Some(8)
    );
    assert_eq!(
        g1_r.try_get_log_entries(1..=8)
            .await
            .expect("entries")
            .len(),
        8
    );
}

#[test]
fn raft_log_db_sst_keeps_lz4_and_disables_bloom_filter() {
    let dir = tempdir().expect("tmp");
    let cfg = AiKvConfig::for_testing().cluster;
    let log_db = RaftLogDB::open(dir.path(), &cfg, None).expect("open");
    let mut wb = WriteBatch::new();
    for idx in 1..=64u64 {
        let entry = ClusterEntry::new_blank(ClusterLogId::new(ClusterLeaderId::new(1, 1), idx));
        wb.put_cf(
            &log_db.cf,
            &encode_entry_key(1, idx),
            &encode_bin(&entry).expect("encode"),
        );
    }
    log_db
        .db
        .write(&WriteOptions::default(), wb)
        .expect("write");
    log_db.flush().expect("flush");

    let sst_paths: Vec<_> = std::fs::read_dir(dir.path())
        .expect("read dir")
        .filter_map(|entry| entry.ok().map(|e| e.path()))
        .filter(|path| path.extension().is_some_and(|ext| ext == "sst"))
        .collect();
    assert!(!sst_paths.is_empty(), "flush must produce at least one SST");
    for path in sst_paths {
        let reader = SSTableReader::open(
            &PosixFs,
            &path,
            SSTableOpenOptions {
                filter_policy: None,
                ..SSTableOpenOptions::default()
            },
        )
        .expect("open sst");
        let props = reader.properties();
        assert_eq!(props.compression_name, "lz4");
        assert!(props.filter_policy_name.is_empty());
        assert_eq!(props.filter_size, 0);
    }
}
