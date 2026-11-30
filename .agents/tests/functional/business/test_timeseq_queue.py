"""BIZ-TS: 三层时序分段索引, 递归参数展开与 53-bit 延迟/死信队列测试."""

from __future__ import annotations

import pytest

from common.client import CaseNamespace, TargetContext
from common.lua import LUA_RECURSIVE_TVALUES, eval_sha_with_fallback

_TS_APPEND_LUA = """
local prex = KEYS[1]
local id = ARGV[1]
local tm = tonumber(ARGV[2])
local payload = ARGV[3]
local max_per_seg = tonumber(ARGV[4])

local all_key = prex .. ':all'
local seg_id = nil
local tail = redis.call('ZREVRANGE', all_key, 0, 0, 'WITHSCORES')
if #tail == 0 then
    seg_id = '1'
    redis.call('ZADD', all_key, tm, seg_id)
else
    local cur_seg = tail[1]
    local seg_key = prex .. ':seg:' .. cur_seg
    local cnt = redis.call('ZCARD', seg_key)
    local seg_tail = redis.call('ZREVRANGE', seg_key, 0, 0, 'WITHSCORES')
    local max_ts = tonumber(seg_tail[2] or tm)
    if cnt >= max_per_seg and tm > max_ts then
        seg_id = tostring(tonumber(cur_seg) + 1)
        redis.call('ZADD', all_key, tm, seg_id)
    else
        seg_id = cur_seg
    end
end

redis.call('ZADD', prex .. ':seg:' .. seg_id, tm, id)
local bucket = tostring(tonumber(id) % 4)
redis.call('HSET', prex .. ':id:' .. bucket, id, payload)
return seg_id
"""

_TS_DEL_LUA = """
local prex = KEYS[1]
local seg_id = ARGV[1]
local id = ARGV[2]
local seg_key = prex .. ':seg:' .. seg_id
local removed = redis.call('ZREM', seg_key, id)
local bucket = tostring(tonumber(id) % 4)
redis.call('HDEL', prex .. ':id:' .. bucket, id)
if redis.call('ZCARD', seg_key) == 0 then
    redis.call('ZREM', prex .. ':all', seg_id)
    redis.call('DEL', seg_key)
end
return removed
"""

_TVALUES_BATCH_LUA = LUA_RECURSIVE_TVALUES + """
local args = {}
for i = 1, #ARGV do
    args[i] = ARGV[i]
end
return redis.call('HSET', KEYS[1], tValues(args))
"""

_DELAY_POLL_AND_REHIDE_LUA = """
local zkey = KEYS[1]
local hkey = KEYS[2]
local dead_z = KEYS[3]
local dead_h = KEYS[4]
local now_ts = tonumber(ARGV[1])
local next_ts = tonumber(ARGV[2])
local max_retry = tonumber(ARGV[3])
local base = 2097152 -- 2^21

local max_score = now_ts * base + (base - 1)
local due = redis.call('ZRANGEBYSCORE', zkey, '-inf', max_score, 'WITHSCORES', 'LIMIT', 0, 10)
local out = {}
for i = 1, #due, 2 do
    local id = due[i]
    local score = tonumber(due[i + 1])
    local dc = score % base
    local next_dc = dc + 1
    if next_dc > max_retry then
        local body = redis.call('HGET', hkey, id)
        redis.call('ZREM', zkey, id)
        redis.call('HDEL', hkey, id)
        redis.call('ZADD', dead_z, now_ts, id)
        if body then redis.call('HSET', dead_h, id, body) end
        table.insert(out, id .. ':DEAD:' .. tostring(next_dc))
    else
        local new_score = next_ts * base + next_dc
        redis.call('ZADD', zkey, new_score, id)
        table.insert(out, id .. ':' .. tostring(next_dc))
    end
end
return out
"""

_DELAY_ACK_LUA = """
local zkey = KEYS[1]
local hkey = KEYS[2]
local id = ARGV[1]
local expected_dc = tonumber(ARGV[2])
local base = 2097152
local cur = redis.call('ZSCORE', zkey, id)
if not cur then
    return 0
end
local actual_dc = tonumber(cur) % base
if actual_dc ~= expected_dc then
    return -1
end
redis.call('ZREM', zkey, id)
redis.call('HDEL', hkey, id)
return 1
"""


