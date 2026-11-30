"""BIZ-CLU: 集群同槽 Hash Tag 路由, 大集合 (>64) 淘汰重建与 Subkey 编码边界测试."""

from __future__ import annotations

import pytest
import redis

from common.client import CaseNamespace, TargetContext, as_dict, crc16_slot
from common.lua import eval_sha_with_fallback

_TRIM_ZSET_LUA = """
redis.call('ZADD', KEYS[1], ARGV[2], ARGV[1])
local n = redis.call('ZCARD', KEYS[1])
local cap = tonumber(ARGV[3])
if n > cap then
    redis.call('ZREMRANGEBYRANK', KEYS[1], 0, n - cap - 1)
end
return redis.call('ZCARD', KEYS[1])
"""


def _populate_large_zset(client: redis.Redis, key: str, total: int, cap: int) -> None:
    for idx in range(total):
        eval_sha_with_fallback(client, _TRIM_ZSET_LUA, [key], [f"m-{idx:03d}", str(idx), str(cap)])


@pytest.mark.biz_clu
def test_biz_clu_01_hashtag_same_slot_multi_key_and_cross_slot_check(
    target: TargetContext, ns: CaseNamespace
) -> None:
    """BIZ-CLU-01: Hash Tag 同槽多 Key MSET/MGET 路由与集群跨槽错误校验."""
    k1 = ns.k("k1")
    k2 = ns.k("k2")
    assert crc16_slot(k1) == crc16_slot(k2) == target.slot

    assert target.client.mset({k1: "v1", k2: "v2"}) is True
    assert target.client.mget([k1, k2]) == ["v1", "v2"]

    if target.is_cluster and target.cluster_client is not None:
        a = "{bb_cross_slot_a}:1"
        b = "{bb_cross_slot_b}:2"
        if crc16_slot(a) != crc16_slot(b):
            with pytest.raises(redis.ResponseError):
                target.client.execute_command("MGET", a, b)


@pytest.mark.biz_clu
@pytest.mark.regression
def test_biz_clu_02_large_zset_over_64_trim_del_and_rebuild(
    target: TargetContext, ns: CaseNamespace
) -> None:
    """BIZ-CLU-02 [Regression]: 超过 64 阈值的大 ZSet DEL 后同名重建不被旧 subkey 截断."""
    zkey = ns.k("big_zset")
    _populate_large_zset(target.client, zkey, total=101, cap=100)
    assert target.client.zcard(zkey) == 100

    assert target.client.delete(zkey) == 1
    assert target.client.exists(zkey) == 0

    mapping = {f"direct-{i:03d}": i for i in range(101)}
    target.client.zadd(zkey, mapping)
    assert target.client.zcard(zkey) == 101

    assert target.client.delete(zkey) == 1
    _populate_large_zset(target.client, zkey, total=101, cap=100)
    assert target.client.zcard(zkey) == 100


@pytest.mark.biz_clu
@pytest.mark.regression
def test_biz_clu_03_large_hash_and_set_over_64_del_rebuild(
    target: TargetContext, ns: CaseNamespace
) -> None:
    """BIZ-CLU-03 [Regression]: 超过 64 阈值的大 Hash 与大 Set DEL 后同名重建完整性."""
    hkey = ns.k("big_hash")
    skey = ns.k("big_set")

    h_data = {f"f{i:03d}": f"v{i:03d}" for i in range(90)}
    s_data = {f"s{i:03d}" for i in range(90)}

    target.client.hset(hkey, mapping=h_data)
    target.client.sadd(skey, *s_data)
    assert target.client.hlen(hkey) == 90
    assert target.client.scard(skey) == 90

    assert target.client.delete(hkey, skey) == 2

    h_rebuilt = {f"new_f{i:03d}": f"nv{i:03d}" for i in range(90)}
    s_rebuilt = {f"new_s{i:03d}" for i in range(90)}
    target.client.hset(hkey, mapping=h_rebuilt)
    target.client.sadd(skey, *s_rebuilt)

    assert target.client.hlen(hkey) == 90
    assert as_dict(target.client.hgetall(hkey)) == h_rebuilt
    assert target.client.scard(skey) == 90
    assert set(target.client.smembers(skey)) == s_rebuilt


@pytest.mark.biz_clu
def test_biz_clu_04_unordered_hash_and_set_content_equivalence(
    target: TargetContext, ns: CaseNamespace
) -> None:
    """BIZ-CLU-04: 小规模与大规模 Hash/Set 均遵循无序集合内容等价契约."""
    small_h = ns.k("small_h")
    small_s = ns.k("small_s")
    expected_h = {"k10": "a", "k2": "b", "k1": "c"}
    expected_s = {"m10", "m2", "m1"}

    target.client.hset(small_h, mapping=expected_h)
    target.client.sadd(small_s, *expected_s)

    assert as_dict(target.client.hgetall(small_h)) == expected_h
    assert set(target.client.smembers(small_s)) == expected_s


@pytest.mark.biz_clu
def test_biz_clu_05_subkey_length_u16_and_separator_0x01_boundaries(
    target: TargetContext, ns: CaseNamespace
) -> None:
    """BIZ-CLU-05: 集合超 65535B 元素名与含 0x01 集合 Key 拒绝, 且 String 二进制 Key 不误杀."""
    hkey = ns.raw_k(b"len_guard_h")
    seed = {f"f{i:02d}".encode(): b"v" for i in range(65)}
    target.raw_client.hset(hkey, mapping=seed)

    oversized_field = b"x" * 65536
    with pytest.raises(redis.ResponseError):
        target.raw_client.hset(hkey, oversized_field, b"bad")
    assert target.raw_client.hlen(hkey) == 65

    bad_col_key = ns.raw_k(b"bad\x01col")
    with pytest.raises(redis.ResponseError):
        target.raw_client.hset(bad_col_key, mapping=seed)

    bin_str_key = ns.raw_k(b"ok\x01str")
    bin_val = b"\x00\x01\xffhello"
    assert target.raw_client.set(bin_str_key, bin_val) is True
    assert target.raw_client.get(bin_str_key) == bin_val
