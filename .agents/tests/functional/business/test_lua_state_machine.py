"""BIZ-LUA: 多 Key 同槽 Lua 原子状态机, 53-bit 位打包, cjson UTF-8 与租约协调测试."""

from __future__ import annotations

import json

import pytest
import redis
from redis.exceptions import NoScriptError

from common.client import CaseNamespace, TargetContext
from common.lua import eval_sha_with_fallback, script_sha1

_FIVE_KEY_CASCADE_LUA = """
local main_z = KEYS[1]
local detail_h = KEYS[2]
local meta_h = KEYS[3]
local idx_z = KEYS[4]
local stat_h = KEYS[5]
local member = ARGV[1]
local score = tonumber(ARGV[2])
local detail = ARGV[3]
local cap = tonumber(ARGV[4])

redis.call('ZADD', main_z, score, member)
redis.call('ZADD', idx_z, score, member)
redis.call('HSET', detail_h, member, detail)
redis.call('HSET', meta_h, 'last', member)

local cnt = redis.call('ZCARD', main_z)
if cnt > cap then
    local evicted = redis.call('ZRANGE', main_z, 0, cnt - cap - 1)
    redis.call('ZREMRANGEBYRANK', main_z, 0, cnt - cap - 1)
    for _, m in ipairs(evicted) do
        redis.call('ZREM', idx_z, m)
        redis.call('HDEL', detail_h, m)
    end
end
local final_cnt = redis.call('ZCARD', main_z)
redis.call('HSET', stat_h, 'count', tostring(final_cnt))
return final_cnt
"""

_BITPACK_52_SELF_DESTRUCT_LUA = """
local zkey = KEYS[1]
local hkey = KEYS[2]
local ckey = KEYS[3]
local member = ARGV[1]
local cnt = tonumber(ARGV[2])
local ts = tonumber(ARGV[3])
local threshold = tonumber(ARGV[4])

local score = cnt * 4294967296 + ts -- (cnt << 32) | ts
redis.call('ZADD', zkey, score, member)
redis.call('HSET', hkey, member, tostring(cnt))
local total = redis.call('INCR', ckey)
if total >= threshold then
    redis.call('DEL', zkey, hkey, ckey)
    return 0
end
return score
"""

_CJSON_UTF8_ROUNDTRIP_LUA = """
local obj = cjson.decode(ARGV[1])
obj.status = 'reviewed'
obj.reply = ARGV[2]
return cjson.encode(obj)
"""

_LEASE_CLAIM_LUA = """
local meta = KEYS[1]
local leases = KEYS[2]
local expiry = KEYS[3]
local members = KEYS[4]
local next_leases = KEYS[5]
local next_expiry = KEYS[6]
local next_members = KEYS[7]
local lease_id = ARGV[1]
local ttl_ms = tonumber(ARGV[2])

local t = redis.call('TIME')
local now_ms = tonumber(t[1]) * 1000 + math.floor(tonumber(t[2]) / 1000)

local expired = redis.call('ZRANGEBYSCORE', expiry, '-inf', now_ms, 'LIMIT', 0, 50)
for _, id in ipairs(expired) do
    redis.call('HDEL', leases, id)
    redis.call('ZREM', expiry, id)
    redis.call('ZREM', members, id)
end

local use_next = false
if redis.call('ZCARD', members) == 0 and redis.call('HGET', meta, 'had_members') == '1' then
    redis.call('HINCRBY', meta, 'epoch', 1)
    redis.call('HSET', meta, 'had_members', '0')
    use_next = true
end

local target_l = use_next and next_leases or leases
local target_e = use_next and next_expiry or expiry
local target_m = use_next and next_members or members

local token = redis.call('HINCRBY', meta, 'token', 1)
redis.call('HSET', target_l, lease_id, tostring(token))
redis.call('ZADD', target_e, now_ms + ttl_ms, lease_id)
redis.call('ZADD', target_m, 0, lease_id)
redis.call('HSET', meta, 'had_members', '1')
return token
"""

_LEASE_PAGE_AND_CLEANUP_LUA = """
local members = KEYS[1]
local cursor = ARGV[1]
local page_size = tonumber(ARGV[2])
local min_bound = (cursor == '') and '-' or ('(' .. cursor)
return redis.call('ZRANGEBYLEX', members, min_bound, '+', 'LIMIT', 0, page_size)
"""

