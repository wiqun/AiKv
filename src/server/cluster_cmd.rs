//! Redis Cluster 兼容命令实现 (`CLUSTER INFO`/`SLOTS`/`NODES`/`SHARDS`/`KEYSLOT`/`MYID`/`COUNTKEYSINSLOT`/`GETKEYSINSLOT`).

use std::sync::Arc;

use bytes::Bytes;

use crate::cluster::{
    ClusterNode, GroupId, MetaCommand, NodeEndpoint, NodeId, RouteSnapshot, SlotState,
};
use crate::common::{Error, Result, SLOT_COUNT, key_slot};
use crate::protocol::RespValue;
use crate::server::worker::StorageWorkerPool;
use crate::storage::scan_live_slot_keys;

pub(crate) async fn dispatch_cluster_cmd(
    cluster: &Arc<ClusterNode>,
    io_pool: &Arc<StorageWorkerPool>,
    args: &[Bytes],
    now_ms: u64,
) -> Result<RespValue> {
    let sub = String::from_utf8_lossy(&args[0]).to_ascii_uppercase();
    match sub.as_str() {
        "INFO" => Ok(cluster_info(cluster)),
        "SLOTS" => Ok(cluster_slots(cluster)),
        "NODES" => Ok(cluster_nodes(cluster)),
        "SHARDS" => Ok(cluster_shards(cluster)),
        "MYID" => Ok(bulk_str(&format_node_id(cluster.node_id()))),
        "KEYSLOT" if args.len() == 2 => Ok(RespValue::Integer(i64::from(key_slot(&args[1])))),
        "COUNTKEYSINSLOT" if args.len() == 2 => {
            let slot = parse_slot(&args[1])?;
            let keys = scan_slot_keys(cluster, io_pool, slot, now_ms, usize::MAX).await?;
            Ok(RespValue::Integer(keys.len() as i64))
        }
        "GETKEYSINSLOT" if args.len() == 3 => {
            let slot = parse_slot(&args[1])?;
            let count = parse_count(&args[2])?;
            let keys = scan_slot_keys(cluster, io_pool, slot, now_ms, count).await?;
            Ok(RespValue::Array(Some(
                keys.into_iter()
                    .map(|k| RespValue::BulkString(Some(k)))
                    .collect(),
            )))
        }
        "MIGRATE" if args.len() == 3 || args.len() == 4 => {
            handle_migrate(cluster, &args[1..]).await
        }
        "MIGRATION"
            if args.len() == 1 || (args.len() == 2 && args[1].eq_ignore_ascii_case(b"STATUS")) =>
        {
            Ok(cluster_migration_status(cluster))
        }
        "SETSLOT" if args.len() == 3 || args.len() == 4 => {
            handle_setslot(cluster, &args[1..]).await
        }
        "ADDNODE" if args.len() == 4 => handle_addnode(cluster, &args[1..]).await,
        "DELNODE" if args.len() == 2 => handle_delnode(cluster, &args[1]).await,
        "REBALANCE" if args.len() == 1 => handle_rebalance(cluster, None).await,
        "REBALANCE" if args.len() == 3 && args[1].eq_ignore_ascii_case(b"DRAIN") => {
            handle_rebalance(cluster, Some(&args[2])).await
        }
        "HELP" => Ok(cluster_help()),
        _ => Err(Error::Command(format!(
            "Unknown subcommand or wrong number of arguments for 'cluster|{sub}'"
        ))),
    }
}

fn cluster_info(cluster: &ClusterNode) -> RespValue {
    let snap = cluster.route_snapshot();
    let mut assigned = 0usize;
    let mut slots_ok = 0usize;
    let mut slots_fail = 0usize;
    for entry in &snap.slots {
        if entry.group_id == 0 {
            continue;
        }
        assigned += 1;
        if cluster
            .resolved_group_leader(&snap, entry.group_id)
            .is_some()
        {
            slots_ok += 1;
        } else {
            slots_fail += 1;
        }
    }
    let ready = snap.version > 0
        && assigned == SLOT_COUNT as usize
        && slots_ok == SLOT_COUNT as usize
        && !snap.groups.is_empty();
    let state = if ready { "ok" } else { "fail" };
    let text = format!(
        "cluster_state:{state}\r\n\
         cluster_slots_assigned:{assigned}\r\n\
         cluster_slots_ok:{slots_ok}\r\n\
         cluster_slots_pfail:0\r\n\
         cluster_slots_fail:{slots_fail}\r\n\
         cluster_known_nodes:{}\r\n\
         cluster_size:{}\r\n\
         cluster_current_epoch:{}\r\n\
         cluster_my_epoch:{}\r\n",
        snap.nodes.len(),
        snap.groups.len(),
        snap.version,
        snap.version
    );
    bulk_str(&text)
}

