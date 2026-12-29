//! `NodeSharedWal` 白盒测试: 多组合批单文件, `META_GROUP_ID` 强刷, CRC 撕裂恢复,
//! 跨段 `TruncateAfter`, 长尾重写防旧段泄漏与 `DurableApplyBarrier` 延迟裁剪兼容.

use std::fs::OpenOptions;
use std::io::{Seek, SeekFrom, Write};
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use tempfile::TempDir;

use super::{NodeSharedWal, WalEntry, WalWriteOp};
use crate::cluster::durable_barrier::DurableApplyBarrier;
use crate::cluster::shared_wal_io::{WalHardState, WalRecordKind, list_segments};
use crate::cluster::types::META_GROUP_ID;
use crate::common::AiKvConfig;
use crate::storage::{CfKind, DataDB, StorageBatch, StorageOp, StoreView};

fn entry(kind: WalRecordKind, index: u64, term: u64, node: u64, payload: &[u8]) -> WalEntry {
    WalEntry {
        kind,
        index,
        term,
        leader_node: node,
        payload: Bytes::copy_from_slice(payload),
    }
}

#[test]
fn shared_wal_16_groups_single_file_meta_forced_sync_and_async_sync() {
    let dir = TempDir::new().expect("tmp");
    let wal = NodeSharedWal::open(dir.path(), false, 20, 4 * 1024 * 1024, None).expect("open wal");

    // 16 个 DataGroup 批量写入 -> 仅 1 个共享预零段文件
    let mut ops = Vec::new();
    for gid in 1..=16u64 {
        ops.push(WalWriteOp::AppendEntries {
            group_id: gid,
            entries: vec![entry(
                WalRecordKind::EntryNormal,
                1,
                1,
                1,
                format!("payload-{gid}").as_bytes(),
            )],
        });
    }
    wal.append_batch(&ops, false).expect("append 16 groups");
    assert_eq!(wal.segment_file_count(), 1, "all 16 groups share 1 segment");
    let m1 = wal.metrics_snapshot();
    assert_eq!(m1.unsynced_batches, 1);
    assert_eq!(m1.meta_forced_syncs, 0);

    // 写入 META_GROUP_ID -> 即使 sync_log=false 也必须强制 sync_data
    wal.append_batch(
        &[WalWriteOp::AppendEntries {
            group_id: META_GROUP_ID,
            entries: vec![entry(WalRecordKind::EntryNormal, 1, 1, 1, b"meta-init")],
        }],
        false,
    )
    .expect("append meta");
    let m2 = wal.metrics_snapshot();
    assert_eq!(m2.meta_forced_syncs, 1);

    // 再写一笔非同步数据并等待后台周期 sync_data 触发
    wal.append_batch(
        &[WalWriteOp::AppendEntries {
            group_id: 1,
            entries: vec![entry(WalRecordKind::EntryNormal, 2, 1, 1, b"data-2")],
        }],
        false,
    )
    .expect("append unsynced");
    std::thread::sleep(Duration::from_millis(80));
    let m3 = wal.metrics_snapshot();
    assert!(
        m3.async_sync_count >= 1 && m3.async_sync_failures == 0,
        "expected async_sync_count >= 1, got {m3:?}"
    );
    drop(wal);

    // 重开验证 16 组 + META 全部完整
    let reopened =
        NodeSharedWal::open(dir.path(), false, 0, 4 * 1024 * 1024, None).expect("reopen");
    assert_eq!(
        reopened
            .read_entries(META_GROUP_ID, 1, 1)
            .expect("read meta")[0]
            .payload
            .as_ref(),
        b"meta-init"
    );
    for gid in 1..=16u64 {
        let got = reopened.read_entries(gid, 1, 1).expect("read g");
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].payload.as_ref(), format!("payload-{gid}").as_bytes());
    }
    assert_eq!(
        reopened.read_entries(1, 2, 2).expect("read g1#2")[0]
            .payload
            .as_ref(),
        b"data-2"
    );
}

#[test]
fn shared_wal_crc_torn_tail_recovery_and_cross_segment_truncate() {
    let dir = TempDir::new().expect("tmp");
    let wal = NodeSharedWal::open_with_limits(dir.path(), true, 0, 4096, 2, None).expect("open");

    let big = vec![b'x'; 1200];
    for i in 1..=5u64 {
        wal.append_batch(
            &[WalWriteOp::AppendEntries {
                group_id: 1,
                entries: vec![entry(WalRecordKind::EntryNormal, i, 1, 1, &big)],
            }],
            false,
        )
        .expect("append");
    }
    // 跨段截断至 index = 2
    wal.append_batch(
        &[WalWriteOp::TruncateAfter {
            group_id: 1,
            last_kept_index: 2,
        }],
        true,
    )
    .expect("truncate");
    wal.append_batch(
        &[WalWriteOp::AppendEntries {
            group_id: 1,
            entries: vec![entry(WalRecordKind::EntryNormal, 3, 2, 2, b"after-trunc")],
        }],
        true,
    )
    .expect("append after trunc");
    drop(wal);

    // 向最新活跃段末尾注入坏魔数/撕裂字节
    let segs = list_segments(dir.path()).expect("segs");
    let last_path = &segs.last().expect("last seg").1;
    let mut f = OpenOptions::new()
        .read(true)
        .write(true)
        .open(last_path)
        .expect("open last");
    let end = f.seek(SeekFrom::End(-32)).expect("seek");
    f.seek(SeekFrom::Start(end)).expect("seek start");
    f.write_all(b"AWL1\xff\xff\xff\xffcorrupt_tail")
        .expect("corrupt");
    f.sync_all().expect("sync corrupt");
    drop(f);

    let r = NodeSharedWal::open_with_limits(dir.path(), true, 0, 4096, 2, None).expect("reopen");
    assert_eq!(r.log_bounds(1).2, 3);
    assert_eq!(r.term_of(1, 3), Some(2));
    assert_eq!(
        r.read_entries(1, 1, 3).expect("read").len(),
        3,
        "entries 1..=3 must survive truncate and torn tail recovery"
    );
    assert_eq!(
        r.read_entries(1, 3, 3).expect("read 3")[0].payload.as_ref(),
        b"after-trunc"
    );
}

