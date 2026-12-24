use std::collections::{BTreeMap, BTreeSet};

use openraft::vote::RaftLeaderId;
use tempfile::tempdir;

use super::*;
use crate::cluster::route::RouteSnapshot;
use crate::cluster::snapshot_transfer::{
    CommittedTransfer, MigrationPushReq, file_len_and_crc32c, push_migration_files,
};
use crate::cluster::types::{ClusterLeaderId, NodeEndpoint};
use crate::codec::{MetaValue, encode_meta_key};
use crate::common::{AiKvConfig, key_slot};
use crate::storage::export_slot_range_to_ssts;

#[tokio::test]
async fn snapshot_builder_freezes_db_view_against_concurrent_writes_regression() {
    let dir = tempdir().unwrap();
    let snap_dir = tempdir().unwrap();
    let cfg = AiKvConfig::for_testing().storage;
    let db = Arc::new(DataDB::open(dir.path(), &cfg).unwrap());
    let mut nodes = BTreeMap::new();
    nodes.insert(
        1,
        NodeEndpoint {
            node_id: 1,
            client_addr: "127.0.0.1:7001".into(),
            raft_addr: "127.0.0.1:17001".into(),
        },
    );
    let route = RouteSnapshot::new_uniform(nodes, 1);
    let route_store = RouteStore::new(route);
    let fence = Arc::new(SlotOwnerFence::new());
    let receiver = Arc::new(SnapshotReceiver::new(snap_dir.path().to_path_buf()));
    let pool = Arc::new(RpcClientPool::new(
        Duration::from_secs(1),
        Duration::from_secs(1),
    ));

    let mut sm = DataStateMachine::open(
        1,
        1,
        Arc::clone(&db),
        route_store,
        fence,
        snap_dir.path().to_path_buf(),
        receiver,
        pool,
    )
    .unwrap();

    let k1 = b"{snap_race}:before";
    let k2 = b"{snap_race}:after";
    let mut b1 = StorageBatch::new();
    b1.push(StorageOp::Put {
        cf: CfKind::Meta,
        key: encode_meta_key(k1),
        value: MetaValue::InlineString {
            expire_ms: 0,
            data: b"v1".to_vec(),
        }
        .encode(),
    });
    db.apply_batch(&b1, true).unwrap();

    // 在同步阶段获取 SnapshotBuilder 后立即写入 k2
    let mut builder = sm.get_snapshot_builder().await;
    let mut b2 = StorageBatch::new();
    b2.push(StorageOp::Put {
        cf: CfKind::Meta,
        key: encode_meta_key(k2),
        value: MetaValue::InlineString {
            expire_ms: 0,
            data: b"v2".to_vec(),
        }
        .encode(),
    });
    db.apply_batch(&b2, true).unwrap();

    let snap = builder.build_snapshot().await.unwrap();
    let StagedSnapshot::DataDir(dir_ref) = snap.snapshot else {
        panic!("expected DataDir");
    };

    // 将导出的快照安装到全新空库, 验证仅含 k1 不含 k2
    let dst_dir = tempdir().unwrap();
    let dst = DataDB::open(dst_dir.path(), &cfg).unwrap();
    install_staged_dir(
        &dst,
        &dir_ref,
        data_meta_key(1),
        vec![1, 2, 3],
        data_membership_key(1),
        vec![4, 5, 6],
    )
    .unwrap();
    let _ = key_slot(k1);
    assert!(
        dst.get_pinned(CfKind::Meta, &encode_meta_key(k1))
            .unwrap()
            .is_some()
    );
    assert_eq!(
        dst.get_pinned(CfKind::Meta, &encode_meta_key(k2)).unwrap(),
        None
    );
}

