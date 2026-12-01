"""[FC] 基础 RESP2/RESP3 协议, 二进制安全数据类型与集群拓扑黑盒契约."""

from __future__ import annotations

import pytest
import redis

from common.client import CaseNamespace, TargetContext, crc16_slot


@pytest.mark.core
def test_resp_handshake_and_binary_string_lifecycle(target: TargetContext, ns: CaseNamespace) -> None:
    """校验 PING/ECHO, HELLO 2/3, 二进制安全字符串, 64 KiB 分块与原子计数 TTL 保留."""
    c = target.client
    raw = target.raw_client

    assert c.ping() is True
    assert c.echo("hello_aikv") == "hello_aikv"

    hello2 = target.make_connection()
    info2 = hello2.execute_command("HELLO", 2)
    assert info2 is not None
    hello3 = target.make_connection()
    info3 = hello3.execute_command("HELLO", 3)
    assert info3 is not None

    bin_k = ns.raw_k(b"bin\x00key\r\n")
    bin_v = b"\x00\x01\xff\r\nhello"
    raw.set(bin_k, bin_v)
    assert raw.get(bin_k) == bin_v

    empty_k = ns.raw_k(b"empty")
    raw.set(empty_k, b"")
    assert raw.get(empty_k) == b""

    big_k = ns.raw_k(b"big64k")
    big_v = b"A" * 65536
    raw.set(big_k, big_v)
    assert raw.get(big_k) == big_v

    cnt_k = ns.k("cnt")
    c.set(cnt_k, "10", ex=60)
    assert c.incr(cnt_k) == 11
    assert c.decr(cnt_k) == 10
    assert float(c.incrbyfloat(cnt_k, 1.5)) == 11.5
    assert c.ttl(cnt_k) > 0

    m1, m2 = ns.k("m1"), ns.k("m2")
    assert c.mset({m1: "v1", m2: "v2"}) is True
    assert c.mget([m1, m2]) == ["v1", "v2"]
    assert c.msetnx({m1: "vx", ns.k("m3"): "v3"}) == 0
    assert c.get(m1) == "v1"


@pytest.mark.core
def test_collections_crud_and_empty_cleanup(target: TargetContext, ns: CaseNamespace) -> None:
    """校验 Hash/Set/List/ZSet 基础 CRUD 及清空最后一个元素后自动删键."""
    c = target.client

    hk = ns.k("hash")
    assert c.hset(hk, mapping={"f1": "v1", "f2": "v2"}) == 2
    assert c.hget(hk, "f1") == "v1"
    assert c.hdel(hk, "f1", "f2") == 2
    assert c.exists(hk) == 0

    sk = ns.k("set")
    assert c.sadd(sk, "a", "b") == 2
    assert c.scard(sk) == 2
    assert c.srem(sk, "a", "b") == 2
    assert c.exists(sk) == 0

    lk = ns.k("list")
    assert c.rpush(lk, "x", "y") == 2
    assert c.lrange(lk, 0, -1) == ["x", "y"]
    assert c.lpop(lk) == "x"
    assert c.rpop(lk) == "y"
    assert c.exists(lk) == 0

    zk = ns.k("zset")
    assert c.zadd(zk, {"m1": 1.0, "m2": 2.5}) == 2
    assert c.zrange(zk, 0, -1) == ["m1", "m2"]
    assert float(c.zscore(zk, "m2")) == 2.5
    assert c.zrem(zk, "m1", "m2") == 2
    assert c.exists(zk) == 0


@pytest.mark.core
def test_key_ttl_and_error_semantics(target: TargetContext, ns: CaseNamespace) -> None:
    """校验通用键过期, DEL/UNLINK, WRONGTYPE 冲突与参数错误语义."""
    c = target.client
    k1 = ns.k("k1")
    k2 = ns.k("k2")

    c.set(k1, "val", ex=30)
    assert c.type(k1) == "string"
    assert c.pttl(k1) > 0
    assert c.persist(k1) is True
    assert c.ttl(k1) == -1
    assert c.expire(k1, 20) is True
    assert c.ttl(k1) > 0
    assert c.unlink(k1) == 1
    assert c.exists(k1) == 0

    with pytest.raises(redis.ResponseError, match="WRONGTYPE"):
        c.hset(k2, "f", "v")
        c.get(k2)

    with pytest.raises(redis.ResponseError):
        c.execute_command("SET", k2)
    with pytest.raises(redis.ResponseError):
        c.execute_command("NOSUCHCMD_AIKV")


@pytest.mark.core
@pytest.mark.cluster_only
def test_cluster_topology_and_cross_slot_guard(target: TargetContext, ns: CaseNamespace) -> None:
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