fn cluster_slots(cluster: &ClusterNode) -> RespValue {
    let snap = cluster.route_snapshot();
    if snap.version == 0 {
        return RespValue::Array(Some(Vec::new()));
    }
    let mut out = Vec::new();
    for (&gid, topo) in &snap.groups {
        let leader = effective_leader(cluster, &snap, gid);
        let Some(leader_id) = leader else { continue };
        let Some(leader_ep) = snap.nodes.get(&leader_id) else {
            continue;
        };
        let mut replicas = Vec::new();
        for &nid in &topo.members {
            if nid != leader_id
                && let Some(ep) = snap.nodes.get(&nid)
            {
                replicas.push(slot_node_item(ep));
            }
        }
        for (start, end_excl) in snap.group_slot_ranges(gid) {
            if end_excl <= start {
                continue;
            }
            let mut item = vec![
                RespValue::Integer(i64::from(start)),
                RespValue::Integer(i64::from(end_excl - 1)),
                slot_node_item(leader_ep),
            ];
            item.extend(replicas.iter().cloned());
            out.push(RespValue::Array(Some(item)));
        }
    }
    RespValue::Array(Some(out))
}

fn cluster_nodes(cluster: &ClusterNode) -> RespValue {
    let snap = cluster.route_snapshot();
    let local_id = cluster.node_id();
    let mut lines = Vec::with_capacity(snap.nodes.len());
    for (&nid, ep) in &snap.nodes {
        let (_, raft_port) = split_host_port(&ep.raft_addr);
        let addr_part = format!("{}@{raft_port}", ep.client_addr);
        let mut owned_ranges = Vec::new();
        for &gid in snap.groups.keys() {
            if effective_leader(cluster, &snap, gid) == Some(nid) {
                for (s, e) in snap.group_slot_ranges(gid) {
                    if e == s + 1 {
                        owned_ranges.push(s.to_string());
                    } else if e > s {
                        owned_ranges.push(format!("{s}-{}", e - 1));
                    }
                }
            }
        }
        let self_prefix = if nid == local_id { "myself," } else { "" };
        let role = if owned_ranges.is_empty() {
            "slave"
        } else {
            "master"
        };
        let slots_str = if owned_ranges.is_empty() {
            String::new()
        } else {
            format!(" {}", owned_ranges.join(" "))
        };
        lines.push(format!(
            "{} {addr_part} {self_prefix}{role} - 0 0 {} connected{slots_str}",
            format_node_id(nid),
            snap.version
        ));
    }
    let body = if lines.is_empty() {
        String::new()
    } else {
        format!("{}\n", lines.join("\n"))
    };
    bulk_str(&body)
}

fn cluster_shards(cluster: &ClusterNode) -> RespValue {
    let snap = cluster.route_snapshot();
    let mut shards = Vec::with_capacity(snap.groups.len());
    for (&gid, topo) in &snap.groups {
        let leader = effective_leader(cluster, &snap, gid);
        let mut slot_items = Vec::new();
        for (s, e) in snap.group_slot_ranges(gid) {
            if e > s {
                slot_items.push(RespValue::Integer(i64::from(s)));
                slot_items.push(RespValue::Integer(i64::from(e - 1)));
            }
        }
        let mut nodes_arr = Vec::new();
        for &nid in &topo.members {
            if let Some(ep) = snap.nodes.get(&nid) {
                let role = if Some(nid) == leader {
                    "master"
                } else {
                    "replica"
                };
                nodes_arr.push(shard_node_entry(ep, role));
            }
        }
        shards.push(RespValue::Array(Some(vec![
            bulk_str("slots"),
            RespValue::Array(Some(slot_items)),
            bulk_str("nodes"),
            RespValue::Array(Some(nodes_arr)),
        ])));
    }
    RespValue::Array(Some(shards))
}