_DYNAMIC_EPOCH_CLEANUP_LUA = """
local meta = KEYS[1]
local expected_cur = tonumber(ARGV[1])
if tonumber(redis.call('HGET', meta, 'epoch') or '0') < expected_cur then
    return -1
end
local deleted = 0
for i = 2, #KEYS, 3 do
    deleted = deleted + redis.call('DEL', KEYS[i], KEYS[i + 1], KEYS[i + 2])
end
redis.call('HSET', meta, 'cleaned', tostring(expected_cur))
return deleted
"""

_MANIFEST_CLEANUP_LUA = """
local key = KEYS[1]
local protected_key = redis.call('HGET', key, 'latest')
local protected_id = cjson.decode(protected_key)['AttemptId']
local all_ids = redis.call('HGET', key, 'attempt_index')
local kept = {}
local removed = 0
for aid in string.gmatch(all_ids, '[^\\n]+') do
    if aid == protected_id then
        table.insert(kept, aid)
    else
        redis.call('HDEL', key, 'plan:' .. aid)
        removed = removed + 1
    end
end
redis.call('HSET', key, 'attempt_index', table.concat(kept, '\\n'))
return removed
"""


@pytest.mark.biz_lua
def test_biz_lua_01_five_key_cascade_eviction(
    target: TargetContext, ns: CaseNamespace
) -> None:
    """BIZ-LUA-01: 5 Key 同槽原子级联写入与超限同步淘汰清理."""
    keys = [ns.k("main_z"), ns.k("detail_h"), ns.k("meta_h"), ns.k("idx_z"), ns.k("stat_h")]
    for idx in range(1, 9):
        cnt = eval_sha_with_fallback(
            target.client, _FIVE_KEY_CASCADE_LUA, keys, [f"u{idx}", str(idx * 10), f"d{idx}", "5"]
        )
    assert cnt == 5
    assert target.client.zrange(keys[0], 0, -1) == ["u4", "u5", "u6", "u7", "u8"]
    assert target.client.zrange(keys[3], 0, -1) == ["u4", "u5", "u6", "u7", "u8"]
    assert target.client.hlen(keys[1]) == 5
    assert target.client.hget(keys[1], "u1") is None
    assert target.client.hget(keys[4], "count") == "5"


@pytest.mark.biz_lua
def test_biz_lua_02_52bit_score_bitpack_and_threshold_self_destruct(
    target: TargetContext, ns: CaseNamespace
) -> None:
    """BIZ-LUA-02: 52-bit 整数 Score 精度往返与达阈值三键原子自毁."""
    keys = [ns.k("pack_z"), ns.k("pack_h"), ns.k("pack_c")]
    s1 = eval_sha_with_fallback(
        target.client, _BITPACK_52_SELF_DESTRUCT_LUA, keys, ["m1", "1048575", "1700000001", "2"]
    )
    expected_s1 = 1048575 * (1 << 32) + 1700000001
    assert int(s1) == expected_s1
    assert int(target.client.zscore(keys[0], "m1")) == expected_s1

    s2 = eval_sha_with_fallback(
        target.client, _BITPACK_52_SELF_DESTRUCT_LUA, keys, ["m2", "1", "1700000002", "2"]
    )
    assert s2 == 0
    assert all(target.client.exists(k) == 0 for k in keys)


@pytest.mark.biz_lua
@pytest.mark.regression
def test_biz_lua_03_cjson_utf8_roundtrip(target: TargetContext) -> None:
    """BIZ-LUA-03 [Regression]: Lua cjson.encode 保留合法 UTF-8 中文与 Emoji, 只转义控制字符."""
    raw_in = json.dumps({"author": "测试用户", "text": "第一行\n第二行\"引用\"\\斜杠"}, ensure_ascii=False)
    reply_text = "回复😀成功"
    out = eval_sha_with_fallback(
        target.client, _CJSON_UTF8_ROUNDTRIP_LUA, [], [raw_in, reply_text]
    )
    text = out.decode("utf-8") if isinstance(out, bytes) else str(out)
    assert "\\u00e6" not in text
    assert "测试用户" in text and "回复😀成功" in text
    parsed = json.loads(text)
    assert parsed["status"] == "reviewed"
    assert parsed["text"] == "第一行\n第二行\"引用\"\\斜杠"