#[tokio::test]
async fn apply_install_slot_range_fetches_missing_staged_sst_without_fatal() {
    let leader_dir = tempdir().unwrap();
    let follower_dir = tempdir().unwrap();
    let snap_dir = tempdir().unwrap();
    let cfg = AiKvConfig::for_testing().storage;

    let leader_db = Arc::new(DataDB::open(leader_dir.path(), &cfg).unwrap());
    let follower_db = Arc::new(DataDB::open(follower_dir.path(), &cfg).unwrap());
    let key = b"{fetch_mig}:k1";
    let slot = key_slot(key);
    let mut batch = StorageBatch::new();
    batch.push(StorageOp::Put {
        cf: CfKind::Meta,
        key: encode_meta_key(key),
        value: MetaValue::InlineString {
            expire_ms: 0,
            data: b"fetched_val".to_vec(),
        }
        .encode(),
    });
    leader_db.apply_batch(&batch, true).unwrap();

    let export_dir = snap_dir.path().join("leader-export");
    let exported = export_slot_range_to_ssts(&leader_db, slot, slot + 1, &export_dir).unwrap();
    let meta_path = exported.meta_sst.expect("meta sst");
    let flat_name = format!("r_{slot}_{}_meta.sst", slot + 1);
    let flat_path = export_dir.join(&flat_name);
    std::fs::rename(&meta_path, &flat_path).unwrap();
    let (_, meta_crc) = file_len_and_crc32c(&flat_path).unwrap();
    let staged_ranges = vec![StagedRangeFiles {
        slot_start: slot,
        slot_end: slot + 1,
        meta_file: Some((flat_name.clone(), meta_crc)),
        subkey_file: None,
    }];

    let follower_receiver = Arc::new(SnapshotReceiver::new(snap_dir.path().join("follower-recv")));
    let follower_pool = Arc::new(RpcClientPool::new(
        Duration::from_secs(2),
        Duration::from_secs(5),
    ));
    let leader_pool = Arc::new(RpcClientPool::new(
        Duration::from_secs(2),
        Duration::from_secs(5),
    ));

    let f_rec_c = Arc::clone(&follower_receiver);
    let follower_srv = crate::cluster::rpc::RpcServer::start(
        "127.0.0.1:0",
        Arc::new(move |req| {
            let r = Arc::clone(&f_rec_c);
            Box::pin(async move {
                match req {
                    RpcRequest::SnapshotBegin(h) => {
                        RpcResponse::SnapshotAck(r.begin(h).map_err(|e| e.to_string()))
                    }
                    RpcRequest::SnapshotChunk {
                        transfer_id,
                        file_name,
                        offset,
                        data,
                        crc32c,
                    } => RpcResponse::SnapshotAck(
                        r.write_chunk(transfer_id, &file_name, offset, &data, crc32c)
                            .map_err(|e| e.to_string()),
                    ),
                    RpcRequest::SnapshotCommit { transfer_id } => match r.commit(transfer_id) {
                        Ok(CommittedTransfer::Migration) => {
                            RpcResponse::SnapshotCommitMigration(Ok(()))
                        }
                        Ok(_) => RpcResponse::Err("unexpected".into()),
                        Err(e) => RpcResponse::SnapshotCommitMigration(Err(e.to_string())),
                    },
                    _ => RpcResponse::Err("unexpected".into()),
                }
            })
        }),
    )
    .await
    .unwrap();

    let l_pool_c = Arc::clone(&leader_pool);
    let exp_dir_c = export_dir.clone();
    let sr_c = staged_ranges.clone();
    let leader_srv = crate::cluster::rpc::RpcServer::start(
        "127.0.0.1:0",
        Arc::new(move |req| {
            let p = Arc::clone(&l_pool_c);
            let d = exp_dir_c.clone();
            let sr = sr_c.clone();
            Box::pin(async move {
                match req {
                    RpcRequest::FetchMigrationSst {
                        group_id,
                        transfer_id,
                        slot_start,
                        slot_end,
                        target_node,
                    } => {
                        let res = push_migration_files(
                            &p,
                            MigrationPushReq {
                                target: target_node,
                                group_id,
                                migration_version: 1,
                                slot_start,
                                slot_end,
                                transfer_id,
                                dir: &d,
                                ranges: &sr,
                            },
                        )
                        .await
                        .map_err(|e| e.to_string());
                        RpcResponse::FetchMigrationSst(res)
                    }
                    _ => RpcResponse::Err("unexpected".into()),
                }
            })
        }),
    )
    .await
    .unwrap();

    let f_ep = NodeEndpoint {
        node_id: 2,
        client_addr: follower_srv.local_addr().to_string(),
        raft_addr: follower_srv.local_addr().to_string(),
    };
    let l_ep = NodeEndpoint {
        node_id: 1,
        client_addr: leader_srv.local_addr().to_string(),
        raft_addr: leader_srv.local_addr().to_string(),
    };
    follower_pool.register_peers(&[l_ep.clone(), f_ep.clone()]);
    leader_pool.register_peers(&[l_ep.clone(), f_ep.clone()]);

    let mut nodes = BTreeMap::new();
    nodes.insert(1, l_ep);
    nodes.insert(2, f_ep);
    let route_store = RouteStore::new(RouteSnapshot::new_uniform(nodes, 1));
    let fence = Arc::new(SlotOwnerFence::new());
    let mut follower_sm = DataStateMachine::open(
        2,
        1,
        Arc::clone(&follower_db),
        route_store,
        fence,
        snap_dir.path().to_path_buf(),
        follower_receiver,
        Arc::clone(&follower_pool),
    )
    .unwrap();

    let entry = openraft::Entry {
        log_id: ClusterLogId::new(ClusterLeaderId::new(1, 1), 1),
        payload: EntryPayload::Normal(RaftPayload::InstallSlotRange {
            migration_version: 2,
            manifest: StagedMigrationManifest {
                slot_start: slot,
                slot_end: slot + 1,
                transfer_id: 7777,
                leader_hint: 1,
                meta_file: Some((flat_name, meta_crc)),
                subkey_file: None,
            },
        }),
    };
    follower_sm
        .apply(futures_util::stream::iter(vec![Ok((entry, None))]))
        .await
        .expect("apply must recover missing staged files via FetchMigrationSst");

    assert!(
        follower_db
            .get_pinned(CfKind::Meta, &encode_meta_key(key))
            .unwrap()
            .is_some()
    );

    follower_pool.shutdown();
    leader_pool.shutdown();
    follower_srv.shutdown().await;
    leader_srv.shutdown().await;
}