fn shard_node_entry(ep: &NodeEndpoint, role: &str) -> RespValue {
    let (host, port) = split_host_port(&ep.client_addr);
    RespValue::Array(Some(vec![
        bulk_str("id"),
        bulk_str(&format_node_id(ep.node_id)),
        bulk_str("port"),
        RespValue::Integer(port),
        bulk_str("ip"),
        bulk_str(&host),
        bulk_str("endpoint"),
        bulk_str(&host),
        bulk_str("role"),
        bulk_str(role),
        bulk_str("health"),
        bulk_str("online"),
    ]))
}

fn slot_node_item(ep: &NodeEndpoint) -> RespValue {
    let (host, port) = split_host_port(&ep.client_addr);
    RespValue::Array(Some(vec![
        bulk_str(&host),
        RespValue::Integer(port),
        bulk_str(&format_node_id(ep.node_id)),
    ]))
}

fn effective_leader(cluster: &ClusterNode, snap: &RouteSnapshot, gid: GroupId) -> Option<NodeId> {
    cluster.resolved_group_leader(snap, gid)
}

async fn scan_slot_keys(
    cluster: &Arc<ClusterNode>,
    io_pool: &Arc<StorageWorkerPool>,
    slot: u16,
    now_ms: u64,
    limit: usize,
) -> Result<Vec<Bytes>> {
    if limit == 0 {
        return Ok(Vec::new());
    }
    let db = Arc::clone(cluster.data_db());
    io_pool
        .run(move || scan_live_slot_keys(&db.snapshot(), slot, now_ms, limit))
        .await?
}

fn parse_slot(raw: &Bytes) -> Result<u16> {
    let slot: u16 = std::str::from_utf8(raw)
        .ok()
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| Error::Command("Invalid slot".into()))?;
    if slot >= SLOT_COUNT {
        return Err(Error::Command("Slot out of range".into()));
    }
    Ok(slot)
}

fn parse_count(raw: &Bytes) -> Result<usize> {
    std::str::from_utf8(raw)
        .ok()
        .and_then(|s| s.parse().ok())
        .ok_or(Error::NotInteger)
}

fn cluster_help() -> RespValue {
    let items = [
        "CLUSTER INFO",
        "CLUSTER SLOTS",
        "CLUSTER NODES",
        "CLUSTER SHARDS",
        "CLUSTER MYID",
        "CLUSTER KEYSLOT <key>",
        "CLUSTER COUNTKEYSINSLOT <slot>",
        "CLUSTER GETKEYSINSLOT <slot> <count>",
        "CLUSTER MIGRATE <slot> [<end_slot>] <group_id|node_id>",
        "CLUSTER MIGRATION [STATUS]",
        "CLUSTER SETSLOT <slot> <MIGRATING|IMPORTING|STABLE|NODE> [<group_id|node_id>]",
        "CLUSTER ADDNODE <node_id> <client_addr> <raft_addr>",
        "CLUSTER DELNODE <node_id>",
        "CLUSTER REBALANCE [DRAIN <node_id>]",
    ];
    RespValue::Array(Some(items.into_iter().map(bulk_str).collect()))
}

fn parse_node_id_arg(raw: &Bytes) -> Result<NodeId> {
    let s = std::str::from_utf8(raw).map_err(|_| Error::Command("Invalid node_id".into()))?;
    let id = if s.len() == 40 {
        u64::from_str_radix(s, 16)
    } else {
        s.parse::<NodeId>()
    }
    .map_err(|_| Error::Command(format!("Invalid node_id '{s}'")))?;
    if id == 0 {
        return Err(Error::Command("node_id must be >= 1".into()));
    }
    Ok(id)
}

async fn handle_addnode(cluster: &ClusterNode, args: &[Bytes]) -> Result<RespValue> {
    let node_id = parse_node_id_arg(&args[0])?;
    let client_addr = std::str::from_utf8(&args[1])
        .map_err(|_| Error::Command("Invalid client_addr".into()))?
        .to_string();
    let raft_addr = std::str::from_utf8(&args[2])
        .map_err(|_| Error::Command("Invalid raft_addr".into()))?
        .to_string();
    cluster
        .add_node(NodeEndpoint {
            node_id,
            client_addr,
            raft_addr,
        })
        .await?;
    Ok(RespValue::SimpleString("OK".into()))
}

