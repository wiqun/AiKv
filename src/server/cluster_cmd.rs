//! Redis Cluster 兼容命令实现 (`CLUSTER INFO`/`SLOTS`/`NODES`/`SHARDS`/`KEYSLOT`/`MYID`/`COUNTKEYSINSLOT`/`GETKEYSINSLOT`).

use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use bytes::Bytes;

use crate::cluster::{ClusterNode, GroupId, NodeEndpoint, NodeId, RouteSnapshot};
use crate::codec::{decode_meta_header, decode_meta_key};
use crate::common::{Error, Result, SLOT_COUNT, key_slot};
use crate::protocol::RespValue;
use crate::server::worker::StorageWorkerPool;
use crate::storage::{CfKind, StoreView};

pub(crate) async fn dispatch_cluster_cmd(
    cluster: &Arc<ClusterNode>,
    io_pool: &Arc<StorageWorkerPool>,
    args: &[Bytes],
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
            let keys = scan_slot_keys(cluster, io_pool, slot, usize::MAX).await?;
            Ok(RespValue::Integer(keys.len() as i64))
        }
        "GETKEYSINSLOT" if args.len() == 3 => {
            let slot = parse_slot(&args[1])?;
            let count = parse_count(&args[2])?;
            let keys = scan_slot_keys(cluster, io_pool, slot, count).await?;
            Ok(RespValue::Array(Some(
                keys.into_iter()
                    .map(|k| RespValue::BulkString(Some(k)))
                    .collect(),
            )))
        }
        "HELP" => Ok(cluster_help()),
        _ => Err(Error::Command(format!(
            "Unknown subcommand or wrong number of arguments for 'cluster|{sub}'"
        ))),
    }
}

fn cluster_info(cluster: &ClusterNode) -> RespValue {
    let snap = cluster.route_snapshot();
    let assigned = snap.slots.iter().filter(|e| e.group_id > 0).count();
    let ready = snap.version > 0 && assigned == SLOT_COUNT as usize && !snap.groups.is_empty();
    let state = if ready { "ok" } else { "fail" };
    let text = format!(
        "cluster_state:{state}\r\n\
         cluster_slots_assigned:{assigned}\r\n\
         cluster_slots_ok:{assigned}\r\n\
         cluster_slots_pfail:0\r\n\
         cluster_slots_fail:0\r\n\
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
                    if e > s {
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
    cluster
        .group_current_leader(gid)
        .or_else(|| snap.groups.get(&gid).and_then(|g| g.leader))
}

async fn scan_slot_keys(
    cluster: &Arc<ClusterNode>,
    io_pool: &Arc<StorageWorkerPool>,
    slot: u16,
    limit: usize,
) -> Result<Vec<Bytes>> {
    if limit == 0 {
        return Ok(Vec::new());
    }
    let db = Arc::clone(cluster.data_db());
    io_pool
        .run(move || {
            let now_ms = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_millis() as u64)
                .unwrap_or(0);
            let start = slot.to_be_bytes().to_vec();
            let end = slot.saturating_add(1).to_be_bytes().to_vec();
            let end_opt = if slot == SLOT_COUNT - 1 {
                None
            } else {
                Some(end.as_slice())
            };
            let snap = db.snapshot();
            let mut out = Vec::new();
            snap.scan_range(CfKind::Meta, &start, end_opt, false, &mut |k, v| {
                if let Ok(hdr) = decode_meta_header(v)
                    && (hdr.expire_ms == 0 || hdr.expire_ms > now_ms)
                    && let Ok((_, user_key)) = decode_meta_key(k)
                {
                    out.push(Bytes::copy_from_slice(user_key));
                    if out.len() >= limit {
                        return Ok(false);
                    }
                }
                Ok(true)
            })?;
            Ok::<_, Error>(out)
        })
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
    ];
    RespValue::Array(Some(items.into_iter().map(bulk_str).collect()))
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