@pytest.mark.biz_ts
def test_biz_ts_01_three_tier_segment_auto_split(
    target: TargetContext, ns: CaseNamespace
) -> None:
    """BIZ-TS-01: 单前缀三层时序模型 (AllTmSeg + TmSeg + IdSeg) 达阈值自动分段."""
    prex = ns.k("ts")
    segs: list[str] = []
    for idx in range(1, 13):
        seg = eval_sha_with_fallback(
            target.client,
            _TS_APPEND_LUA,
            [prex],
            [str(100 + idx), str(1000 + idx * 10), f"ev-{idx}", "5"],
        )
        segs.append(str(seg))

    assert target.client.zrange(f"{prex}:all", 0, -1) == ["1", "2", "3"]
    assert target.client.zcard(f"{prex}:seg:1") == 5
    assert target.client.zcard(f"{prex}:seg:2") == 5
    assert target.client.zcard(f"{prex}:seg:3") == 2
    assert segs == ["1"] * 5 + ["2"] * 5 + ["3"] * 2
    assert target.client.hget(f"{prex}:id:{112 % 4}", "112") == "ev-12"


@pytest.mark.biz_ts
def test_biz_ts_02_backfill_below_max_ts_no_split_and_delete(
    target: TargetContext, ns: CaseNamespace
) -> None:
    """BIZ-TS-02: 历史回补时间戳 <= 段最大时间时不分裂段, 清空段后同步移除段索引."""
    prex = ns.k("ts_backfill")
    for idx in range(1, 6):
        eval_sha_with_fallback(
            target.client, _TS_APPEND_LUA, [prex], [str(idx), str(2000 + idx * 10), f"v{idx}", "5"]
        )

    seg = eval_sha_with_fallback(
        target.client, _TS_APPEND_LUA, [prex], ["99", "2005", "backfill", "5"]
    )
    assert str(seg) == "1"
    assert target.client.zcard(f"{prex}:seg:1") == 6
    assert target.client.zcard(f"{prex}:all") == 1

    for member in ["1", "2", "3", "4", "5", "99"]:
        eval_sha_with_fallback(target.client, _TS_DEL_LUA, [prex], ["1", member])

    assert target.client.zcard(f"{prex}:all") == 0
    assert target.client.exists(f"{prex}:seg:1") == 0


@pytest.mark.biz_ts
def test_biz_ts_03_recursive_tvalues_without_unpack(
    target: TargetContext, ns: CaseNamespace
) -> None:
    """BIZ-TS-03: 递归 tValues 展开多参数写入 (不依赖 Lua unpack)."""
    hkey = ns.k("tvalues")
    flat_args: list[str] = []
    for idx in range(16):
        flat_args.extend([f"f{idx}", f"val{idx}"])

    added = eval_sha_with_fallback(target.client, _TVALUES_BATCH_LUA, [hkey], flat_args)
    assert int(added) == 16
    assert target.client.hlen(hkey) == 16
    assert target.client.hget(hkey, "f15") == "val15"


@pytest.mark.biz_ts
def test_biz_ts_04_delay_queue_53bit_score_and_dead_letter(
    target: TargetContext, ns: CaseNamespace
) -> None:
    """BIZ-TS-04: 53-bit 位打包延迟队列, 投递版本校验与超限转入死信队列."""
    zkey = ns.k("dq", "z")
    hkey = ns.k("dq", "h")
    dead_z = ns.k("dq", "dead_z")
    dead_h = ns.k("dq", "dead_h")
    base = 1 << 21

    target.client.zadd(zkey, {"t1": 100 * base + 0, "t2": 100 * base + 0})
    target.client.hset(hkey, mapping={"t1": "job1", "t2": "job2"})

    polled = eval_sha_with_fallback(
        target.client,
        _DELAY_POLL_AND_REHIDE_LUA,
        [zkey, hkey, dead_z, dead_h],
        ["100", "200", "2"],
    )
    assert set(polled) == {"t1:1", "t2:1"}

    # 旧投递版本 dc=0 必须被拒绝, 新版本 dc=1 允许确认删除.
    assert eval_sha_with_fallback(target.client, _DELAY_ACK_LUA, [zkey, hkey], ["t1", "0"]) == -1
    assert eval_sha_with_fallback(target.client, _DELAY_ACK_LUA, [zkey, hkey], ["t1", "1"]) == 1

    # t2 再经历两次超时投递后 (dc: 1 -> 2 -> 3 > max_retry=2) 移入死信队列.
    eval_sha_with_fallback(
        target.client, _DELAY_POLL_AND_REHIDE_LUA, [zkey, hkey, dead_z, dead_h], ["200", "300", "2"]
    )
    dead_res = eval_sha_with_fallback(
        target.client, _DELAY_POLL_AND_REHIDE_LUA, [zkey, hkey, dead_z, dead_h], ["300", "400", "2"]
    )
    assert dead_res == ["t2:DEAD:3"]
    assert target.client.zscore(zkey, "t2") is None
    assert target.client.hget(dead_h, "t2") == "job2"