#[tokio::test]
async fn data_sm_no_wal_apply_survives_reopen_after_durable_barrier() {
    use crate::cluster::durable_barrier::DurableApplyBarrier;

    let dir = tempdir().unwrap();
    let snap_dir = tempdir().unwrap();
    let cfg = AiKvConfig::for_testing().storage;
    let db = Arc::new(DataDB::open_with_wal_mode(dir.path(), &cfg, true).unwrap());
    let mut nodes = BTreeMap::new();
    nodes.insert(
        1,
        NodeEndpoint {
            node_id: 1,
            client_addr: "127.0.0.1:7001".into(),
            raft_addr: "127.0.0.1:17001".into(),
        },
    );
    let route = RouteSnapshot::new_uniform(nodes, 1);
    let route_store = RouteStore::new(route.clone());
    let fence = Arc::new(SlotOwnerFence::new());
    fence.sync_from_route(&route);
    let receiver = Arc::new(SnapshotReceiver::new(snap_dir.path().to_path_buf()));
    let pool = Arc::new(RpcClientPool::new(
        Duration::from_secs(1),
        Duration::from_secs(1),
    ));
    let barrier = DurableApplyBarrier::new(Arc::clone(&db), true);
    let mut sm = DataStateMachine::open_with_barrier(
        1,
        1,
        Arc::clone(&db),
        route_store.clone(),
        Arc::clone(&fence),
        snap_dir.path().to_path_buf(),
        Arc::clone(&receiver),
        Arc::clone(&pool),
        Some(barrier.clone()),
    )
    .unwrap();

    let key = b"{nowal_sm}:k1";
    let log_id = ClusterLogId::new(ClusterLeaderId::new(1, 1), 9);
    let mut batch = StorageBatch::new();
    batch.push(StorageOp::Put {
        cf: CfKind::Meta,
        key: encode_meta_key(key),
        value: MetaValue::InlineString {
            expire_ms: 0,
            data: b"wal-free".to_vec(),
        }
        .encode(),
    });
    let entry = openraft::Entry {
        log_id,
        payload: EntryPayload::Normal(RaftPayload::DataBatch(batch.encode_bytes())),
    };
    sm.apply(futures_util::stream::iter(vec![Ok((entry, None))]))
        .await
        .expect("apply no-wal batch");
    assert_eq!(
        db.statistics_snapshot().wal_written_bytes,
        0,
        "DataSM apply must not write local DataDB WAL"
    );
    // 未触发持久化屏障前, RaftMetaCF 位点不应因普通 apply 被刷盘到独立 SST;
    // 触发屏障后数据与位点一并持久化.
    barrier
        .flush_group_until(1, log_id.index())
        .expect("flush durable barrier");
    drop(sm);
    drop(barrier);
    drop(db);

    let reopened = Arc::new(DataDB::open_with_wal_mode(dir.path(), &cfg, true).unwrap());
    let barrier2 = DurableApplyBarrier::new(Arc::clone(&reopened), true);
    let mut reopened_sm = DataStateMachine::open_with_barrier(
        1,
        1,
        Arc::clone(&reopened),
        route_store,
        fence,
        snap_dir.path().to_path_buf(),
        receiver,
        pool,
        Some(barrier2),
    )
    .unwrap();
    let (applied, _) = reopened_sm.applied_state().await.unwrap();
    assert_eq!(applied.map(|id| id.index()), Some(9));
    assert_eq!(
        reopened
            .get_pinned(CfKind::Meta, &encode_meta_key(key))
            .unwrap(),
        Some(Bytes::from(
            MetaValue::InlineString {
                expire_ms: 0,
                data: b"wal-free".to_vec(),
            }
            .encode()
        ))
    );
}

