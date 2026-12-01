"""[FC] 集群拓扑查询, 跨槽拦截, MOVED 重定向与 READONLY 副本读契约."""

from __future__ import annotations

import pytest
import redis
from redis.exceptions import MovedError

from common.target import CaseNamespace, TargetContext, crc16_slot


@pytest.mark.core
@pytest.mark.cluster_only
def test_cluster_topology_and_cross_slot_guard(
    target: TargetContext, ns: CaseNamespace
) -> None:
    """校验集群拓扑命令与跨槽多键请求拦截."""
    if not target.is_cluster:
        pytest.skip("仅集群模式执行")

    c = target.client
    info = str(c.execute_command("CLUSTER", "INFO"))
    assert "cluster_state:ok" in info
    assert "cluster_slots_assigned:16384" in info
    assert len(c.execute_command("CLUSTER", "SLOTS")) >= 1
    assert "connected" in str(c.execute_command("CLUSTER", "NODES"))
    assert len(c.execute_command("CLUSTER", "SHARDS")) >= 1
    assert len(str(c.execute_command("CLUSTER", "MYID"))) == 40
    assert "migration_state:" in str(c.execute_command("CLUSTER", "MIGRATION", "STATUS"))

    k = ns.k("topo")
    slot = crc16_slot(k)
    assert int(c.execute_command("CLUSTER", "KEYSLOT", k)) == slot
    c.set(k, "1")
    assert int(c.execute_command("CLUSTER", "COUNTKEYSINSLOT", slot)) >= 1
    keys = c.execute_command("CLUSTER", "GETKEYSINSLOT", slot, 1000)
    assert k in keys

    other_k = f"{{{ns.prefix}:other_{slot + 1}}}:k"
    target.track_cleanup_pattern(f"{{{ns.prefix}:other_{slot + 1}}}:*")
    with pytest.raises(redis.ResponseError, match="CROSSSLOT|hash to the same slot"):
        c.execute_command("MGET", k, other_k)


@pytest.mark.core
@pytest.mark.cluster_only
def test_cluster_moved_redirect_and_readonly_replica(
    target: TargetContext, ns: CaseNamespace
) -> None:
    """校验非 Leader 节点返回 MOVED 重定向, 及 READONLY 连接允许读取副本数据."""
    if not target.is_cluster or target.cluster_client is None:
        pytest.skip("仅集群模式执行")

    slots = target.client.execute_command("CLUSTER", "SLOTS")
    primary_ep = (target.primary_host, target.primary_port)
    foreign_entry = next(
        (
            e
            for e in slots
            if (str(e[2][0]) or target.primary_host, int(e[2][1])) != primary_ep
        ),
        None,
    )
    if foreign_entry is not None:
        foreign_slot = int(foreign_entry[0])
        foreign_tag = next(
            f"{{mv_{i}}}"
            for i in range(200000)
            if crc16_slot(f"{{mv_{i}}}") == foreign_slot
        )
        foreign_key = f"{foreign_tag}:k"
        target.track_cleanup_pattern(f"{foreign_tag}:*")
        target.cluster_client.set(foreign_key, "moved_ok")
        with pytest.raises(MovedError, match=f"^{foreign_slot} "):
            target.client.get(foreign_key)

    first_replicas = slots[0][3:]
    if not first_replicas:
        pytest.skip("当前集群未配置副本节点, 跳过 READONLY 校验")
    rep_host = str(first_replicas[0][0]) or target.primary_host
    rep_port = int(first_replicas[0][1])

    k_ro = ns.k("ro_check")
    target.client.set(k_ro, "replica_ok")
    rep_conn = target.make_connection(decode_responses=True, host=rep_host, port=rep_port)
    assert rep_conn.execute_command("READONLY") in (True, "OK")
    assert rep_conn.get(k_ro) in ("replica_ok", None)
