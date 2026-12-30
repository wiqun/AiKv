use super::*;

fn echo_handler() -> RpcDispatchFn {
    Arc::new(|req| {
        Box::pin(async move {
            match req {
                RpcRequest::PubSubBroadcast { payload, .. } => {
                    RpcResponse::Err(format!("echo:{}", payload.len()))
                }
                RpcRequest::SnapshotChunk { data, .. } => {
                    let tag = format!("{:08x}:", data.len());
                    let mut msg = String::with_capacity(data.len() + tag.len());
                    msg.push_str(&tag);
                    msg.push_str(&"r".repeat(data.len()));
                    RpcResponse::Err(msg)
                }
                _ => RpcResponse::Err("unexpected".into()),
            }
        })
    })
}

#[tokio::test]
async fn clu_rpc_01_concurrent_large_and_small_frames_no_framing_corruption() {
    let server = RpcServer::start("127.0.0.1:0", echo_handler())
        .await
        .expect("start rpc server");
    let addr = server.local_addr().to_string();

    let pool = Arc::new(RpcClientPool::new(
        Duration::from_secs(2),
        Duration::from_secs(2),
    ));
    pool.register_peers(&[NodeEndpoint {
        node_id: 1,
        client_addr: addr.clone(),
        raft_addr: addr,
    }]);

    let mut tasks = Vec::with_capacity(16);
    for tid in 0..16usize {
        let p = Arc::clone(&pool);
        tasks.push(tokio::spawn(async move {
            for i in 0..50usize {
                let size = if (tid + i).is_multiple_of(2) {
                    64 * 1024
                } else {
                    128
                };
                let req = RpcRequest::SnapshotChunk {
                    transfer_id: 1,
                    file_name: "f".into(),
                    offset: 0,
                    data: vec![0xab; size],
                    crc32c: 0,
                };
                let resp = p
                    .call(1, ChannelKind::Replication, &req)
                    .await
                    .expect("concurrent rpc call must succeed without framing error");
                assert!(matches!(resp, RpcResponse::Err(ref s) if s.len() == size + 9));
            }
        }));
    }

    for t in tasks {
        t.await.expect("task join");
    }
    pool.shutdown();
    server.shutdown().await;
}

#[tokio::test]
async fn rpc_pool_resolves_from_route_store_and_evicts_removed_peer() {
    let server = RpcServer::start(
        "127.0.0.1:0",
        Arc::new(|req| {
            Box::pin(async move {
                match req {
                    RpcRequest::PubSubBroadcast { .. } => RpcResponse::PubSubAck(1),
                    _ => RpcResponse::Err("unexpected".into()),
                }
            })
        }),
    )
    .await
    .expect("start rpc server");
    let addr2 = server.local_addr().to_string();

    let route_store = RouteStore::new(RouteSnapshot::new_empty());
    let pool = RpcClientPool::with_route_store(
        route_store.clone(),
        Duration::from_secs(2),
        Duration::from_secs(2),
    );
    pool.register_peers(&[NodeEndpoint {
        node_id: 1,
        client_addr: "127.0.0.1:6379".into(),
        raft_addr: "127.0.0.1:16379".into(),
    }]);
    assert_eq!(pool.peer_ids_except(99), vec![1]);

    let mut snap = RouteSnapshot::new_empty();
    snap.version = 1;
    snap.nodes.insert(
        2,
        NodeEndpoint {
            node_id: 2,
            client_addr: "127.0.0.1:6380".into(),
            raft_addr: addr2,
        },
    );
    snap.nodes.insert(
        3,
        NodeEndpoint {
            node_id: 3,
            client_addr: "127.0.0.1:6381".into(),
            raft_addr: "127.0.0.1:16381".into(),
        },
    );
    route_store.publish(snap.clone());

    let mut peers = pool.peer_ids_except(99);
    peers.sort_unstable();
    assert_eq!(peers, vec![2, 3]);

    let resp = pool
        .call(
            2,
            ChannelKind::Replication,
            &RpcRequest::PubSubBroadcast {
                channel: b"ch".to_vec(),
                payload: b"hi".to_vec(),
            },
        )
        .await
        .expect("route store peer 2 call must succeed");
    assert!(matches!(resp, RpcResponse::PubSubAck(1)));

    snap.version = 2;
    snap.nodes.remove(&2);
    route_store.publish(snap);
    pool.evict_stale_peers();

    assert_eq!(pool.peer_ids_except(99), vec![3]);
    assert!(
        pool.call(
            2,
            ChannelKind::Replication,
            &RpcRequest::PubSubBroadcast {
                channel: b"ch".to_vec(),
                payload: b"hi".to_vec(),
            },
        )
        .await
        .is_err()
    );

    pool.shutdown();
    server.shutdown().await;
}