#[tokio::test]
async fn data_sm_cluster_apply_invalidates_enabled_hot_cache() {
    let dir = tempdir().unwrap();
    let snap_dir = tempdir().unwrap();
    let mut cfg = AiKvConfig::for_testing().storage;
    cfg.hot_cache_bytes = 64 * 1024;
    cfg.hot_cache_max_entry_bytes = 4096;
    let db = Arc::new(DataDB::open(dir.path(), &cfg).unwrap());
    let mut nodes = BTreeMap::new();
    nodes.insert(
        1,
        NodeEndpoint {
            node_id: 1,
            client_addr: "127.0.0.1:7001".into(),
            raft_addr: "127.0.0.1:17001".into(),
        },
    );
    let route = RouteSnapshot::new_uniform(nodes, 1);
    let route_store = RouteStore::new(route.clone());
    let fence = Arc::new(SlotOwnerFence::new());
    fence.sync_from_route(&route);
    let receiver = Arc::new(SnapshotReceiver::new(snap_dir.path().to_path_buf()));
    let pool = Arc::new(RpcClientPool::new(
        Duration::from_secs(1),
        Duration::from_secs(1),
    ));
    let mut sm = DataStateMachine::open(
        1,
        1,
        Arc::clone(&db),
        route_store,
        fence,
        snap_dir.path().to_path_buf(),
        receiver,
        pool,
    )
    .unwrap();
    let key = encode_meta_key(b"{cache_apply}:k1");
    let make_batch = |val: &[u8]| {
        let mut batch = StorageBatch::new();
        batch.push(StorageOp::Put {
            cf: CfKind::Meta,
            key: key.clone(),
            value: MetaValue::InlineString {
                expire_ms: 0,
                data: val.to_vec(),
            }
            .encode(),
        });
        batch
    };
    let entry1 = openraft::Entry {
        log_id: ClusterLogId::new(ClusterLeaderId::new(1, 1), 1),
        payload: EntryPayload::Normal(RaftPayload::DataBatch(make_batch(b"v1").encode_bytes())),
    };
    sm.apply(futures_util::stream::iter(vec![Ok((entry1, None))]))
        .await
        .expect("apply v1");
    // 预热缓存并确认命中
    let first = db
        .get_pinned(CfKind::Meta, &key)
        .expect("get miss")
        .expect("present");
    let second = db
        .get_pinned(CfKind::Meta, &key)
        .expect("second miss")
        .expect("present");
    let third = db
        .get_pinned(CfKind::Meta, &key)
        .expect("get hit")
        .expect("present");
    assert_eq!(first, second);
    assert_eq!(first, third);
    assert!(db.hot_cache_stats().hits >= 1);

    let entry2 = openraft::Entry {
        log_id: ClusterLogId::new(ClusterLeaderId::new(1, 1), 2),
        payload: EntryPayload::Normal(RaftPayload::DataBatch(make_batch(b"v2").encode_bytes())),
    };
    sm.apply(futures_util::stream::iter(vec![Ok((entry2, None))]))
        .await
        .expect("apply v2");
    assert_eq!(
        db.get_pinned(CfKind::Meta, &key).expect("get v2"),
        Some(Bytes::from(
            MetaValue::InlineString {
                expire_ms: 0,
                data: b"v2".to_vec(),
            }
            .encode()
        ))
    );
    assert!(db.hot_cache_stats().invalidations >= 1);
}