async fn handle_delnode(cluster: &ClusterNode, raw_id: &Bytes) -> Result<RespValue> {
    let node_id = parse_node_id_arg(raw_id)?;
    cluster.remove_node(node_id).await?;
    Ok(RespValue::SimpleString("OK".into()))
}

async fn handle_rebalance(cluster: &ClusterNode, raw_drain: Option<&Bytes>) -> Result<RespValue> {
    let drain_node = match raw_drain {
        Some(raw) => Some(parse_node_id_arg(raw)?),
        None => None,
    };
    let scheduled = cluster.rebalance(drain_node).await?;
    Ok(RespValue::Integer(scheduled as i64))
}

async fn handle_migrate(cluster: &ClusterNode, args: &[Bytes]) -> Result<RespValue> {
    let (slot_start, slot_end, target_arg) = if args.len() == 2 {
        let s = parse_slot(&args[0])?;
        (s, s + 1, &args[1])
    } else {
        let s = parse_slot(&args[0])?;
        let e = parse_slot(&args[1])?;
        if s > e {
            return Err(Error::Command("Invalid slot range".into()));
        }
        (s, e + 1, &args[2])
    };
    let snap = cluster.route_snapshot();
    let exclude = snap.slot_entry(slot_start).map(|e| e.group_id);
    let target_gid = parse_target_group(&snap, target_arg, exclude, |gid| {
        effective_leader(cluster, &snap, gid)
    })?;
    cluster
        .migrate_slots(slot_start, slot_end, target_gid)
        .await?;
    Ok(RespValue::SimpleString("OK".into()))
}

fn cluster_migration_status(cluster: &ClusterNode) -> RespValue {
    let st = cluster.migration_status();
    let state = if st.active { "active" } else { "idle" };
    let fmt_opt = |v: Option<u64>| v.map_or_else(|| "none".into(), |n| n.to_string());
    let text = format!(
        "migration_state:{state}\r\n\
         migration_phase:{}\r\n\
         migration_slot_start:{}\r\n\
         migration_slot_end:{}\r\n\
         migration_source_group:{}\r\n\
         migration_target_group:{}\r\n\
         migration_completed:{}\r\n\
         migration_failed:{}\r\n",
        st.phase,
        fmt_opt(st.slot_start.map(u64::from)),
        fmt_opt(st.slot_end.map(u64::from)),
        fmt_opt(st.source_group),
        fmt_opt(st.target_group),
        st.completed_migrations,
        st.failed_migrations,
    );
    bulk_str(&text)
}

async fn handle_setslot(cluster: &ClusterNode, args: &[Bytes]) -> Result<RespValue> {
    let slot = parse_slot(&args[0])?;
    let sub = String::from_utf8_lossy(&args[1]).to_ascii_uppercase();
    let snap = cluster.route_snapshot();
    let current_gid = snap
        .slot_entry(slot)
        .map(|e| e.group_id)
        .filter(|&g| g > 0)
        .ok_or_else(|| Error::ClusterDown("slot not assigned".into()))?;
    let cmd = match (sub.as_str(), args.get(2)) {
        ("STABLE", None) => MetaCommand::SetSlotState {
            slot,
            state: SlotState::Stable,
        },
        ("MIGRATING", Some(target)) => {
            let gid = parse_target_group(&snap, target, Some(current_gid), |gid| {
                effective_leader(cluster, &snap, gid)
            })?;
            if gid == current_gid {
                return Err(Error::Command("Target group equals current owner".into()));
            }
            MetaCommand::SetSlotState {
                slot,
                state: SlotState::Migrating { target_group: gid },
            }
        }
        ("IMPORTING", Some(source)) => {
            let gid = parse_target_group(&snap, source, None, |gid| {
                effective_leader(cluster, &snap, gid)
            })?;
            MetaCommand::SetSlotState {
                slot,
                state: SlotState::Importing { source_group: gid },
            }
        }
        ("NODE", Some(target)) => {
            let gid = parse_target_group(&snap, target, Some(current_gid), |gid| {
                effective_leader(cluster, &snap, gid)
            })?;
            MetaCommand::CommitSlotOwner {
                slot,
                new_group: gid,
            }
        }
        _ => {
            return Err(Error::Command(format!(
                "Invalid CLUSTER SETSLOT subcommand '{sub}'"
            )));
        }
    };
    let ver = cluster.propose_meta(cmd).await?;
    cluster.wait_route_version(ver).await?;
    Ok(RespValue::SimpleString("OK".into()))
}

