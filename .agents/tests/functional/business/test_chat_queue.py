"""BIZ-CHAT: 聊天离线消息队列, 15 位 downId 53-bit 精度编码与多设备单调 ACK 测试."""

from __future__ import annotations

import pytest

from common.client import CaseNamespace, TargetContext
from common.lua import eval_sha_with_fallback

_EPOCH_2024 = 1704038400
_DOWNID_BASE_OLD = 1_000_000
_DOWNID_BASE_NEW = 10_000_000
_NEW_THRESHOLD = 300_000_000_000_000

_MIGRATE_DOWNID_LUA = """
local dev_key = KEYS[1]
local now_ts = tonumber(ARGV[1])
local cushion = tonumber(ARGV[2])
local ack_step = tonumber(ARGV[3])
local epoch = 1704038400
local threshold = 300000000000000

local raw = tonumber(redis.call('GET', dev_key) or '0')
local mul = (raw > 0 and raw < threshold) and 1000000 or 10000000
local ack_id = raw % mul
local next_ts = math.floor(raw / mul) + epoch
if raw > 0 and next_ts > now_ts then
    return {0, raw}
end
local new_ack = ack_id + ack_step
local new_down_id = (now_ts + cushion - epoch) * 10000000 + new_ack
redis.call('SET', dev_key, string.format('%d', new_down_id))
return {1, new_ack}
"""

_SAVE_AND_TRIM_QUEUE_LUA = """
local main_k = KEYS[1]
local list_k = KEYS[2]
local dev_prefix = KEYS[3]
local payload = ARGV[1]
local max_q = tonumber(ARGV[2])
local roam = tonumber(ARGV[3])
local mul = 10000000

redis.call('RPUSH', list_k, payload)
local len = redis.call('LLEN', list_k)
if len <= max_q then
    return 0
end
local trim_cnt = len - roam
redis.call('LTRIM', list_k, trim_cnt, -1)

local devs_str = redis.call('GET', main_k) or ''
local mset_args = {}
for did in string.gmatch(devs_str, '[^|]+') do
    local dk = dev_prefix .. did
    local raw = tonumber(redis.call('GET', dk) or '0')
    local ack = raw % mul
    local base_t = raw - ack
    local shifted = math.max(0, ack - trim_cnt)
    table.insert(mset_args, dk)
    table.insert(mset_args, string.format('%d', base_t + shifted))
end
if #mset_args > 0 then
    redis.call('MSET', unpack(mset_args))
end
return trim_cnt
"""

_ACK_MONOTONIC_LUA = """
local dev_k = KEYS[1]
local list_k = KEYS[2]
local old_ack = tonumber(ARGV[1])
local down_cnt = tonumber(ARGV[2])
local mul = 10000000

local msg_cnt = redis.call('LLEN', list_k)
local raw = tonumber(redis.call('GET', dev_k) or '0')
local cur_ack = raw % mul
local base_t = raw - cur_ack
if old_ack > cur_ack then
    return -1
end
local new_ack = math.min(msg_cnt, math.max(cur_ack, old_ack + down_cnt))
redis.call('SET', dev_k, string.format('%d', base_t + new_ack))
return new_ack
"""

_INIT_AND_ROAM_EXPIRE_LUA = """
local main_k = KEYS[1]
local login_k = KEYS[2]
local list_k = KEYS[3]
local dev_prefix = KEYS[4]
local new_did = ARGV[1]
local now_ts = tonumber(ARGV[2])
local dev_ttl = tonumber(ARGV[3])
local max_devs = tonumber(ARGV[4])
local roam = tonumber(ARGV[5])

redis.call('ZADD', login_k, now_ts, new_did)
local expired = redis.call('ZRANGEBYSCORE', login_k, 0, now_ts - dev_ttl)
for _, d in ipairs(expired) do
    redis.call('ZREM', login_k, d)
    redis.call('DEL', dev_prefix .. d)
end
local cnt = redis.call('ZCARD', login_k)
if cnt > max_devs then
    local popped = redis.call('ZPOPMIN', login_k, cnt - max_devs)
    for i = 1, #popped, 2 do
        redis.call('DEL', dev_prefix .. popped[i])
    end
end
local alive = redis.call('ZRANGE', login_k, 0, -1)
redis.call('SET', main_k, table.concat(alive, '|'))

local len = redis.call('LLEN', list_k)
if len > roam then
    local rem = len - roam
    for _, d in ipairs(alive) do
        local dk = dev_prefix .. d
        if redis.call('EXISTS', dk) == 1 then
            redis.call('DECRBY', dk, rem)
        end
    end
    redis.call('LTRIM', list_k, rem, -1)
end
return alive
"""


