//! `ADR-0027` (`T31`) `ReadyLoop` 缺失暂存 SST 补拉 (`FetchMigrationSst`) 与同分片非阻塞测试.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use tempfile::TempDir;

use super::ready_driver::{ReadyDriver, ReadyDriverDeps};
use super::ready_migration_tests::{inline_batch, inline_bytes};
use super::ready_net::ReadyNetDispatcher;
use super::route::{RouteSnapshot, RouteStore};
use super::rpc::{RpcClientPool, RpcRequest, RpcResponse, RpcServer};
use super::shared_wal::NodeSharedWal;
use super::snapshot_transfer::{
    CommittedTransfer, MigrationPushReq, SnapshotReceiver, StagedRangeFiles, file_len_and_crc32c,
    push_migration_files,
};
use super::types::{
    META_GROUP_ID, NodeEndpoint, RaftPayload, StagedMigrationManifest, data_group_id,
};
use crate::cluster::migration::SlotOwnerFence as MigSlotOwnerFence;
use crate::codec::encode_meta_key;
use crate::common::{AiKvConfig, key_slot};
use crate::storage::{CfKind, DataDB, StoreView, export_slot_range_to_ssts};

#[tokio::test]
async fn ready_loop_t31_missing_sst_autofetch_and_nonblocking_same_shard() {
    let leader_dir = TempDir::new().expect("l db");
    let follower_dir = TempDir::new().expect("f db");
    let follower_log = TempDir::new().expect("f log");
    let snap_dir = TempDir::new().expect("snap");
    let db_cfg = AiKvConfig::for_testing().storage;
    let leader_db = Arc::new(DataDB::open(leader_dir.path(), &db_cfg).expect("ldb"));
    let follower_db = Arc::new(DataDB::open(follower_dir.path(), &db_cfg).expect("fdb"));

    let mig_key = b"{t31fetch}:k1";
    let slot = key_slot(mig_key);
    let wb = inline_batch(mig_key, b"fetched-ok");
    leader_db.apply_batch(&wb, true).expect("seed");

    let export_dir = snap_dir.path().join("export");
    let exported =
        export_slot_range_to_ssts(&leader_db, slot, slot + 1, &export_dir).expect("export");
    let meta_path = exported.meta_sst.expect("meta sst");
    let flat_name = format!("r_{slot}_{}_meta.sst", slot + 1);
    let flat_path = export_dir.join(&flat_name);
    std::fs::rename(&meta_path, &flat_path).expect("rename sst");
    let (_, meta_crc) = file_len_and_crc32c(&flat_path).expect("crc");
    let staged_ranges = vec![StagedRangeFiles {
        slot_start: slot,
        slot_end: slot + 1,
        meta_file: Some((flat_name, meta_crc)),
        subkey_file: None,
    }];

    let leader_pool = Arc::new(RpcClientPool::new(
        Duration::from_secs(1),
        Duration::from_secs(1),
    ));
    let follower_pool = Arc::new(RpcClientPool::new(
        Duration::from_secs(1),
        Duration::from_secs(1),
    ));
    let follower_receiver = Arc::new(SnapshotReceiver::new(snap_dir.path().join("recv")));
    let f_recv_c = Arc::clone(&follower_receiver);
    let follower_srv = RpcServer::start(
        "127.0.0.1:0",
        Arc::new(move |req| {
            let recv = Arc::clone(&f_recv_c);
            Box::pin(async move {
                match req {
                    RpcRequest::SnapshotBegin(h) => {
                        RpcResponse::SnapshotAck(recv.begin(h).map_err(|e| e.to_string()))
                    }
                    RpcRequest::SnapshotChunk {
                        transfer_id,
                        file_name,
                        offset,
                        data,
                        crc32c,
                    } => RpcResponse::SnapshotAck(
                        recv.write_chunk(transfer_id, &file_name, offset, &data, crc32c)
                            .map_err(|e| e.to_string()),
                    ),
                    RpcRequest::SnapshotCommit { transfer_id } => match recv.commit(transfer_id) {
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
    .expect("fsrv");

    let l_pool_c = Arc::clone(&leader_pool);
    let exp_dir_c = export_dir.clone();
    let sr_c = staged_ranges.clone();
    let leader_srv = RpcServer::start(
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
                        if transfer_id == 99_999 {
                            return RpcResponse::FetchMigrationSst(Err(
                                "simulated missing sst".into()
                            ));
                        }
                        let res = push_migration_files(
                            &p,
                            MigrationPushReq {
                                target: target_node,
                                group_id,
                                migration_version: 2,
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
    .expect("lsrv");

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

    let mut nodes_map = BTreeMap::new();
    nodes_map.insert(1, l_ep);
    nodes_map.insert(2, f_ep);
    let mut route_snap = RouteSnapshot::new_uniform(nodes_map, 2);
    if let Some(g) = route_snap.groups.get_mut(&data_group_id(1)) {
        g.leader = Some(1);
    }
    let route_store = RouteStore::new(route_snap);
    let slot_fence = Arc::new(MigSlotOwnerFence::new());
    let wal = Arc::new(
        NodeSharedWal::open(
            follower_log.path().join("shared_wal"),
            false,
            0,
            4 * 1024 * 1024,
            None,
        )
        .expect("wal"),
    );
    let mut cfg = AiKvConfig::for_testing().cluster;
    cfg.node_id = 2;
    cfg.heartbeat_interval_ms = 30;
    cfg.election_timeout_min_ms = 120;
    cfg.election_timeout_max_ms = 240;
    let rt = tokio::runtime::Handle::current();
    let driver = ReadyDriver::start(
        &cfg,
        ReadyDriverDeps {
            data_db: Arc::clone(&follower_db),
            wal,
            route_store,
            slot_fence,
            rpc_pool: Arc::clone(&follower_pool),
            snap_dir: snap_dir.path().to_path_buf(),
            snap_receiver: follower_receiver,
            net: ReadyNetDispatcher::new(Arc::clone(&follower_pool), rt.clone()),
            barrier: None,
            runtime_handle: rt,
        },
    )
    .expect("driver");

    // META_GROUP_ID (0) 与 data_group_id(1) (2) 共享分片 0 (queues.len() == 2).
    let meta_h = driver.add_group(META_GROUP_ID).await.expect("add meta");
    let data_h = driver.add_group(data_group_id(1)).await.expect("add data2");
    let solo = BTreeSet::from([2u64]);
    meta_h
        .init_membership(solo.clone(), BTreeSet::new())
        .await
        .expect("init meta");
    data_h
        .init_membership(solo, BTreeSet::new())
        .await
        .expect("init data2");
    assert_eq!(meta_h.wait_leader(Duration::from_secs(3)).await, Some(2));
    assert_eq!(data_h.wait_leader(Duration::from_secs(3)).await, Some(2));

    // 先验证缺失暂存 SST 时通过真实 RPC FetchMigrationSst 自动补拉并安装到 DataDB.
    let manifest_ok = StagedMigrationManifest {
        slot_start: slot,
        slot_end: slot + 1,
        transfer_id: 99_001,
        leader_hint: 1,
        meta_file: staged_ranges[0].meta_file.clone(),
        subkey_file: staged_ranges[0].subkey_file.clone(),
    };
    let res = data_h
        .propose(RaftPayload::InstallSlotRange {
            migration_version: 2,
            manifest: manifest_ok,
        })
        .await;
    assert!(res.is_ok(), "missing staged sst must auto-fetch: {res:?}");
    assert_eq!(
        follower_db
            .get_pinned(CfKind::Meta, &encode_meta_key(mig_key))
            .expect("get fetched"),
        Some(inline_bytes(b"fetched-ok"))
    );

    // 再注入一个必然触发 3x50ms 重试的缺失 transfer_id (heavy_op_inflight = true 占住 gid=2),
    // 并发验证同一 ReadyDriver 分片上的 META_GROUP_ID (0) 线性读与心跳零阻塞.
    let (fail_tx, fail_rx) = tokio::sync::oneshot::channel();
    let data_c = data_h.clone();
    let fail_manifest = StagedMigrationManifest {
        slot_start: (slot + 1) % crate::common::SLOT_COUNT,
        slot_end: ((slot + 1) % crate::common::SLOT_COUNT) + 1,
        transfer_id: 99_999,
        leader_hint: 1,
        meta_file: None,
        subkey_file: None,
    };
    // 注入失败 transfer_id (99_999 -> leader_srv 返回 Err, 触发 3x50ms 异步重试).
    tokio::spawn(async move {
        let r = data_c
            .propose(RaftPayload::InstallSlotRange {
                migration_version: 3,
                manifest: fail_manifest,
            })
            .await;
        let _ = fail_tx.send(r);
    });
    tokio::time::sleep(Duration::from_millis(20)).await;
    let t_meta = Instant::now();
    meta_h
        .read_linearizable(Duration::from_secs(1))
        .await
        .expect("same-shard meta linear read must not block");
    let meta_elapsed = t_meta.elapsed();
    let fail_res = fail_rx.await.expect("fail_tx");
    assert!(
        fail_res.is_err(),
        "expected missing 99_999 to fail cleanly: {fail_res:?}"
    );
    assert!(
        meta_elapsed < Duration::from_millis(60),
        "META_GROUP_ID on same shard blocked: {meta_elapsed:?}"
    );

    driver.shutdown();
    drop(leader_srv);
    drop(follower_srv);
}