#[tokio::test]
async fn clu_rpc_02_frame_reader_handles_partial_coalesced_and_oversize_frames() {
    let (mut client, mut server) = tokio::io::duplex(256);
    let mut encoded = BytesMut::new();
    append_frame(&mut encoded, 11, b"hello");
    append_frame(&mut encoded, 22, b"");
    append_frame(&mut encoded, 33, b"world-frame");

    let writer = tokio::spawn(async move {
        // 先逐字节滴灌前两帧与第三帧前半, 再整包发完, 验证粘包/拆包兼容性
        let split_at = encoded.len().saturating_sub(4);
        for &b in &encoded[..split_at] {
            client.write_all(&[b]).await.expect("write byte");
        }
        client
            .write_all(&encoded[split_at..])
            .await
            .expect("write tail");
        // 追加非法超大帧头
        let bad_len = (MAX_RPC_FRAME_BYTES as u32) + 1;
        client
            .write_all(&bad_len.to_be_bytes())
            .await
            .expect("write bad len");
        client
            .write_all(&44u64.to_be_bytes())
            .await
            .expect("write bad id");
    });

    let mut fr = FrameReader::new();
    let (id1, b1) = fr.read_frame(&mut server).await.expect("frame 1");
    assert_eq!((id1, b1.as_ref()), (11, b"hello".as_slice()));
    let (id2, b2) = fr.read_frame(&mut server).await.expect("frame 2");
    assert_eq!((id2, b2), (22, Bytes::new()));
    let (id3, b3) = fr.read_frame(&mut server).await.expect("frame 3");
    assert_eq!((id3, b3.as_ref()), (33, b"world-frame".as_slice()));

    let err = fr
        .read_frame(&mut server)
        .await
        .expect_err("oversize frame must fail");
    assert!(matches!(err, Error::Protocol(_)));
    writer.await.expect("writer join");
}

#[tokio::test]
async fn clu_rpc_03_pipelined_burst_concurrent_out_of_order_responses() {
    let server = RpcServer::start(
        "127.0.0.1:0",
        Arc::new(|req| {
            Box::pin(async move {
                match req {
                    RpcRequest::PubSubBroadcast { payload, .. } => {
                        // 交错耗时迫使服务端 `FuturesUnordered` 乱序返回, 验证 req_id 精确路由
                        let tag = payload.first().copied().unwrap_or(0);
                        if tag.is_multiple_of(3) {
                            tokio::time::sleep(Duration::from_millis(8)).await;
                        }
                        RpcResponse::Err(format!(
                            "{tag}:{}",
                            String::from_utf8_lossy(&payload[1..])
                        ))
                    }
                    _ => RpcResponse::Err("unexpected".into()),
                }
            })
        }),
    )
    .await
    .expect("start server");
    let addr = server.local_addr().to_string();

    let pool = Arc::new(RpcClientPool::new(
        Duration::from_secs(2),
        Duration::from_secs(2),
    ));
    pool.register_peers(&[NodeEndpoint {
        node_id: 1,
        client_addr: addr.clone(),
        raft_addr: addr,
    }]);

    let mut tasks = Vec::with_capacity(64);
    for idx in 0..64u8 {
        let p = Arc::clone(&pool);
        tasks.push(tokio::spawn(async move {
            let mut payload = vec![idx];
            payload.extend_from_slice(format!("msg-{idx}").as_bytes());
            let resp = p
                .call(
                    1,
                    ChannelKind::Replication,
                    &RpcRequest::PubSubBroadcast {
                        channel: b"burst".to_vec(),
                        payload,
                    },
                )
                .await
                .expect("burst rpc");
            let expected = format!("{idx}:msg-{idx}");
            assert!(matches!(resp, RpcResponse::Err(ref s) if s == &expected));
        }));
    }
    for t in tasks {
        t.await.expect("join");
    }

    pool.shutdown();
    server.shutdown().await;
}

#[test]
fn rpc_t42_bounded_oneway_drops_without_blocking_when_full() {
    let (tx, _rx) = mpsc::channel(4);
    let (oneway_tx, _oneway_rx) = mpsc::channel(2);
    let ch = PeerChannel {
        tx,
        oneway_tx,
        oneway_dropped: AtomicU64::new(0),
    };
    assert_eq!(ch.send_oneway_encoded(vec![1]), Ok(true));
    assert_eq!(ch.send_oneway_encoded(vec![2]), Ok(true));
    assert_eq!(ch.send_oneway_encoded(vec![3]), Ok(false));
    assert_eq!(ch.oneway_dropped(), 1);
    drop(_oneway_rx);
    assert!(ch.send_oneway_encoded(vec![4]).is_err());
}