#[tokio::test]
async fn data_sm_split_meta_and_zero_copy_apply_reopen_and_fence() {
    let dir = tempdir().unwrap();
    let snap_dir = tempdir().unwrap();
    let cfg = AiKvConfig::for_testing().storage;
    let db = Arc::new(DataDB::open(dir.path(), &cfg).unwrap());
    let mut nodes = BTreeMap::new();
    nodes.insert(
        1,
        NodeEndpoint {
            node_id: 1,
            client_addr: "127.0.0.1:7001".into(),
            raft_addr: "127.0.0.1:17001".into(),
        },
    );
    let route = RouteSnapshot::new_uniform(nodes, 1);
    let route_store = RouteStore::new(route.clone());
    let fence = Arc::new(SlotOwnerFence::new());
    fence.sync_from_route(&route);

    let owned_key = b"{fence_own}:k1";
    let foreign_key = b"{fence_other}:k2";
    let foreign_slot = key_slot(foreign_key);
    if key_slot(owned_key) != foreign_slot {
        fence.advance_range(foreign_slot, foreign_slot + 1, 99, 2);
    }

    let receiver = Arc::new(SnapshotReceiver::new(snap_dir.path().to_path_buf()));
    let pool = Arc::new(RpcClientPool::new(
        Duration::from_secs(1),
        Duration::from_secs(1),
    ));

    let mut sm = DataStateMachine::open(
        1,
        1,
        Arc::clone(&db),
        route_store.clone(),
        Arc::clone(&fence),
        snap_dir.path().to_path_buf(),
        Arc::clone(&receiver),
        Arc::clone(&pool),
    )
    .unwrap();

    // 1. 先写入 Membership 条目: 验证持久化到独立 data_membership_key
    let mut voters_map = BTreeMap::new();
    voters_map.insert(1u64, openraft::BasicNode::new("127.0.0.1:17001"));
    let voters_set: BTreeSet<u64> = voters_map.keys().copied().collect();
    let mem1 = openraft::Membership::new(vec![voters_set.clone()], voters_map.clone()).unwrap();
    let mem_entry = openraft::Entry {
        log_id: ClusterLogId::new(ClusterLeaderId::new(1, 1), 1),
        payload: EntryPayload::Membership(mem1),
    };
    sm.apply(futures_util::stream::iter(vec![Ok((mem_entry, None))]))
        .await
        .expect("apply membership");
    assert!(
        db.get_pinned(CfKind::RaftMeta, &data_membership_key(1))
            .unwrap()
            .is_some()
    );

    // 2. 删除 membership key 后写入日常 DataBatch, 验证不会重复序列化写入 membership key
    let mut cleanup = StorageBatch::new();
    cleanup.push(StorageOp::Delete {
        cf: CfKind::RaftMeta,
        key: data_membership_key(1),
    });
    db.apply_batch(&cleanup, false).unwrap();

    let mut batch = StorageBatch::new();
    batch.push(StorageOp::Put {
        cf: CfKind::Meta,
        key: encode_meta_key(owned_key),
        value: b"owned".to_vec(),
    });
    if key_slot(owned_key) != foreign_slot {
        batch.push(StorageOp::Put {
            cf: CfKind::Meta,
            key: encode_meta_key(foreign_key),
            value: b"foreign".to_vec(),
        });
    }
    let data_entry = openraft::Entry {
        log_id: ClusterLogId::new(ClusterLeaderId::new(1, 1), 2),
        payload: EntryPayload::Normal(RaftPayload::DataBatch(batch.encode_bytes())),
    };
    sm.apply(futures_util::stream::iter(vec![Ok((data_entry, None))]))
        .await
        .expect("apply data batch");

    assert_eq!(
        db.get_pinned(CfKind::Meta, &encode_meta_key(owned_key))
            .unwrap(),
        Some(Bytes::from_static(b"owned"))
    );
    if key_slot(owned_key) != foreign_slot {
        assert_eq!(
            db.get_pinned(CfKind::Meta, &encode_meta_key(foreign_key))
                .unwrap(),
            None
        );
    }
    assert_eq!(
        db.get_pinned(CfKind::RaftMeta, &data_membership_key(1))
            .unwrap(),
        None
    );

    // 3. 重启恢复 last_applied 与 last_membership
    let mem2_log_id = ClusterLogId::new(ClusterLeaderId::new(1, 1), 3);
    let mem2 = openraft::Membership::new(vec![voters_set], voters_map).unwrap();
    let mem_entry2 = openraft::Entry {
        log_id: mem2_log_id,
        payload: EntryPayload::Membership(mem2.clone()),
    };
    sm.apply(futures_util::stream::iter(vec![Ok((mem_entry2, None))]))
        .await
        .expect("re-apply membership");
    drop(sm);

    let mut reopened = DataStateMachine::open(
        1,
        1,
        db,
        route_store,
        fence,
        snap_dir.path().to_path_buf(),
        receiver,
        pool,
    )
    .unwrap();
    let (applied, membership) = reopened.applied_state().await.unwrap();
    assert_eq!(applied.map(|id| id.index()), Some(3));
    assert_eq!(membership, StoredMembership::new(Some(mem2_log_id), mem2));
}

