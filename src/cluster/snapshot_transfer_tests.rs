use tempfile::TempDir;

use super::*;
use crate::cluster::types::NodeEndpoint;

#[tokio::test]
async fn clu_snap_transfer_exceeds_64mib_and_detects_crc_corruption() {
    let srv_dir = TempDir::new().unwrap();
    let cli_dir = TempDir::new().unwrap();
    let receiver = Arc::new(SnapshotReceiver::new(srv_dir.path().to_path_buf()));

    let total_size = 80 * 1024 * 1024;
    let payload = vec![0x5au8; total_size];
    let file_name = "r_0_100_subkey.sst".to_string();
    let file_path = cli_dir.path().join(&file_name);
    fs::write(&file_path, &payload).unwrap();
    let file_crc = crc32c::crc32c(&payload);
    drop(payload);

    let ranges = vec![StagedRangeFiles {
        slot_start: 0,
        slot_end: 100,
        meta_file: None,
        subkey_file: Some((file_name.clone(), file_crc)),
    }];

    let rec_clone = Arc::clone(&receiver);
    let server = crate::cluster::rpc::RpcServer::start(
        "127.0.0.1:0",
        Arc::new(move |req| {
            let r = Arc::clone(&rec_clone);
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
                        Ok(_) => RpcResponse::Err("unexpected commit".into()),
                        Err(e) => RpcResponse::SnapshotCommitMigration(Err(e.to_string())),
                    },
                    RpcRequest::SnapshotAbort { transfer_id } => {
                        r.abort(transfer_id);
                        RpcResponse::SnapshotAck(Ok(()))
                    }
                    _ => RpcResponse::Err("unexpected".into()),
                }
            })
        }),
    )
    .await
    .unwrap();

    let addr = server.local_addr().to_string();
    let pool = RpcClientPool::new(Duration::from_secs(2), Duration::from_secs(10));
    pool.register_peers(&[NodeEndpoint {
        node_id: 1,
        client_addr: addr.clone(),
        raft_addr: addr,
    }]);

    let tid = 9001;
    push_migration_files(
        &pool,
        MigrationPushReq {
            target: 1,
            group_id: 1,
            migration_version: 1,
            slot_start: 0,
            slot_end: 100,
            transfer_id: tid,
            dir: cli_dir.path(),
            ranges: &ranges,
        },
    )
    .await
    .expect("80 MiB streaming migration push must succeed");
    let staged = receiver.get_migration(tid).expect("staged migration");
    assert_eq!(staged.total_bytes, total_size);

    let bad_tid = 9002;
    let bad_header = SnapshotTransferHeader {
        transfer_id: bad_tid,
        purpose: TransferPurpose::Migration {
            group_id: 1,
            migration_version: 2,
            slot_start: 0,
            slot_end: 100,
            ranges,
        },
        files: vec![TransferFileSpec {
            name: file_name.clone(),
            len: 4,
            crc32c: crc32c::crc32c(b"good"),
        }],
    };
    receiver.begin(bad_header).unwrap();
    let err = receiver.write_chunk(bad_tid, &file_name, 0, b"evil", crc32c::crc32c(b"good"));
    assert!(err.is_err());
    receiver.abort(bad_tid);
    assert!(!srv_dir.path().join(format!("recv-{bad_tid}")).exists());

    pool.shutdown();
    server.shutdown().await;
}
