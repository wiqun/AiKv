"""监控观测联动: HTTP /metrics 差值, INFO 降级采集与 Grafana 时间窗直达链接."""

from __future__ import annotations

import re
import urllib.request
from typing import Any
from urllib.parse import urlencode

_PROM_LINE_RE = re.compile(r"^([a-zA-Z_:][a-zA-Z0-9_:]*)(\{[^}]*\})?\s+([-+]?\d+(?:\.\d+)?(?:[eE][-+]?\d+)?)$")


def parse_prometheus_text(text: str) -> dict[str, float]:
    """解析 Prometheus 文本指标 (同指标名带标签者累加求和)."""
    totals: dict[str, float] = {}
    for raw in text.splitlines():
        line = raw.strip()
        if not line or line.startswith("#"):
            continue
        if m := _PROM_LINE_RE.match(line):
            name = m.group(1)
            val = float(m.group(3))
            totals[name] = totals.get(name, 0.0) + val
    return totals


def compute_metrics_delta(before: dict[str, float], after: dict[str, float]) -> dict[str, Any]:
    """计算压测起止 `/metrics` 差值, 写放大, 压实/WAL 字节, cgroup 内存与缓存命中率."""
    def _diff(key: str) -> float:
        return max(0.0, after.get(key, 0.0) - before.get(key, 0.0))

    hits = _diff("aidb_block_cache_hits_total")
    misses = _diff("aidb_block_cache_misses_total")
    hit_rate = (hits / (hits + misses)) if (hits + misses) > 0 else None
    hot_hits = _diff("aikv_hot_cache_hits_total")
    hot_misses = _diff("aikv_hot_cache_misses_total")
    hot_hit_rate = (
        (hot_hits / (hot_hits + hot_misses)) if (hot_hits + hot_misses) > 0 else None
    )
    rss_bytes = after.get("aikv_memory_rss_bytes", 0.0)
    cgroup_bytes = after.get("aikv_cgroup_memory_bytes", 0.0)
    wal_bytes = _diff("aidb_wal_written_bytes_total")
    flush_bytes = _diff("aidb_flush_written_bytes_total")
    compaction_written = _diff("aidb_compaction_written_bytes_total")
    compaction_read = _diff("aidb_compaction_read_bytes_total")
    logical_write = _diff("aidb_logical_write_bytes_total")
    total_written = wal_bytes + flush_bytes + compaction_written
    write_amp = (total_written / logical_write) if logical_write > 0 else None
    return {
        "cpu_seconds_delta": round(_diff("aikv_process_cpu_seconds_total"), 3),
        "commands_delta": int(_diff("aikv_commands_processed_total")),
        "rss_mb_end": round(rss_bytes / (1024.0 * 1024.0), 1),
        "cgroup_mb_end": round(cgroup_bytes / (1024.0 * 1024.0), 1),
        "flushes_delta": int(_diff("aidb_flushes_total")),
        "compactions_delta": int(_diff("aidb_compactions_total")),
        "write_stall_count_delta": int(_diff("aidb_write_stall_count_total")),
        "write_stall_us_delta": int(_diff("aidb_write_stall_duration_us_sum")),
        "logical_write_bytes_delta": int(logical_write),
        "wal_written_bytes_delta": int(wal_bytes),
        "flush_written_bytes_delta": int(flush_bytes),
        "compaction_written_bytes_delta": int(compaction_written),
        "compaction_read_bytes_delta": int(compaction_read),
        "write_amplification": round(write_amp, 3) if write_amp is not None else None,
        "block_cache_hit_rate": round(hit_rate, 4) if hit_rate is not None else None,
        "hot_cache_hit_rate": round(hot_hit_rate, 4) if hot_hit_rate is not None else None,
        "hot_cache_entries": int(after.get("aikv_hot_cache_entries", 0.0)),
        "hot_cache_skipped_admission_delta": int(
            _diff("aikv_hot_cache_skipped_admission_total")
        ),
        "durable_flush_batches_delta": int(
            _diff("aidb_raft_durable_flush_batches_total")
        ),
        "durable_flush_failures_delta": int(
            _diff("aidb_raft_durable_flush_failures_total")
        ),
        "durable_applied_lag_max_end": round(
            after.get("aidb_raft_durable_applied_lag_max", 0.0), 3
        ),
    }


def parse_info_text(info_text: str) -> dict[str, Any]:
    """解析 Redis/Kvrocks `INFO` 文本中的关键资源字段."""
    out: dict[str, Any] = {}
    for raw in info_text.splitlines():
        line = raw.strip()
        if not line or line.startswith("#") or ":" not in line:
            continue
        k, v = line.split(":", 1)
        if k == "used_memory_rss" and v.isdigit():
            out["rss_mb"] = round(int(v) / (1024.0 * 1024.0), 1)
        elif k == "used_memory_cgroup" and v.isdigit():
            out["cgroup_mb"] = round(int(v) / (1024.0 * 1024.0), 1)
        elif k == "total_commands_processed" and v.isdigit():
            out["total_commands_processed"] = int(v)
    return out


def fetch_metrics(metrics_url: str | None, timeout: float = 2.0) -> dict[str, float] | None:
    if not metrics_url:
        return None
    try:
        with urllib.request.urlopen(metrics_url, timeout=timeout) as resp:
            if resp.status != 200:
                return None
            return parse_prometheus_text(resp.read().decode("utf-8", errors="replace"))
    except Exception:
        return None


def build_grafana_url(
    base_url: str,
    *,
    from_ms: int,
    to_ms: int,
    host_name: str = "",
    container_name: str = "",
) -> str:
    """拼装对齐 `aikv.json` (`uid=aikv`) 的 Grafana 精确时间窗直达链接."""
    base = base_url.rstrip("/")
    params: list[tuple[str, str]] = [("from", str(from_ms)), ("to", str(to_ms))]
    if host_name:
        params.append(("var-host_name", host_name))
    if container_name:
        params.append(("var-container_name", container_name))
    return f"{base}/d/aikv?{urlencode(params)}"