#[test]
fn shared_wal_long_tail_rewrite_prevents_unbounded_segment_growth() {
    let dir = TempDir::new().expect("tmp");
    // 小段上限 + 最多保留 2 个闭段, 验证低频 MetaRaft 钉住旧段时触发重写卸载
    let wal = NodeSharedWal::open_with_limits(dir.path(), true, 0, 2048, 2, None).expect("open");

    let meta_hs = WalHardState {
        vote_term: 3,
        vote_node: 1,
        vote_committed: true,
        committed_index: 1,
        committed_term: 3,
        committed_node: 1,
    };
    wal.append_batch(
        &[
            WalWriteOp::AppendEntries {
                group_id: META_GROUP_ID,
                entries: vec![entry(WalRecordKind::EntryNormal, 1, 3, 1, b"meta-pinned")],
            },
            WalWriteOp::SaveHardState {
                group_id: META_GROUP_ID,
                state: meta_hs,
                force_sync: true,
            },
        ],
        true,
    )
    .expect("meta pin");

    let big = vec![b'z'; 900];
    for i in 1..=20u64 {
        wal.append_batch(
            &[WalWriteOp::AppendEntries {
                group_id: 2,
                entries: vec![entry(WalRecordKind::EntryNormal, i, 1, 1, &big)],
            }],
            false,
        )
        .expect("data append");
        if i % 2 == 0 {
            wal.append_batch(
                &[WalWriteOp::Purge {
                    group_id: 2,
                    purged_index: i.saturating_sub(1),
                    purged_term: 1,
                    purged_leader_node: 1,
                }],
                true,
            )
            .expect("data purge");
        }
    }
    let m = wal.metrics_snapshot();
    assert!(
        m.sealed_segments <= 2,
        "sealed segments must stay bounded, got {}",
        m.sealed_segments
    );
    assert!(m.segments_compacted >= 1, "expected rewrite compaction");
    assert!(m.segments_unlinked >= 1, "expected old segment unlink");
    drop(wal);

    let r = NodeSharedWal::open_with_limits(dir.path(), true, 0, 2048, 2, None).expect("reopen");
    assert_eq!(r.hard_state(META_GROUP_ID), meta_hs);
    assert_eq!(
        r.read_entries(META_GROUP_ID, 1, 1).expect("read meta")[0]
            .payload
            .as_ref(),
        b"meta-pinned"
    );
    assert_eq!(r.log_bounds(2).2, 20);
}

#[test]
fn shared_wal_durable_apply_barrier_deferred_purge_and_reopen() {
    let db_dir = TempDir::new().expect("db tmp");
    let wal_dir = TempDir::new().expect("wal tmp");
    let cfg = AiKvConfig::for_testing();
    let db = Arc::new(DataDB::open_with_wal_mode(db_dir.path(), &cfg.storage, true).expect("open"));
    let barrier = DurableApplyBarrier::new(Arc::clone(&db), true);
    let wal = Arc::new(
        NodeSharedWal::open(wal_dir.path(), false, 0, 64 * 1024, Some(barrier.clone()))
            .expect("open wal"),
    );

    wal.append_batch(
        &[WalWriteOp::AppendEntries {
            group_id: 1,
            entries: vec![
                entry(WalRecordKind::EntryNormal, 1, 1, 1, b"e1"),
                entry(WalRecordKind::EntryNormal, 2, 1, 1, b"e2"),
            ],
        }],
        false,
    )
    .expect("append");

    let mut batch = StorageBatch::new();
    batch.push(StorageOp::Put {
        cf: CfKind::Meta,
        key: b"k1".to_vec(),
        value: b"v1".to_vec(),
    });
    db.apply_batch(&batch, false).expect("apply");
    let applied_id = crate::cluster::types::BarrierLogId::new(1, 1, 1);
    barrier.note_group_applied(1, Some(applied_id));
    wal.purge_group_with_barrier(1, 1, 1, 1)
        .expect("deferred purge");

    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    while wal.log_bounds(1).0 < 1 && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(wal.log_bounds(1).0, 1);
    drop(wal);
    drop(barrier);
    drop(db);

    let db_r = DataDB::open_with_wal_mode(db_dir.path(), &cfg.storage, true).expect("reopen db");
    assert_eq!(
        db_r.get_pinned(CfKind::Meta, b"k1")
            .expect("get")
            .as_deref(),
        Some(b"v1".as_slice())
    );
    let wal_r = NodeSharedWal::open(wal_dir.path(), false, 0, 64 * 1024, None).expect("reopen wal");
    assert_eq!(wal_r.log_bounds(1).0, 1);
    assert_eq!(wal_r.log_bounds(1).2, 2);
}
