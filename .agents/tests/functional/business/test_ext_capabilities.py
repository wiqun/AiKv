"""BIZ-EXT: 关系备份 (DUMP/RESTORE), TTL 保持, Streams 与轻量 Pub/Sub 能力测试."""

from __future__ import annotations

import queue
import threading

import pytest
import redis

from common.client import CaseNamespace, TargetContext, as_dict
from common.lua import eval_sha_with_fallback

_STREAM_REORDER_LUA = """
local skey = KEYS[1]
local last = redis.call('XREVRANGE', skey, '+', '-', 'COUNT', 1)
if #last == 0 then
    return nil
end
local old_id = last[1][1]
local fields = last[1][2]
redis.call('XDEL', skey, old_id)
return redis.call('XADD', skey, '*', 'id', fields[2], 'ver', ARGV[1])
"""


@pytest.mark.biz_ext
def test_biz_ext_01_dump_restore_roundtrip_with_ttl(
    target: TargetContext, ns: CaseNamespace
) -> None:
    """BIZ-EXT-01: DUMP/RESTORE 二进制关系快照迁移往返与 BUSYKEY 防护."""
    src = ns.raw_k(b"dump_src")
    dst = ns.raw_k(b"dump_dst")
    target.raw_client.hset(src, mapping={b"f1": b"v1", b"f2": b"\x00\x01bin"})
    target.raw_client.expire(src, 60)

    dumped = target.raw_client.dump(src)
    assert isinstance(dumped, (bytes, bytearray)) and len(dumped) > 0

    target.raw_client.restore(dst, 60_000, dumped)
    assert as_dict(target.raw_client.hgetall(dst)) == {b"f1": b"v1", b"f2": b"\x00\x01bin"}
    assert target.raw_client.ttl(dst) > 0

    with pytest.raises(redis.ResponseError):
        target.raw_client.restore(dst, 60_000, dumped)


@pytest.mark.biz_ext
def test_biz_ext_02_set_overwrite_ttl_drop_vs_keepttl(
    target: TargetContext, ns: CaseNamespace
) -> None:
    """BIZ-EXT-02: 裸 SET 覆写清除 TTL 与 SET KEEPTTL 保留剩余过期时间契约."""
    key = ns.k("ttl_keep")
    assert target.client.set(key, "v1", ex=30, nx=True) is True
    assert target.client.ttl(key) > 0

    target.client.set(key, "v2")
    assert target.client.ttl(key) == -1

    target.client.set(key, "v2", ex=30)
    assert target.client.ttl(key) > 0
    target.client.set(key, "v3", keepttl=True)
    assert target.client.get(key) == "v3"
    assert target.client.ttl(key) > 0


@pytest.mark.biz_ext
@pytest.mark.streams
def test_biz_ext_03_streams_xadd_xrange_xrevrange_xdel_lua_reorder(
    target: TargetContext, ns: CaseNamespace
) -> None:
    """BIZ-EXT-03: Streams 写入, 区间分页, Lua XREVRANGE->XDEL->XADD 重排与删除."""
    skey = ns.k("stream")
    id1 = target.client.xadd(skey, {"id": "101", "ver": "1"})
    id2 = target.client.xadd(skey, {"id": "102", "ver": "1"})

    entries = target.client.xrange(skey, "-", "+")
    assert [eid for eid, _ in entries] == [id1, id2]

    new_id = eval_sha_with_fallback(target.client, _STREAM_REORDER_LUA, [skey], ["2"])
    assert new_id != id2

    rev = target.client.xrevrange(skey, "+", "-")
    assert rev[0][0] == new_id and rev[0][1]["ver"] == "2"

    assert target.client.xdel(skey, id1, new_id) == 2
    assert target.client.xrange(skey, "-", "+") == []


@pytest.mark.biz_ext
@pytest.mark.pubsub
def test_biz_ext_04_pubsub_cache_invalidation_broadcast(
    target: TargetContext, ns: CaseNamespace
) -> None:
    """BIZ-EXT-04: 轻量非持久化 PUBLISH/SUBSCRIBE 缓存失效广播实时送达."""
    channel = ns.k("invalidate_ch")
    sub_conn = target.make_connection(decode_responses=True)
    pubsub = sub_conn.pubsub()
    received: queue.Queue[str] = queue.Queue()
    ready = threading.Event()

    def _listen() -> None:
        pubsub.subscribe(channel)
        ready.set()
        for msg in pubsub.listen():
            if msg.get("type") == "message":
                received.put(str(msg["data"]))
                break

    worker = threading.Thread(target=_listen, daemon=True)
    worker.start()
    try:
        assert ready.wait(timeout=3.0)
        # 轮询等待订阅生效后发布失效广播.
        count = 0
        for _ in range(10):
            count = int(target.client.publish(channel, "invalidate:key1"))
            if count >= 1:
                break
        assert count >= 1
        assert received.get(timeout=3.0) == "invalidate:key1"
    finally:
        pubsub.unsubscribe(channel)
        pubsub.close()
        worker.join(timeout=1.0)
