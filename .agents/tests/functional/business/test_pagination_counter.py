"""BIZ-PAGE: 分块游标分页, 多维索引惰性过期, 滑动窗口限额与并发计数测试."""

from __future__ import annotations

from concurrent.futures import ThreadPoolExecutor
import time

import pytest

from common.client import CaseNamespace, TargetContext
from common.lua import eval_sha_with_fallback

_CHUNK_APPEND_LUA = """
local ckey = KEYS[1]
local map_key = KEYS[2]
local z_prefix = ARGV[1]
local h_prefix = ARGV[2]
local item_id = ARGV[3]
local payload = ARGV[4]
local limit = tonumber(ARGV[5])

if redis.call('HEXISTS', map_key, item_id) == 1 then
    return 0
end
local seq = redis.call('INCR', ckey)
local block_idx = math.floor((seq - 1) / limit)
local zkey = z_prefix .. ':' .. tostring(block_idx)
local hkey = h_prefix .. ':' .. tostring(block_idx)
local cursor = redis.call('HINCRBY', hkey, '-1', 1)
redis.call('ZADD', zkey, cursor, item_id)
redis.call('HSET', hkey, item_id, payload)
redis.call('HSET', map_key, item_id, tostring(block_idx))
return 1
"""

_SIX_DIM_ADD_LUA = """
local exp_z = KEYS[7]
local item_id = ARGV[1]
local score = tonumber(ARGV[2])
local expire_at = tonumber(ARGV[3])
for i = 1, 6 do
    redis.call('ZADD', KEYS[i], score, item_id)
end
redis.call('ZADD', exp_z, expire_at, item_id)
return 1
"""

_SIX_DIM_QUERY_LUA = """
local dim_z = KEYS[1]
local exp_z = KEYS[2]
local now_ts = tonumber(ARGV[1])
local min_s = (ARGV[2] == '-1') and '-inf' or ARGV[2]
local max_s = (ARGV[3] == '-1') and '+inf' or ARGV[3]

local expired = redis.call('ZRANGEBYSCORE', exp_z, '-inf', now_ts)
for _, id in ipairs(expired) do
    redis.call('ZREM', exp_z, id)
    redis.call('ZREM', dim_z, id)
end
return redis.call('ZRANGEBYSCORE', dim_z, min_s, max_s)
"""

_SLIDING_QUOTA_LUA = """
local zkey = KEYS[1]
local hkey = KEYS[2]
local now_ts = tonumber(ARGV[1])
local win_sec = tonumber(ARGV[2])
local max_quota = tonumber(ARGV[3])
local req_id = ARGV[4]
local amount = tonumber(ARGV[5])

local cutoff = now_ts - win_sec
local old = redis.call('ZRANGEBYSCORE', zkey, '-inf', cutoff)
if #old > 0 then
    redis.call('ZREMRANGEBYSCORE', zkey, '-inf', cutoff)
    for _, id in ipairs(old) do
        redis.call('HDEL', hkey, id)
    end
end

local alive = redis.call('ZRANGE', zkey, 0, -1)
local sum = 0
for _, id in ipairs(alive) do
    sum = sum + tonumber(redis.call('HGET', hkey, id) or '0')
end
if sum + amount > max_quota then
    return 0
end
redis.call('ZADD', zkey, now_ts, req_id)
redis.call('HSET', hkey, req_id, tostring(amount))
return sum + amount
"""

_EXPIREAT_TOPN_LUA = """
local zkey = KEYS[1]
local now_ts = tonumber(ARGV[1])
local exp_at = tonumber(ARGV[2])
local top_n = tonumber(ARGV[3])
local member = ARGV[4]
local score = tonumber(ARGV[5])

redis.call('ZREMRANGEBYSCORE', zkey, '-inf', '(' .. tostring(now_ts))
redis.call('ZADD', zkey, score, member)
local cnt = redis.call('ZCARD', zkey)
if cnt > top_n then
    redis.call('ZREMRANGEBYRANK', zkey, 0, cnt - top_n - 1)
end
redis.call('EXPIREAT', zkey, exp_at)
return redis.call('ZCARD', zkey)
"""

_DAILY_SENTINEL_CAS_DEL_LUA = """
local zkey = KEYS[1]
local hkey = KEYS[2]
local member = ARGV[1]
local expected_score = tonumber(ARGV[2])
local expected_val = ARGV[3]

local cur_score = redis.call('ZSCORE', zkey, member)
local cur_val = redis.call('HGET', hkey, member)
if not cur_score or tonumber(cur_score) ~= expected_score or cur_val ~= expected_val then
    return 0
end
redis.call('ZREM', zkey, member)
redis.call('HDEL', hkey, member)
redis.call('ZINCRBY', zkey, -1, '__count__')
return 1
"""