@pytest.mark.biz_chat
def test_biz_chat_01_downid_53bit_precision_and_threshold_migration(
    target: TargetContext, ns: CaseNamespace
) -> None:
    """BIZ-CHAT-01: 15 位 downId 53-bit 精度无损格式化与新旧乘数阈值自迁移."""
    dev_key = ns.k("dev", "m1")
    old_ts = _EPOCH_2024 + 1000
    old_val = (old_ts - _EPOCH_2024) * _DOWNID_BASE_OLD + 42
    assert old_val < _NEW_THRESHOLD
    target.client.set(dev_key, str(old_val))

    res = eval_sha_with_fallback(
        target.client, _MIGRATE_DOWNID_LUA, [dev_key], [str(_EPOCH_2024 + 90_000_000), "3", "5"]
    )
    assert res == [1, 47]
    stored = target.client.get(dev_key)
    assert stored is not None and stored.isdigit() and len(stored) >= 15
    assert int(stored) == (90_000_003) * _DOWNID_BASE_NEW + 47


@pytest.mark.biz_chat
def test_biz_chat_02_queue_overflow_ltrim_mset_and_monotonic_ack(
    target: TargetContext, ns: CaseNamespace
) -> None:
    """BIZ-CHAT-02: 队列溢出 LTRIM 强裁与 MSET 下调偏移, 以及单调 ACK 上界夹取."""
    main_k = ns.k("main")
    list_k = ns.k("downing")
    dev_prefix = ns.k("dev") + ":"
    target.client.set(main_k, "d1|d2")

    base_t = 90_000_000 * _DOWNID_BASE_NEW
    target.client.set(f"{dev_prefix}d1", str(base_t + 2))
    target.client.set(f"{dev_prefix}d2", str(base_t + 8))

    for idx in range(11):
        trimmed = eval_sha_with_fallback(
            target.client,
            _SAVE_AND_TRIM_QUEUE_LUA,
            [main_k, list_k, dev_prefix],
            [f"msg-{idx}", "10", "3"],
        )
    assert trimmed == 8
    assert target.client.llen(list_k) == 3

    # d1 原 ack=2, 减去 8 后必须 clamp 到 0, 不得向时间戳借位.
    d1_val = int(target.client.get(f"{dev_prefix}d1"))
    d2_val = int(target.client.get(f"{dev_prefix}d2"))
    assert d1_val == base_t + 0
    assert d2_val == base_t + 0

    assert eval_sha_with_fallback(
        target.client, _ACK_MONOTONIC_LUA, [f"{dev_prefix}d1", list_k], ["0", "2"]
    ) == 2
    # 迟到旧 ACK (old=0, cnt=1) 不得倒退; 越界 downCount (cnt=99) 被 clamp 到 LLEN=3.
    assert eval_sha_with_fallback(
        target.client, _ACK_MONOTONIC_LUA, [f"{dev_prefix}d1", list_k], ["0", "1"]
    ) == 2
    assert eval_sha_with_fallback(
        target.client, _ACK_MONOTONIC_LUA, [f"{dev_prefix}d1", list_k], ["2", "99"]
    ) == 3


@pytest.mark.biz_chat
def test_biz_chat_03_device_ttl_zpopmin_eviction_and_roam_expire(
    target: TargetContext, ns: CaseNamespace
) -> None:
    """BIZ-CHAT-03: 多设备 TTL 过期与 ZPOPMIN 上限淘汰, 及 DECRBY+LTRIM 漫游清理."""
    main_k = ns.k("main")
    login_k = ns.k("login")
    list_k = ns.k("downing")
    dev_prefix = ns.k("dev") + ":"

    now_ts = 1_750_000_000
    base_t = 10_000_000 * _DOWNID_BASE_NEW
    target.client.zadd(login_k, {"d_exp": now_ts - 1000, "d_old": now_ts - 50, "d_mid": now_ts - 10})
    for did in ("d_exp", "d_old", "d_mid"):
        target.client.set(f"{dev_prefix}{did}", str(base_t + 10))
    target.client.rpush(list_k, *[f"m{i}" for i in range(10)])

    alive = eval_sha_with_fallback(
        target.client,
        _INIT_AND_ROAM_EXPIRE_LUA,
        [main_k, login_k, list_k, dev_prefix],
        ["d_new", str(now_ts), "500", "2", "4"],
    )
    assert set(alive) == {"d_mid", "d_new"}
    assert target.client.exists(f"{dev_prefix}d_exp") == 0
    assert target.client.exists(f"{dev_prefix}d_old") == 0
    assert target.client.llen(list_k) == 4
    assert int(target.client.get(f"{dev_prefix}d_mid")) == base_t + 4