@pytest.mark.biz_lua
def test_biz_lua_04_cluster_lease_7keys_time_lex_and_dynamic_keys(
    target: TargetContext, ns: CaseNamespace
) -> None:
    """BIZ-LUA-04: 7 Key 租约状态机 (Lua TIME + ZRANGEBYSCORE + ZRANGEBYLEX + 动态 #KEYS DEL)."""
    meta = ns.k("meta")
    e0 = [ns.k("leases", "0"), ns.k("expiry", "0"), ns.k("members", "0")]
    e1 = [ns.k("leases", "1"), ns.k("expiry", "1"), ns.k("members", "1")]
    e2 = [ns.k("leases", "2"), ns.k("expiry", "2"), ns.k("members", "2")]

    # 预先写入一条已过期租约到 epoch 0, 触发 TIME 清理与 epoch 推进.
    target.client.hset(meta, mapping={"epoch": "0", "had_members": "1", "token": "0"})
    target.client.hset(e0[0], "old_lease", "0")
    target.client.zadd(e0[1], {"old_lease": 1000})
    target.client.zadd(e0[2], {"old_lease": 0})

    tok1 = eval_sha_with_fallback(target.client, _LEASE_CLAIM_LUA, [meta, *e0, *e1], ["lease_b", "60000"])
    tok2 = eval_sha_with_fallback(target.client, _LEASE_CLAIM_LUA, [meta, *e1, *e2], ["lease_a", "60000"])
    assert tok1 == 1 and tok2 == 2
    assert target.client.hget(meta, "epoch") == "1"

    p1 = eval_sha_with_fallback(target.client, _LEASE_PAGE_AND_CLEANUP_LUA, [e1[2]], ["", "1"])
    p2 = eval_sha_with_fallback(target.client, _LEASE_PAGE_AND_CLEANUP_LUA, [e1[2]], [p1[0], "1"])
    assert p1 == ["lease_a"] and p2 == ["lease_b"]

    deleted = eval_sha_with_fallback(target.client, _DYNAMIC_EPOCH_CLEANUP_LUA, [meta, *e0], ["1"])
    assert int(deleted) >= 0
    assert target.client.hget(meta, "cleaned") == "1"


@pytest.mark.biz_lua
def test_biz_lua_05_hash_manifest_cjson_bounded_cleanup(
    target: TargetContext, ns: CaseNamespace
) -> None:
    """BIZ-LUA-05: Hash 清单使用 cjson.decode 保护 latest 并有界清理历史 attempt."""
    hkey = ns.k("manifest")
    target.client.hset(
        hkey,
        mapping={
            "latest": json.dumps({"AttemptId": "a2", "State": "done"}),
            "attempt_index": "a1\na2\na3",
            "plan:a1": "p1",
            "plan:a2": "p2",
            "plan:a3": "p3",
        },
    )
    removed = eval_sha_with_fallback(target.client, _MANIFEST_CLEANUP_LUA, [hkey], [])
    assert removed == 2
    assert target.client.hget(hkey, "plan:a2") == "p2"
    assert target.client.hget(hkey, "plan:a1") is None
    assert target.client.hget(hkey, "attempt_index") == "a2"


@pytest.mark.biz_lua
def test_biz_lua_06_evalsha_cache_hit_and_noscript_fallback(
    target: TargetContext, ns: CaseNamespace
) -> None:
    """BIZ-LUA-06: 唯一脚本 EVALSHA 首次 NOSCRIPT 回退 EVAL 后命中缓存."""
    unique_script = f"-- {ns.case_id}\nreturn tonumber(ARGV[1]) + 41"
    sha = script_sha1(unique_script)
    with pytest.raises(NoScriptError):
        target.client.evalsha(sha, 0, "1")

    res = eval_sha_with_fallback(target.client, unique_script, [], ["1"])
    assert res == 42
    assert target.client.script_exists(sha) == [True]
    assert target.client.evalsha(sha, 0, "2") == 43
