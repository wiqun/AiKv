"""切片 4 TDD 测试: Prometheus /metrics 差值计算, INFO 回退与 Grafana 时间窗链接拼装."""

from __future__ import annotations

from benchmark.observability import (
    build_grafana_url,
    compute_metrics_delta,
    parse_info_text,
    parse_prometheus_text,
)

SAMPLE_METRICS_BEFORE = """\
aikv_process_cpu_seconds_total{mode="sys"} 1.500000
aikv_process_cpu_seconds_total{mode="user"} 3.500000
aikv_memory_rss_bytes 104857600
aikv_cgroup_memory_bytes 209715200
aikv_commands_processed_total 1000
aidb_flushes_total 2
aidb_compactions_total 1
aidb_write_stall_count_total{kind="memtable"} 0
aidb_write_stall_duration_us_sum{kind="memtable"} 0
aidb_block_cache_hits_total 500
aidb_block_cache_misses_total 100
aidb_logical_write_bytes_total 1000
aidb_wal_written_bytes_total 1500
aidb_flush_written_bytes_total 500
aidb_compaction_written_bytes_total 500
aidb_compaction_read_bytes_total 200
aikv_hot_cache_hits_total 10
aikv_hot_cache_misses_total 90
aikv_hot_cache_entries 4
aikv_hot_cache_skipped_admission_total 5
aidb_raft_durable_flush_batches_total 1
aidb_raft_durable_flush_failures_total 0
aidb_raft_durable_applied_lag_max 0
"""

SAMPLE_METRICS_AFTER = """\
aikv_process_cpu_seconds_total{mode="sys"} 2.500000
aikv_process_cpu_seconds_total{mode="user"} 6.500000
aikv_memory_rss_bytes 125829120
aikv_cgroup_memory_bytes 314572800
aikv_commands_processed_total 51000
aidb_flushes_total 4
aidb_compactions_total 2
aidb_write_stall_count_total{kind="memtable"} 3
aidb_write_stall_duration_us_sum{kind="memtable"} 1500
aidb_block_cache_hits_total 4500
aidb_block_cache_misses_total 500
aidb_logical_write_bytes_total 9000
aidb_wal_written_bytes_total 9500
aidb_flush_written_bytes_total 2500
aidb_compaction_written_bytes_total 5500
aidb_compaction_read_bytes_total 2200
aikv_hot_cache_hits_total 810
aikv_hot_cache_misses_total 490
aikv_hot_cache_entries 6
aikv_hot_cache_skipped_admission_total 25
aidb_raft_durable_flush_batches_total 13
aidb_raft_durable_flush_failures_total 1
aidb_raft_durable_applied_lag_max 3
"""


def test_parse_prometheus_and_delta() -> None:
    b = parse_prometheus_text(SAMPLE_METRICS_BEFORE)
    a = parse_prometheus_text(SAMPLE_METRICS_AFTER)
    delta = compute_metrics_delta(b, a)
    assert delta["cpu_seconds_delta"] == 4.0
    assert delta["commands_delta"] == 50000
    assert delta["rss_mb_end"] == 120.0
    assert delta["cgroup_mb_end"] == 300.0
    assert delta["flushes_delta"] == 2
    assert delta["compactions_delta"] == 1
    assert delta["write_stall_count_delta"] == 3
    assert delta["write_stall_us_delta"] == 1500
    assert delta["logical_write_bytes_delta"] == 8000
    assert delta["wal_written_bytes_delta"] == 8000
    assert delta["flush_written_bytes_delta"] == 2000
    assert delta["compaction_written_bytes_delta"] == 5000
    assert delta["compaction_read_bytes_delta"] == 2000
    assert delta["write_amplification"] == 1.875
    assert abs(delta["block_cache_hit_rate"] - 0.90909) < 0.001
    assert delta["hot_cache_hit_rate"] == 0.6667
    assert delta["hot_cache_entries"] == 6
    assert delta["hot_cache_skipped_admission_delta"] == 20
    assert delta["durable_flush_batches_delta"] == 12
    assert delta["durable_flush_failures_delta"] == 1
    assert delta["durable_applied_lag_max_end"] == 3.0


def test_parse_info_fallback_and_grafana_url() -> None:
    info = (
        "# Server\r\nused_memory_rss:209715200\r\n"
        "used_memory_cgroup:314572800\r\n"
        "total_commands_processed:12345\r\n"
    )
    parsed = parse_info_text(info)
    assert parsed["rss_mb"] == 200.0
    assert parsed["cgroup_mb"] == 300.0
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
