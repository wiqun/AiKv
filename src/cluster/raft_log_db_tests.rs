//! `RaftLogDB` 单元测试 (`CLU-LOG-01` ~ `CLU-LOG-02`).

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