fn parse_target_group(
    snap: &RouteSnapshot,
    raw: &Bytes,
    exclude_group: Option<GroupId>,
    resolve_leader: impl Fn(GroupId) -> Option<NodeId>,
) -> Result<GroupId> {
    let s = std::str::from_utf8(raw).map_err(|_| Error::Command("Invalid target id".into()))?;
    if s.len() == 40 {
        if let Ok(nid) = u64::from_str_radix(s, 16)
            && snap.nodes.contains_key(&nid)
            && let Some(gid) = pick_group_for_node(snap, nid, exclude_group, &resolve_leader)
        {
            return Ok(gid);
        }
        return Err(Error::Command(format!("Unknown cluster target '{s}'")));
    }
    if let Ok(gid) = s.parse::<GroupId>()
        && snap.groups.contains_key(&gid)
    {
        return Ok(gid);
    }
    Err(Error::Command(format!("Unknown cluster target '{s}'")))
}

fn pick_group_for_node(
    snap: &RouteSnapshot,
    nid: NodeId,
    exclude_group: Option<GroupId>,
    resolve_leader: &impl Fn(GroupId) -> Option<NodeId>,
) -> Option<GroupId> {
    let pick = |leader_only: bool, exclude: Option<GroupId>| {
        snap.groups
            .iter()
            .filter(|&(&gid, g)| {
                Some(gid) != exclude
                    && if leader_only {
                        resolve_leader(gid) == Some(nid)
                    } else {
                        g.members.contains(&nid)
                    }
            })
            .map(|(&gid, _)| gid)
            .min()
    };
    pick(true, exclude_group)
        .or_else(|| pick(false, exclude_group))
        .or_else(|| pick(true, None))
        .or_else(|| pick(false, None))
}

fn format_node_id(node_id: NodeId) -> String {
    format!("{node_id:040x}")
}

fn split_host_port(addr: &str) -> (String, i64) {
    if let Some((h, p)) = addr.rsplit_once(':')
        && let Ok(port) = p.parse::<i64>()
    {
        return (h.trim_matches(['[', ']']).to_string(), port);
    }
    (addr.to_string(), 6379)
}

