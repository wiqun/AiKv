"""INFO 与 HTTP /metrics 观测面黑盒真值与跨端口对账验收."""

from __future__ import annotations

from typing import Any
import urllib.request

import pytest

from common.target import CaseNamespace, TargetContext


def _fetch_http(host: str, port: int, path: str) -> tuple[int, str]:
    url = f"http://{host}:{port}{path}"
    with urllib.request.urlopen(url, timeout=5.0) as resp:
        return resp.status, resp.read().decode()


def _parse_prometheus(text: str) -> dict[str, float]:
    out: dict[str, float] = {}
    for line in text.splitlines():
        s = line.strip()
        if not s or s.startswith("#"):
            continue
        parts = s.rsplit(" ", 1)
        if len(parts) == 2:
            out[parts[0].strip()] = float(parts[1].strip())
    return out


def _as_int(info: dict[str, Any], key: str) -> int:
    return int(info[key])


def _get_cmdstat_calls(val: Any) -> int:
    if isinstance(val, dict):
        return int(val["calls"])
    for part in str(val).split(","):
        if part.startswith("calls="):
            return int(part.split("=", 1)[1])
    raise AssertionError(f"unexpected cmdstat format: {val!r}")


def test_info_sections_and_delta_accuracy(target: TargetContext, ns: CaseNamespace) -> None:
    """验证 INFO 11/13 分段键与操作前后真实增量."""
    r = target.client
    info_def = r.info()
    for key in ("aikv_version", "connected_clients", "used_memory_rss", "logical_write_bytes"):
        assert key in info_def
    assert "cmdstat_ping" not in info_def and "cmdstat_info" not in info_def

    before = r.info("all")
    k1 = ns.k("obs_k1")
    miss_k = ns.k("obs_miss")
    r.set(k1, "v1", ex=60)
    assert r.get(k1) == "v1"
    assert r.get(miss_k) is None

    sha = r.script_load("return 11")
    assert r.evalsha(sha, 0) == 11
    with pytest.raises(Exception):
        r.evalsha("0" * 40, 0)
    with pytest.raises(Exception):
        r.hget(k1, "f")

    after = r.info("all")
    assert _as_int(after, "total_commands_processed") - _as_int(before, "total_commands_processed") >= 6
    assert _as_int(after, "keyspace_hits") - _as_int(before, "keyspace_hits") >= 1
    assert _as_int(after, "keyspace_misses") - _as_int(before, "keyspace_misses") >= 1
    assert _as_int(after, "eval_cache_hits") - _as_int(before, "eval_cache_hits") >= 1
    assert _as_int(after, "eval_cache_misses") - _as_int(before, "eval_cache_misses") >= 1
    assert _as_int(after, "total_error_replies") - _as_int(before, "total_error_replies") >= 2

    assert _get_cmdstat_calls(after["cmdstat_get"]) >= 2
    assert _as_int(after, "used_memory_rss") > 0
    assert _as_int(after, "used_memory_peak") >= _as_int(after, "used_memory_rss")
    assert float(after["used_cpu_user"]) + float(after["used_cpu_sys"]) >= 0.0


def test_info_aidb_invariants(target: TargetContext, ns: CaseNamespace) -> None:
    """验证 INFO aidb 存储指标物理守恒与 CF 层级格式."""
    r = target.client
    r.set(ns.k("aidb_probe"), "x" * 256, ex=60)
    aidb = r.info("aidb")

    assert _as_int(aidb, "block_cache_hits") == (
        _as_int(aidb, "block_cache_high_pri_hits") + _as_int(aidb, "block_cache_data_hits")
    )
    assert _as_int(aidb, "block_cache_misses") == (
        _as_int(aidb, "block_cache_high_pri_misses") + _as_int(aidb, "block_cache_data_misses")
    )
    assert _as_int(aidb, "wal_written_bytes") >= _as_int(aidb, "logical_write_bytes")
    assert _as_int(aidb, "all_mem_tables") >= _as_int(aidb, "cur_mem_tables")
    levels = str(aidb["num_files_at_level[subkey]"])
    assert levels.startswith("[") and levels.endswith("]")


