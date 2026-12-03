"""[FC] 四大集合 CRUD/范围查询/空清理及通用键过期, SCAN 与错误语义契约."""

from __future__ import annotations

import pytest
import redis

from common.target import CaseNamespace, TargetContext


@pytest.mark.core
def test_collections_crud_ranges_and_empty_cleanup(
    target: TargetContext, ns: CaseNamespace
) -> None:
    """校验 Hash/Set/List/ZSet 完整 CRUD, 区间操作及清空最后一个元素后自动删键."""
    c = target.client

    hk = ns.k("hash")
    assert c.hset(hk, mapping={"f1": "v1", "f2": "v2"}) == 2
    assert c.hsetnx(hk, "f1", "vx") == 0
    assert c.hget(hk, "f1") == "v1"
    assert c.hmget(hk, "f1", "f2", "missing") == ["v1", "v2", None]
    assert c.hdel(hk, "f1", "f2") == 2
    assert c.exists(hk) == 0

    sk = ns.k("set")
    assert c.sadd(sk, "a", "b", "c") == 3
    assert c.scard(sk) == 3
    assert c.sismember(sk, "b") == 1
    assert c.srem(sk, "a", "b", "c") == 3
    assert c.exists(sk) == 0

    lk = ns.k("list")
    assert c.rpush(lk, "x", "y") == 2
    assert c.lpush(lk, "w") == 3
    assert c.lrange(lk, 0, -1) == ["w", "x", "y"]
    assert c.linsert(lk, "BEFORE", "x", "m") == 4
    assert c.lset(lk, 0, "w2") is True
    assert c.lrem(lk, 1, "m") == 1
    assert c.ltrim(lk, 1, -1) is True
    assert c.lpop(lk) == "x"
    assert c.rpop(lk) == "y"
    assert c.exists(lk) == 0

    zk = ns.k("zset")
    assert c.zadd(zk, {"m1": 1.0, "m2": 2.5, "m3": 4.0}) == 3
    assert float(c.zincrby(zk, 0.5, "m1")) == 1.5
    assert c.execute_command("ZRANGEBYSCORE", zk, "1.0", "3.0", "WITHSCORES") == [
        "m1",
        "1.5",
        "m2",
        "2.5",
    ]
    assert float(c.zscore(zk, "m2")) == 2.5
    assert c.zrem(zk, "m1", "m2", "m3") == 3
    assert c.exists(zk) == 0


@pytest.mark.core
def test_key_ttl_scan_and_error_semantics(
    target: TargetContext, ns: CaseNamespace
) -> None:
    """校验通用键过期, SCAN 游标遍历, UNLINK, WRONGTYPE 冲突与参数错误语义."""
    c = target.client
    k1 = ns.k("k1")
    k2 = ns.k("k2")
    s1 = ns.k("scan_a")
    s2 = ns.k("scan_b")

    c.set(k1, "val", ex=30)
    assert c.type(k1) == "string"
    assert c.pttl(k1) > 0
    assert c.persist(k1) is True
    assert c.ttl(k1) == -1
    assert c.expire(k1, 20) is True
    assert c.ttl(k1) > 0

    c.set(s1, "1")
    c.set(s2, "2")
    matched = set(c.scan_iter(match=f"{ns.k('scan_')}*", count=100))
    assert {s1, s2}.issubset(matched)

    assert c.unlink(k1) == 1
    assert c.exists(k1) == 0

    # 回归: 超过单批 COUNT 的多键边 SCAN 边 DEL 不得漏删
    scan_del_prefix = ns.k("scandel_")
    expected_keys = {f"{scan_del_prefix}{idx:04d}" for idx in range(320)}
    for k in expected_keys:
        c.set(k, "1")
    deleted = 0
    for k in c.scan_iter(match=f"{scan_del_prefix}*", count=50):
        deleted += c.delete(k)
    assert deleted == len(expected_keys)
    assert list(c.scan_iter(match=f"{scan_del_prefix}*", count=50)) == []

    # 回归: PEXPIRE 与 Lua 内 SSCAN
    pk = ns.k("pexp")
    c.set(pk, "v")
    assert c.pexpire(pk, 5000) is True
    assert c.pttl(pk) > 0

    sk = ns.k("sscan_lua")
    c.sadd(sk, *[str(i) for i in range(150)])
    lua_sscan = """
    local out = {}
    local cur = '0'
    repeat
        local r = redis.call('SSCAN', KEYS[1], cur, 'COUNT', 40)
        cur = r[1]
        for _, v in ipairs(r[2]) do
            out[#out + 1] = v
        end
    until cur == '0'
    return out
    """
    members = target.eval_sha(lua_sscan, [sk], [])
    assert set(members) == {str(i) for i in range(150)}

    with pytest.raises(redis.ResponseError, match="WRONGTYPE"):
        c.hset(k2, "f", "v")
        c.get(k2)

    with pytest.raises(redis.ResponseError):
        c.execute_command("SET", k2)
    with pytest.raises(redis.ResponseError):
        c.execute_command("NOSUCHCMD_AIKV")
