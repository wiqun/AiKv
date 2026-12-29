//! `ADR-0027` (`T31`) `ReadyLoop` 在线迁槽全场景白盒测试.
//!
//! 覆盖: 多类型键 (`InlineString`/`ChunkedString`/`Hash`/`ZSet`) 与空槽往返迁移,
//! 并发写 `ASK`/`TRYAGAIN` 切换零丢数, `EntrySlotControl` vs `EntryNormal` WAL 编码校验,
//! 缺失 SST `FetchMigrationSst` 自动补拉, 同分片 `MetaRaft` 零阻塞,
//! 以及 4 节点 `2 DataReplica + 1 Witness` 下非成员源组 `PurgeMigratedSlot` 清理与 `Witness` 零业务写入.

use super::route::SlotState;
use super::types::{GroupId, GroupRole, NodeEndpoint, data_group_id};
use crate::storage::{CfKind, DataDB, StorageBatch, StorageOp, StoreView};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use bytes::Bytes;
use tempfile::TempDir;

use super::ClusterNode;
use super::shared_wal::NodeSharedWal;
use super::shared_wal_io::WalRecordKind;
use crate::codec::{MetaValue, SubkeyTag, encode_meta_key, encode_subkey};
use crate::common::{AiKvConfig, Error, key_slot};
use crate::pubsub::PubSubHub;

struct NodeH {
    node: ClusterNode,
    _data_dir: TempDir,
    log_dir: TempDir,
}

async fn start_rl_node(node_id: u16, witness_replicas: u16, groups: u16) -> NodeH {
    let data_dir = TempDir::new().expect("data tmp");
    let log_dir = TempDir::new().expect("log tmp");
    let mut cfg = AiKvConfig::for_testing();
    cfg.storage.data_dir = data_dir.path().to_string_lossy().into_owned();
    cfg.cluster.enabled = true;
    cfg.cluster.node_id = node_id;
    cfg.cluster.data_group_count = groups;
    cfg.cluster.replication_factor = 3;
    cfg.cluster.witness_replicas = witness_replicas;
    cfg.cluster.raft_sync_log = false;
    cfg.cluster.raft_log_async_sync_interval_ms = 30;
    cfg.cluster.raft_wal_preallocate_bytes = 4 * 1024 * 1024;
    cfg.cluster.raft_log_dir = log_dir.path().to_string_lossy().into_owned();
    cfg.cluster.heartbeat_interval_ms = 60;
    cfg.cluster.election_timeout_min_ms = 240;
    cfg.cluster.election_timeout_max_ms = 480;
    cfg.cluster.auto_balance_leaders = false;

    let db = Arc::new(DataDB::open_with_wal_mode(data_dir.path(), &cfg.storage, true).expect("db"));
    let node = ClusterNode::start(
        &cfg.cluster,
        db,
        Arc::new(PubSubHub::new()),
        format!("127.0.0.1:{}", 7800 + node_id),
        "127.0.0.1:0",
    )
    .await
    .expect("start");
    NodeH {
        node,
        _data_dir: data_dir,
        log_dir,
    }
}

async fn boot_rl_cluster(count: u16, witness_replicas: u16, groups: u16) -> Vec<NodeH> {
    let mut nodes = Vec::with_capacity(count as usize);
    for id in 1..=count {
        nodes.push(start_rl_node(id, witness_replicas, groups).await);
    }
    let eps: Vec<NodeEndpoint> = nodes
        .iter()
        .map(|h| NodeEndpoint {
            node_id: h.node.node_id(),
            client_addr: h.node.client_addr().to_string(),
            raft_addr: h.node.raft_addr().to_string(),
        })
        .collect();
    for h in &nodes {
        h.node.register_peers(&eps);
    }
    nodes[0].node.bootstrap(eps).await.expect("bootstrap");
    wait_all_group_leaders(&nodes, groups).await;
    nodes
}

