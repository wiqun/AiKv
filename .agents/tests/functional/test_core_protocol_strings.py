"""[FC] 基础 RESP2/RESP3 线格式协议握手与二进制安全 ChunkedString 契约."""

from __future__ import annotations

import pytest

from common.target import CaseNamespace, TargetContext, raw_resp_exchange


def _resp_bulk(part: bytes) -> bytes:
    return b"$" + str(len(part)).encode("ascii") + b"\r\n" + part + b"\r\n"


def _resp_cmd(*parts: bytes) -> bytes:
    head = b"*" + str(len(parts)).encode("ascii") + b"\r\n"
    return head + b"".join(_resp_bulk(p) for p in parts)


@pytest.mark.core
def test_protocol_handshake_and_resp3_wire_format(
    target: TargetContext, ns: CaseNamespace
) -> None:
    """校验 PING/ECHO, 以及原生 TCP socket 下 HELLO 2/3 线格式 (Map/Null/Push)."""
    assert target.client.ping() is True
    assert target.client.echo("hello_aikv") == "hello_aikv"

    missing = ns.raw_k(b"missing_wire")
    raw_v2 = raw_resp_exchange(
        target.primary_host,
        target.primary_port,
        [_resp_cmd(b"HELLO", b"2"), _resp_cmd(b"GET", missing)],
    )
    assert raw_v2.startswith(b"*"), f"RESP2 HELLO 应返回 Array 帧头 '*': {raw_v2!r}"
    assert b"$-1\r\n" in raw_v2, f"RESP2 缺失 GET 应返回 '$-1\\r\\n': {raw_v2!r}"

    raw_v3 = raw_resp_exchange(
        target.primary_host,
        target.primary_port,
        [_resp_cmd(b"HELLO", b"3"), _resp_cmd(b"GET", missing)],
    )
    assert raw_v3.startswith(b"%"), f"RESP3 HELLO 应返回 Map 帧头 '%': {raw_v3!r}"
    assert b"\r\n_\r\n" in raw_v3 or raw_v3.endswith(b"_\r\n"), (
        f"RESP3 缺失 GET 应返回 '_\\r\\n': {raw_v3!r}"
    )

    ch = ns.raw_k(b"resp3_push_ch")
    raw_push = raw_resp_exchange(
        target.primary_host,
        target.primary_port,
        [_resp_cmd(b"HELLO", b"3"), _resp_cmd(b"SUBSCRIBE", ch)],
    )
    assert b"\r\n>" in raw_push, f"RESP3 SUBSCRIBE 应返回 Push 帧头 '>': {raw_push!r}"


@pytest.mark.core
def test_string_binary_and_chunked_partial_rw(
    target: TargetContext, ns: CaseNamespace
) -> None:
    """校验二进制安全 String, 64 KiB 与 1.5 MiB ChunkedString 局部读写及 TTL 保留."""
    c = target.client
    raw = target.raw_client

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

    sparse_k = ns.raw_k(b"sparse_1_5m")
    offset = 1_572_864 - 12
    assert raw.setrange(sparse_k, offset, b"123456789012") == 1_572_864
    assert raw.expire(sparse_k, 120) is True
    assert raw.setrange(sparse_k, 4096, b"ABCD") == 1_572_864
    assert raw.getrange(sparse_k, offset, 1_572_864 - 1) == b"123456789012"
    assert raw.getrange(sparse_k, 4096, 4099) == b"ABCD"
    assert raw.ttl(sparse_k) > 0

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
def test_info_storage_memory_gauges_and_config_get(target: TargetContext) -> None:
    """校验 INFO 默认/全量/分段过滤 (含 # AiDb 内存账本与标准分段) 与 CONFIG GET."""
    raw = target.raw_client
    full = raw.execute_command("INFO")
    if isinstance(full, bytes):
        full_text = full.decode("utf-8")
        for field in (
            "aikv_version:",
            "redis_version:",
            "bitfield_mode:",
            "used_memory_rss:",
            "total_connections_received:",
            "block_cache_usage_bytes:",
            "write_buffer_manager_used_bytes:",
            "table_cache_entries:",
            "num_files_at_level[default]:",
            "cluster_enabled:",
        ):
            assert field in full_text, f"INFO 缺少关键字段 {field}"
        assert "# Commandstats" not in full_text
    else:
        assert "aikv_version" in full
        for field in (
            "block_cache_usage_bytes",
            "write_buffer_manager_used_bytes",
            "table_cache_entries",
        ):
            assert int(full[field]) >= 0

    all_info = raw.execute_command("INFO", "all")
    if isinstance(all_info, bytes):
        all_text = all_info.decode("utf-8")
        assert "# Commandstats" in all_text
        assert "# Latencystats" in all_text

    aidb_only = raw.execute_command("INFO", "aidb")
    if isinstance(aidb_only, bytes):
        s_text = aidb_only.decode("utf-8")
        assert "# AiDb" in s_text
        assert "block_cache_usage_bytes:" in s_text
        assert "# Server" not in s_text
    else:
        assert "block_cache_usage_bytes" in aidb_only
        assert "aikv_version" not in aidb_only

    cfg = raw.execute_command("CONFIG", "GET", "*")
    assert cfg, "CONFIG GET * 不应为空"