#[tokio::test]
async fn snapshot_builder_updates_current_snapshot_for_replication() {
    let dir = tempdir().unwrap();
    let snap_dir = tempdir().unwrap();
    let cfg = AiKvConfig::for_testing().storage;
    let db = Arc::new(DataDB::open(dir.path(), &cfg).unwrap());
    let mut nodes = BTreeMap::new();
    nodes.insert(
        1,
        NodeEndpoint {
            node_id: 1,
            client_addr: "127.0.0.1:7001".into(),
            raft_addr: "127.0.0.1:17001".into(),
        },
    );
    let route = RouteSnapshot::new_uniform(nodes, 1);
    let route_store = RouteStore::new(route.clone());
    let fence = Arc::new(SlotOwnerFence::new());
    fence.sync_from_route(&route);
    let receiver = Arc::new(SnapshotReceiver::new(snap_dir.path().to_path_buf()));
    let pool = Arc::new(RpcClientPool::new(
        Duration::from_secs(1),
        Duration::from_secs(1),
    ));
    let mut sm = DataStateMachine::open(
        1,
        1,
        Arc::clone(&db),
        route_store,
        fence,
        snap_dir.path().to_path_buf(),
        receiver,
        pool,
    )
    .unwrap();

    let apply_key = |idx: u64, data: &[u8]| {
        let log_id = ClusterLogId::new(ClusterLeaderId::new(1, 1), idx);
        let mut batch = StorageBatch::new();
        batch.push(StorageOp::Put {
            cf: CfKind::Meta,
            key: encode_meta_key(b"{snap_publish}:k"),
            value: MetaValue::InlineString {
                expire_ms: 0,
                data: data.to_vec(),
            }
            .encode(),
        });
        openraft::Entry {
            log_id,
            payload: EntryPayload::Normal(RaftPayload::DataBatch(batch.encode_bytes())),
        }
    };

    let entry1 = apply_key(5, b"v1");
    sm.apply(futures_util::stream::iter(vec![Ok((entry1, None))]))
        .await
        .expect("apply entry1");
    let mut builder1 = sm.get_snapshot_builder().await;
    let snap1 = builder1.build_snapshot().await.expect("build snapshot1");
    let current1 = sm
        .get_current_snapshot()
        .await
        .expect("get current1")
        .expect("snapshot1 must be published");
    assert_eq!(current1.meta.last_log_id, snap1.meta.last_log_id);
    assert_eq!(current1.meta.last_log_id.map(|id| id.index()), Some(5));

    let entry2 = apply_key(6, b"v2");
    sm.apply(futures_util::stream::iter(vec![Ok((entry2, None))]))
        .await
        .expect("apply entry2");
    let mut builder2 = sm.get_snapshot_builder().await;
    let snap2 = builder2.build_snapshot().await.expect("build snapshot2");
    let current2 = sm
        .get_current_snapshot()
        .await
        .expect("get current2")
        .expect("snapshot2 must be published");
    assert_eq!(current2.meta.last_log_id, snap2.meta.last_log_id);
    assert_eq!(current2.meta.last_log_id.map(|id| id.index()), Some(6));
}