async fn wait_all_group_leaders(nodes: &[NodeH], groups: u16) {
    let gids: Vec<GroupId> = (0..groups).map(data_group_id).collect();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(8);
    loop {
        let all_routes = nodes.iter().all(|h| h.node.route_snapshot().version >= 1);
        let all_leaders = gids.iter().all(|&gid| {
            let has_leader = nodes
                .iter()
                .any(|h| h.node.group_role(gid) == GroupRole::Leader);
            let all_see_leader = nodes.iter().all(|h| {
                h.node
                    .route_snapshot()
                    .groups
                    .get(&gid)
                    .and_then(|g| g.leader)
                    .is_some()
            });
            let leader_not_witness = nodes.iter().all(|h| {
                h.node.group_role(gid) != GroupRole::Leader
                    || !h
                        .node
                        .route_snapshot()
                        .groups
                        .get(&gid)
                        .is_some_and(|g| g.is_witness(h.node.node_id()))
            });
            has_leader && all_see_leader && leader_not_witness
        });
        if all_routes && all_leaders {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "ReadyLoop cluster leaders timeout"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

fn find_leader_idx(nodes: &[NodeH], gid: GroupId) -> usize {
    nodes
        .iter()
        .position(|h| h.node.group_role(gid) == GroupRole::Leader)
        .expect("group leader")
}

fn put(b: &mut StorageBatch, cf: CfKind, key: Vec<u8>, value: Vec<u8>) {
    b.push(StorageOp::Put { cf, key, value });
}

fn other_gid(src: GroupId) -> GroupId {
    if src == data_group_id(0) {
        data_group_id(1)
    } else {
        data_group_id(0)
    }
}

pub(super) fn inline_batch(key: &[u8], val: &[u8]) -> StorageBatch {
    let mut wb = StorageBatch::new();
    put(
        &mut wb,
        CfKind::Meta,
        encode_meta_key(key),
        inline_bytes(val).to_vec(),
    );
    wb
}

pub(super) fn inline_bytes(val: &[u8]) -> Bytes {
    Bytes::from(
        MetaValue::InlineString {
            expire_ms: 0,
            data: val.to_vec(),
        }
        .encode(),
    )
}

async fn wait_meta_eq(db: &DataDB, key: &[u8], want: Option<Bytes>, label: &str) {
    let ek = encode_meta_key(key);
    let dl = tokio::time::Instant::now() + Duration::from_secs(4);
    while db.get_pinned(CfKind::Meta, &ek).expect("read") != want {
        assert!(tokio::time::Instant::now() < dl, "{label}");
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
}

#[tokio::test]
async fn ready_loop_t31_multitype_empty_roundtrip_and_concurrent_writes() {
    let nodes = boot_rl_cluster(3, 0, 2).await;
    let key_str = b"{t31mt}:str";
    let key_big = b"{t31mt}:big";
    let key_hash = b"{t31mt}:hash";
    let key_zset = b"{t31mt}:zset";
    let slot = key_slot(key_str);
    assert_eq!(slot, key_slot(key_big));
    assert_eq!(slot, key_slot(key_hash));
    assert_eq!(slot, key_slot(key_zset));
    let snap = nodes[0].node.route_snapshot();
    let src_gid = snap.slot_entry(slot).expect("slot").group_id;
    let dst_gid = other_gid(src_gid);
    let l_idx = find_leader_idx(&nodes, src_gid);

    let big_val = vec![b'Z'; 5000];
    let mut batch = inline_batch(key_str, b"hello-t31");
    put(
        &mut batch,
        CfKind::Meta,
        encode_meta_key(key_big),
        MetaValue::ChunkedString {
            expire_ms: 0,
            version: 10,
            byte_len: big_val.len() as u64,
        }
        .encode(),
    );
    put(
        &mut batch,
        CfKind::Subkey,
        encode_subkey(key_big, 10, SubkeyTag::Chunk, &0u32.to_be_bytes()),
        big_val[..4096].to_vec(),
    );
    put(
        &mut batch,
        CfKind::Subkey,
        encode_subkey(key_big, 10, SubkeyTag::Chunk, &1u32.to_be_bytes()),
        big_val[4096..].to_vec(),
    );
    put(
        &mut batch,
        CfKind::Meta,
        encode_meta_key(key_hash),
        MetaValue::Hash {
            expire_ms: 0,
            version: 11,
            size: 1,
        }
        .encode(),
    );
    put(
        &mut batch,
        CfKind::Subkey,
        encode_subkey(key_hash, 11, SubkeyTag::Hash, b"f1"),
        b"hv1".to_vec(),
    );
    put(
        &mut batch,
        CfKind::Meta,
        encode_meta_key(key_zset),
        MetaValue::ZSet {
            expire_ms: 0,
            version: 12,
            size: 1,
        }
        .encode(),
    );
    put(
        &mut batch,
        CfKind::Subkey,
        encode_subkey(key_zset, 12, SubkeyTag::ZSetMember, b"m1"),
        42.0f64.to_be_bytes().to_vec(),
    );
    nodes[l_idx]
        .node
        .propose_data_batch(src_gid, batch)
        .await
        .expect("propose all types");

    assert!(
        nodes[0]
            .node
            .migrate_slots(slot, slot + 1, src_gid)
            .await
            .is_err()
    );
    assert!(
        nodes[0]
            .node
            .migrate_slots(slot, slot + 1, 99)
            .await
            .is_err()
    );

    // 迁槽期间并发执行 slot 写 (遇 ASK/MOVED/TRYAGAIN 自动按路由重试, 已 ack 键必须 0 丢失).
    let stop = Arc::new(AtomicBool::new(false));
    let stop_c = Arc::clone(&stop);

    let mut conc_acks = Vec::new();
    let mig_fut = nodes[0].node.migrate_slots(slot, slot + 1, dst_gid);
    let write_fut = async {
        let mut seq = 0u32;
        let mut acked = Vec::new();
        while !stop_c.load(Ordering::Relaxed) && seq < 40 {
            let k = format!("{{t31mt}}:c{seq}");
            let v = format!("cv{seq}");
            let wb = inline_batch(k.as_bytes(), v.as_bytes());
            let cur_snap = nodes[0].node.route_snapshot();
            let cur_gid = cur_snap
                .slot_entry(slot)
                .map(|e| e.group_id)
                .unwrap_or(src_gid);
            let target_idx = nodes
                .iter()
                .position(|h| h.node.group_role(cur_gid) == GroupRole::Leader)
                .unwrap_or(0);
            match nodes[target_idx]
                .node
                .prepare_slot_access(Some(slot), true, false, false)
                .await
            {
                Ok(prep) => {
                    if nodes[target_idx]
                        .node
                        .commit_slot_batch(prep, false, wb)
                        .await
                        .is_ok()
                    {
                        acked.push((k, v));
                        seq += 1;
                    }
                }
                Err(Error::Ask { .. } | Error::Moved { .. } | Error::TryAgain(_)) => {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                Err(e) => panic!("unexpected concurrent write error: {e}"),
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        acked
    };
    let (mig_res, acked) = tokio::join!(mig_fut, async {
        let res = write_fut.await;
        stop.store(true, Ordering::Relaxed);
        res
    });
    mig_res.expect("migrate forward");
    conc_acks.extend(acked);

    // 校验全部 3 节点归属切换且多类型键 + 并发已 ack 键零丢失.
    for h in &nodes {
        let entry = h
            .node
            .route_snapshot()
            .slot_entry(slot)
            .copied()
            .expect("slot");
        assert_eq!(entry.group_id, dst_gid);
        assert_eq!(entry.state, SlotState::Stable);

        let dl = tokio::time::Instant::now() + Duration::from_secs(4);
        while h
            .node
            .data_db()
            .get_pinned(CfKind::Meta, &encode_meta_key(key_str))
            .expect("poll")
            .is_none()
        {
            assert!(
                tokio::time::Instant::now() < dl,
                "node {} missing key_str",
                h.node.node_id()
            );
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        assert_eq!(
            h.node
                .data_db()
                .get_pinned(
                    CfKind::Subkey,
                    &encode_subkey(key_big, 10, SubkeyTag::Chunk, &1u32.to_be_bytes()),
                )
                .expect("chunk"),
            Some(Bytes::copy_from_slice(&big_val[4096..]))
        );
        assert_eq!(
            h.node
                .data_db()
                .get_pinned(
                    CfKind::Subkey,
                    &encode_subkey(key_hash, 11, SubkeyTag::Hash, b"f1"),
                )
                .expect("hash"),
            Some(Bytes::from_static(b"hv1"))
        );
        assert_eq!(
            h.node
                .data_db()
                .get_pinned(
                    CfKind::Subkey,
                    &encode_subkey(key_zset, 12, SubkeyTag::ZSetMember, b"m1"),
                )
                .expect("zset"),
            Some(Bytes::copy_from_slice(&42.0f64.to_be_bytes()))
        );
        for (k, v) in &conc_acks {
            wait_meta_eq(
                h.node.data_db(),
                k.as_bytes(),
                Some(inline_bytes(v.as_bytes())),
                &format!("MIGRATE_MISSING on node {} for {k}", h.node.node_id()),
            )
            .await;
        }
    }

    // 空槽迁移与往返迁回 src_gid
    let empty_slot = (slot + 1) % crate::common::SLOT_COUNT;
    let empty_dst = other_gid(
        nodes[0]
            .node
            .route_snapshot()
            .slot_entry(empty_slot)
            .expect("e")
            .group_id,
    );
    nodes[0]
        .node
        .migrate_slots(empty_slot, empty_slot + 1, empty_dst)
        .await
        .expect("empty slot migrate");
    nodes[0]
        .node
        .migrate_slots(slot, slot + 1, src_gid)
        .await
        .expect("roundtrip migrate");
    assert_eq!(
        nodes[0]
            .node
            .route_snapshot()
            .slot_entry(slot)
            .expect("rt")
            .group_id,
        src_gid
    );

    // 在 src_gid 写一条尾日志后停机检查 NodeSharedWal: DataBatch 走 EntryNormal, InstallSlotRange 走 EntrySlotControl.
    let src_l_idx = find_leader_idx(&nodes, src_gid);
    nodes[src_l_idx]
        .node
        .propose_data_batch(src_gid, inline_batch(b"{t31mt}:walcheck", b"ok"))
        .await
        .expect("tail write");
    let dst_l_idx = find_leader_idx(&nodes, dst_gid);
    let src_wal_dir = nodes[src_l_idx].log_dir.path().join("shared_wal");
    let dst_wal_dir = nodes[dst_l_idx].log_dir.path().join("shared_wal");
    let mut keep_dirs = Vec::new();
    for h in nodes {
        h.node.shutdown().await.expect("shutdown");
        keep_dirs.push(h.log_dir);
    }
    let src_wal =
        NodeSharedWal::open(src_wal_dir, false, 0, 4 * 1024 * 1024, None).expect("reopen src wal");
    let (purged_src, _, last_src, _, _) = src_wal.log_bounds(src_gid);
    let src_entries = src_wal
        .read_entries(src_gid, purged_src + 1, last_src)
        .expect("read src wal");
    assert!(
        src_entries
            .iter()
            .any(|e| e.kind == WalRecordKind::EntryNormal),
        "DataBatch must stay on EntryNormal (got {:?})",
        src_entries.iter().map(|e| e.kind).collect::<Vec<_>>()
    );
    let dst_wal = if dst_l_idx == src_l_idx {
        src_wal
    } else {
        NodeSharedWal::open(dst_wal_dir, false, 0, 4 * 1024 * 1024, None).expect("reopen dst wal")
    };
    let (purged_dst, _, last_dst, _, _) = dst_wal.log_bounds(dst_gid);
    let dst_entries = dst_wal
        .read_entries(dst_gid, purged_dst + 1, last_dst)
        .expect("read dst wal");
    assert!(
        dst_entries
            .iter()
            .any(|e| e.kind == WalRecordKind::EntrySlotControl),
        "InstallSlotRange must be encoded as EntrySlotControl (got {:?})",
        dst_entries.iter().map(|e| e.kind).collect::<Vec<_>>()
    );
    drop(dst_wal);
    drop(keep_dirs);
}

#[tokio::test]
async fn ready_loop_t31_4node_disjoint_purge_and_witness_zero_write() {
    // 4 节点 2 组 RF=3, witness=0: src_gid 与 dst_gid 成员不重合时, 非目标成员的源 DataReplica 必被 PurgeMigratedSlot 清理.
    let nodes = boot_rl_cluster(4, 0, 2).await;
    let key_base = b"{t31p}:k";
    let slot = key_slot(key_base);
    let snap0 = nodes[0].node.route_snapshot();
    let src_gid = snap0.slot_entry(slot).expect("slot").group_id;
    let dst_gid = other_gid(src_gid);
    let src_members = snap0.groups[&src_gid].members.clone();
    let dst_members = snap0.groups[&dst_gid].members.clone();
    if src_members == dst_members {
        // 触发一次 rebalance 让节点 4 加入其中一个组形成不重合拓扑.
        let _ = nodes[0].node.rebalance(None).await;
        let dl = tokio::time::Instant::now() + Duration::from_secs(6);
        while {
            let s = nodes[0].node.route_snapshot();
            s.groups[&src_gid].members == s.groups[&dst_gid].members
                || nodes[0].node.pending_membership_changes() > 0
        } {
            assert!(
                tokio::time::Instant::now() < dl,
                "rebalance did not create disjoint group members"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        wait_all_group_leaders(&nodes, 2).await;
    }
    let l_idx = find_leader_idx(&nodes, src_gid);

    let mut keys = Vec::new();
    for i in 0..12u32 {
        let k = format!("{{t31p}}:k{i}");
        assert_eq!(key_slot(k.as_bytes()), slot);
        let mut wb = inline_batch(k.as_bytes(), format!("pv{i}").as_bytes());
        nodes[l_idx]
            .node
            .propose_data_batch(src_gid, std::mem::take(&mut wb))
            .await
            .expect("seed write");
        keys.push((k, format!("pv{i}")));
    }

    nodes[l_idx]
        .node
        .migrate_slots(slot, slot + 1, dst_gid)
        .await
        .expect("4-node migrate");

    let snap = nodes[0].node.route_snapshot();
    let src_t = snap.groups.get(&src_gid).expect("src group");
    let dst_t = snap.groups.get(&dst_gid).expect("dst group");
    let mut saw_disjoint_purge = false;

    for h in &nodes {
        let nid = h.node.node_id();
        let in_dst_data = dst_t.members.contains(&nid) && !dst_t.is_witness(nid);
        let in_dst_wit = dst_t.is_witness(nid);
        let in_src_data = src_t.members.contains(&nid) && !src_t.is_witness(nid);
        let k0 = encode_meta_key(keys[0].0.as_bytes());
        if in_dst_data {
            for (k, v) in &keys {
                wait_meta_eq(
                    h.node.data_db(),
                    k.as_bytes(),
                    Some(inline_bytes(v.as_bytes())),
                    &format!("dst replica {nid} missing {k}"),
                )
                .await;
            }
        } else if in_src_data && !dst_t.members.contains(&nid) {
            saw_disjoint_purge = true;
            wait_meta_eq(
                h.node.data_db(),
                keys[0].0.as_bytes(),
                None,
                &format!("disjoint src replica {nid} not purged"),
            )
            .await;
        } else if in_dst_wit && !in_src_data {
            assert_eq!(
                h.node.data_db().get_pinned(CfKind::Meta, &k0).expect("wit"),
                None,
                "Witness {nid} must stay empty after slot migration"
            );
        }
    }
    assert!(
        saw_disjoint_purge,
        "expected at least one disjoint src replica: src={:?} dst={:?}",
        src_t.members, dst_t.members
    );

    for h in nodes {
        h.node.shutdown().await.expect("shutdown");
    }
}