def test_metrics_http_healthz_histograms_and_info_parity(
    target: TargetContext, ns: CaseNamespace
) -> None:
    """验证 /healthz, /metrics Histogram 桶单调性, 增量及 INFO<->/metrics 对账."""
    mport = target.config.metrics_port
    if mport is None:
        pytest.skip("未配置 BLACKBOX_METRICS_PORT")

    host = target.config.host
    status, body = _fetch_http(host, mport, "/healthz")
    assert status == 200 and body.strip() == "ok"

    st, raw_before = _fetch_http(host, mport, "/metrics")
    assert st == 200
    assert "# TYPE aikv_cmd_duration_us histogram" in raw_before
    m_before = _parse_prometheus(raw_before)

    r = target.client
    k = ns.k("prom_k")
    r.set(k, "hello", ex=60)
    assert r.get(k) == "hello"
    sha = r.script_load("return 9")
    assert r.evalsha(sha, 0) == 9

    info = r.info("all")
    _, raw_after = _fetch_http(host, mport, "/metrics")
    m_after = _parse_prometheus(raw_after)

    assert m_after["aikv_commands_processed_total"] > m_before["aikv_commands_processed_total"]
    assert m_after['aikv_cmd_calls_total{cmd="set"}'] >= m_before.get('aikv_cmd_calls_total{cmd="set"}', 0.0) + 1
    assert m_after["aikv_eval_cache_hits_total"] >= m_before.get("aikv_eval_cache_hits_total", 0.0) + 1
    assert m_after["aidb_logical_write_bytes_total"] > m_before["aidb_logical_write_bytes_total"]

    bounds = [1, 4, 16, 64, 256, 1000, 4000, 16000, 64000, 250000, 1000000, 4000000, 16000000, 64000000, 256000000]
    prev = 0.0
    for b in bounds:
        val = m_after[f'aikv_cmd_duration_us_bucket{{cmd="set",le="{b}"}}']
        assert val >= prev
        prev = val
    inf_val = m_after['aikv_cmd_duration_us_bucket{cmd="set",le="+Inf"}']
    assert inf_val == m_after['aikv_cmd_duration_us_count{cmd="set"}']
    assert inf_val >= prev

    parity_pairs = [
        ("total_commands_processed", "aikv_commands_processed_total"),
        ("total_net_input_bytes", "aikv_net_input_bytes_total"),
        ("total_net_output_bytes", "aikv_net_output_bytes_total"),
        ("keyspace_hits", "aikv_keyspace_hits_total"),
        ("keyspace_misses", "aikv_keyspace_misses_total"),
        ("eval_cache_hits", "aikv_eval_cache_hits_total"),
        ("eval_cache_misses", "aikv_eval_cache_misses_total"),
        ("logical_write_bytes", "aidb_logical_write_bytes_total"),
        ("wal_written_bytes", "aidb_wal_written_bytes_total"),
        ("flush_written_bytes", "aidb_flush_written_bytes_total"),
        ("compaction_read_bytes", "aidb_compaction_read_bytes_total"),
        ("compaction_written_bytes", "aidb_compaction_written_bytes_total"),
        ("block_cache_hits", "aidb_block_cache_hits_total"),
        ("block_cache_misses", "aidb_block_cache_misses_total"),
        ("block_cache_high_pri_hits", "aidb_block_cache_high_pri_hits_total"),
        ("block_cache_data_hits", "aidb_block_cache_data_hits_total"),
        ("table_cache_hits", "aidb_table_cache_hits_total"),
        ("table_cache_misses", "aidb_table_cache_misses_total"),
        ("bloom_useful", "aidb_bloom_useful_total"),
        ("bloom_false_positive", "aidb_bloom_false_positive_total"),
        ("sst_bytes[default]", 'aidb_cf_sst_bytes{cf="default"}'),
        ("sst_bytes[subkey]", 'aidb_cf_sst_bytes{cf="subkey"}'),
    ]
    for ik, pk in parity_pairs:
        assert m_after[pk] >= float(info[ik]), f"parity failed: {ik} vs {pk}"