@pytest.mark.biz_page
def test_biz_page_01_chunked_zset_hash_cursor_and_idempotency(
    target: TargetContext, ns: CaseNamespace
) -> None:
    """BIZ-PAGE-01: ZSet+Hash 分块游标 (-1 字段) 自动翻块, 幂等去重与倒序分页."""
    ckey = ns.k("seq")
    mkey = ns.k("map")
    zp = ns.k("bz")
    hp = ns.k("bh")

    items = [f"item{i}" for i in range(1, 9)] + ["item1", "item3"]
    added = [
        eval_sha_with_fallback(
            target.client, _CHUNK_APPEND_LUA, [ckey, mkey], [zp, hp, it, f"p-{it}", "3"]
        )
        for it in items
    ]
    assert sum(added) == 8
    assert target.client.zcard(f"{zp}:0") == 3
    assert target.client.zcard(f"{zp}:1") == 3
    assert target.client.zcard(f"{zp}:2") == 2
    assert target.client.hget(f"{hp}:0", "-1") == "3"

    page_ids = target.client.zrevrangebyscore(f"{zp}:1", "+inf", "-inf")
    assert page_ids == ["item6", "item5", "item4"]
    assert target.client.hmget(f"{hp}:1", *page_ids) == ["p-item6", "p-item5", "p-item4"]


@pytest.mark.biz_page
def test_biz_page_02_six_dim_zset_index_and_lazy_expiry(
    target: TargetContext, ns: CaseNamespace
) -> None:
    """BIZ-PAGE-02: 6 维 ZSet 索引原子写入与按查询维度惰性过期清理 (-1 转无穷边界)."""
    dims = [ns.k(f"d{i}") for i in range(6)]
    exp_z = ns.k("exp")
    eval_sha_with_fallback(target.client, _SIX_DIM_ADD_LUA, [*dims, exp_z], ["r1", "10", "100"])
    eval_sha_with_fallback(target.client, _SIX_DIM_ADD_LUA, [*dims, exp_z], ["r2", "20", "500"])

    alive = eval_sha_with_fallback(
        target.client, _SIX_DIM_QUERY_LUA, [dims[2], exp_z], ["200", "-1", "-1"]
    )
    assert alive == ["r2"]
    assert target.client.zscore(dims[2], "r1") is None


@pytest.mark.biz_page
def test_biz_page_03_sliding_window_prune_and_quota_limit(
    target: TargetContext, ns: CaseNamespace
) -> None:
    """BIZ-PAGE-03: 时间滑动窗口惰性清理与跨结构限额校验."""
    zkey = ns.k("win_z")
    hkey = ns.k("win_h")
    assert eval_sha_with_fallback(
        target.client, _SLIDING_QUOTA_LUA, [zkey, hkey], ["100", "60", "100", "req1", "60"]
    ) == 60
    assert eval_sha_with_fallback(
        target.client, _SLIDING_QUOTA_LUA, [zkey, hkey], ["110", "60", "100", "req2", "50"]
    ) == 0
    # 到 t=170 时 req1 (t=100 <= 170-60) 被清理, req3 (amount=80) 允许通过.
    assert eval_sha_with_fallback(
        target.client, _SLIDING_QUOTA_LUA, [zkey, hkey], ["170", "60", "100", "req3", "80"]
    ) == 80


@pytest.mark.biz_page
def test_biz_page_04_concurrent_counters_expireat_and_topn_trim(
    target: TargetContext, ns: CaseNamespace
) -> None:
    """BIZ-PAGE-04: 多线程并发 INCR/HINCRBY 计数零丢失与 EXPIREAT + TopN 截断."""
    str_cnt = ns.k("scnt")
    hash_cnt = ns.k("hcnt")

    def _worker(_: int) -> None:
        conn = target.make_connection(decode_responses=True)
        for _ in range(10):
            conn.incr(str_cnt)
            conn.hincrby(hash_cnt, "total", 2)

    with ThreadPoolExecutor(max_workers=6) as pool:
        list(pool.map(_worker, range(6)))

    assert int(target.client.get(str_cnt)) == 60
    assert int(target.client.hget(hash_cnt, "total")) == 120

    zkey = ns.k("topn")
    exp_at = int(time.time()) + 120
    for idx in range(1, 6):
        eval_sha_with_fallback(
            target.client, _EXPIREAT_TOPN_LUA, [zkey], ["100", str(exp_at), "3", f"u{idx}", str(100 + idx)]
        )
    assert target.client.zrange(zkey, 0, -1) == ["u3", "u4", "u5"]
    assert target.client.ttl(zkey) > 0


@pytest.mark.biz_page
def test_biz_page_05_daily_zset_negative_sentinel_and_cas_snapshot_del(
    target: TargetContext, ns: CaseNamespace
) -> None:
    """BIZ-PAGE-05: ZSet 负 Score 哨兵计数与 CAS 条件快照删除."""
    zkey = ns.k("daily_z")
    hkey = ns.k("daily_h")
    target.client.zadd(zkey, {"__count__": -100, "msg1": 500})
    target.client.zincrby(zkey, 1, "__count__")
    target.client.hset(hkey, "msg1", "snap_v1")

    assert eval_sha_with_fallback(
        target.client, _DAILY_SENTINEL_CAS_DEL_LUA, [zkey, hkey], ["msg1", "500", "wrong_snap"]
    ) == 0
    assert float(target.client.zscore(zkey, "msg1")) == 500.0

    assert eval_sha_with_fallback(
        target.client, _DAILY_SENTINEL_CAS_DEL_LUA, [zkey, hkey], ["msg1", "500", "snap_v1"]
    ) == 1
    assert float(target.client.zscore(zkey, "__count__")) == -100.0
    assert target.client.hget(hkey, "msg1") is None