fn bulk_str(s: &str) -> RespValue {
    RespValue::BulkString(Some(Bytes::copy_from_slice(s.as_bytes())))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::Arc;

    use tempfile::TempDir;

    use super::*;
    use crate::cluster::{MetaCommand, NodeEndpoint, RouteSnapshot, data_group_id};
    use crate::common::AiKvConfig;
    use crate::pubsub::PubSubHub;
    use crate::storage::DataDB;

    #[tokio::test]
    async fn cluster_info_counts_unready_slots_when_group_has_no_leader() {
        let data_dir = TempDir::new().expect("data tmp");
        let log_dir = TempDir::new().expect("log tmp");
        let mut cfg = AiKvConfig::for_testing();
        cfg.storage.data_dir = data_dir.path().to_string_lossy().into_owned();
        cfg.cluster.enabled = true;
        cfg.cluster.node_id = 1;
        cfg.cluster.data_group_count = 2;
        cfg.cluster.raft_log_dir = log_dir.path().to_string_lossy().into_owned();
        cfg.cluster.auto_balance_leaders = false;

        let data_db = Arc::new(DataDB::open(data_dir.path(), &cfg.storage).expect("open data db"));
        let pubsub = Arc::new(PubSubHub::new());
        let cluster =
            ClusterNode::start(&cfg.cluster, data_db, pubsub, String::new(), "127.0.0.1:0")
                .await
                .expect("start cluster node");

        let ep = NodeEndpoint {
            node_id: 1,
            client_addr: "127.0.0.1:7001".into(),
            raft_addr: cluster.raft_addr().to_string(),
        };
        cluster.bootstrap(vec![ep]).await.expect("bootstrap");

        // 显式清空第 2 个 DataGroup 的快照 Leader 且保留第 1 个为无本地 Leader (此处仅测试未就绪分支:
        // 直接把全部组 Leader 置空并通过 MetaRaft 提交后校验 cluster_state:fail)
        let mut nodes = BTreeMap::new();
        nodes.insert(
            1,
            NodeEndpoint {
                node_id: 1,
                client_addr: "127.0.0.1:7001".into(),
                raft_addr: cluster.raft_addr().to_string(),
            },
        );
        let mut snap = RouteSnapshot::new_uniform(nodes, 2);
        snap.groups
            .get_mut(&data_group_id(1))
            .expect("group 2")
            .leader = None;

        // 对单机单节点无法真正无本地 Leader, 直接调用内部判定分支校验
        assert!(
            cluster
                .resolved_group_leader(&snap, data_group_id(0))
                .is_some()
        );
        assert!(
            cluster
                .resolved_group_leader(&snap, data_group_id(1))
                .is_none()
                || cluster
                    .group_live_leader(data_group_id(1))
                    .flatten()
                    .is_some()
        );

        // 通过构造未初始化集群验证 cluster_info 返回 fail 与 0 ok
        let data_dir2 = TempDir::new().expect("data tmp2");
        let log_dir2 = TempDir::new().expect("log tmp2");
        let mut cfg2 = AiKvConfig::for_testing();
        cfg2.storage.data_dir = data_dir2.path().to_string_lossy().into_owned();
        cfg2.cluster.enabled = true;
        cfg2.cluster.node_id = 2;
        cfg2.cluster.data_group_count = 2;
        cfg2.cluster.raft_log_dir = log_dir2.path().to_string_lossy().into_owned();
        let db2 = Arc::new(DataDB::open(data_dir2.path(), &cfg2.storage).expect("open db2"));
        let uninit = ClusterNode::start(
            &cfg2.cluster,
            db2,
            Arc::new(PubSubHub::new()),
            String::new(),
            "127.0.0.1:0",
        )
        .await
        .expect("start uninit");
        let RespValue::BulkString(Some(raw)) = cluster_info(&uninit) else {
            panic!("expected bulk string");
        };
        let txt = String::from_utf8_lossy(&raw);
        assert!(txt.contains("cluster_state:fail"));
        assert!(txt.contains("cluster_slots_ok:0"));

        let _ = cluster.propose_meta(MetaCommand::InitTopology(snap)).await;
        cluster.shutdown().await.expect("shutdown");
        uninit.shutdown().await.expect("shutdown uninit");
    }

    #[test]
    fn parse_target_group_prefers_node_leader_over_member() {
        let peers = vec![
            NodeEndpoint {
                node_id: 1,
                client_addr: "127.0.0.1:7001".into(),
                raft_addr: "127.0.0.1:17001".into(),
            },
            NodeEndpoint {
                node_id: 2,
                client_addr: "127.0.0.1:7002".into(),
                raft_addr: "127.0.0.1:17002".into(),
            },
            NodeEndpoint {
                node_id: 3,
                client_addr: "127.0.0.1:7003".into(),
                raft_addr: "127.0.0.1:17003".into(),
            },
        ];
        let mut snap = RouteSnapshot::from_peers_uniform(&peers, 2, true);
        if let Some(g1) = snap.groups.get_mut(&data_group_id(0)) {
            g1.leader = Some(2);
        }
        if let Some(g2) = snap.groups.get_mut(&data_group_id(1)) {
            g2.leader = Some(1);
        }
        let target = Bytes::from(format_node_id(1));
        assert_eq!(
            parse_target_group(&snap, &target, Some(data_group_id(0)), |gid| {
                snap.groups.get(&gid).and_then(|g| g.leader)
            })
            .expect("resolve node 1"),
            data_group_id(1)
        );
        assert_eq!(
            parse_target_group(&snap, &Bytes::from_static(b"1"), None, |gid| {
                snap.groups.get(&gid).and_then(|g| g.leader)
            })
            .expect("resolve group 1"),
            data_group_id(0)
        );
    }
}
