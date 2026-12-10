"""切片 4 TDD 测试: Prometheus /metrics 差值计算, INFO 回退与 Grafana 时间窗链接拼装."""

from __future__ import annotations

from benchmark.observability import (
    build_grafana_url,
    compute_metrics_delta,
    parse_info_text,
    parse_prometheus_text,
)

SAMPLE_METRICS_BEFORE = """\
# TYPE aikv_process_cpu_seconds_total counter
aikv_process_cpu_seconds_total{mode="sys"} 1.500000
aikv_process_cpu_seconds_total{mode="user"} 3.500000
aikv_memory_rss_bytes 104857600
aikv_commands_processed_total 1000
aidb_flush_count_total 2
aidb_compaction_count_total 1
aidb_write_stall_micros_total 0
aidb_block_cache_hits_total 500
aidb_block_cache_misses_total 100
"""

SAMPLE_METRICS_AFTER = """\
aikv_process_cpu_seconds_total{mode="sys"} 2.500000
aikv_process_cpu_seconds_total{mode="user"} 6.500000
aikv_memory_rss_bytes 125829120
aikv_commands_processed_total 51000
aidb_flush_count_total 4
aidb_compaction_count_total 2
aidb_write_stall_micros_total 1500
aidb_block_cache_hits_total 4500
aidb_block_cache_misses_total 500
"""


def test_parse_prometheus_and_delta() -> None:
    b = parse_prometheus_text(SAMPLE_METRICS_BEFORE)
    a = parse_prometheus_text(SAMPLE_METRICS_AFTER)
    delta = compute_metrics_delta(b, a)
    assert delta["cpu_seconds_delta"] == 4.0
    assert delta["commands_delta"] == 50000
    assert delta["rss_mb_end"] == 120.0
    assert delta["flushes_delta"] == 2
    assert delta["compactions_delta"] == 1
    assert delta["write_stall_us_delta"] == 1500
    assert abs(delta["block_cache_hit_rate"] - 0.90909) < 0.001


def test_parse_info_fallback_and_grafana_url() -> None:
    info = "# Server\r\nused_memory_rss:209715200\r\ntotal_commands_processed:12345\r\n"
    parsed = parse_info_text(info)
    assert parsed["rss_mb"] == 200.0
    assert parsed["total_commands_processed"] == 12345

    url = build_grafana_url(
        "http://127.0.0.1:3000/",
        from_ms=1700000000000,
        to_ms=1700000060000,
        host_name="node-a",
        container_name="aikv-1",
    )
    assert url == (
        "http://127.0.0.1:3000/d/aikv"
        "?from=1700000000000&to=1700000060000"
        "&var-host_name=node-a&var-container_name=aikv-1"
    )
