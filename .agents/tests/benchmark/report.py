"""Markdown 报告渲染, Raw JSON 落盘与多份结果对比 (`compare`)."""

from __future__ import annotations

import json
from pathlib import Path
from typing import Any


def _fmt(val: float | None, fmt: str = "{:.1f}") -> str:
    return "-" if val is None else fmt.format(val)


def render_markdown(payload: dict[str, Any]) -> str:
    lines = [
        f"# {payload.get('engine', 'aikv')} 黑盒性能测试报告 (`{payload['label']}`)",
        "",
        f"- **Profile**: `{payload.get('profile', 'custom')}`",
        f"- **时间戳**: `{payload['timestamp']}`",
    ]
    env = payload.get("environment") or {}
    if env:
        lines.append(
            f"- **测试拓扑**: `{'cluster' if env.get('cluster') else 'standalone'}` "
            f"(`{', '.join(env.get('endpoints', []))}`), 发压机 `{env.get('cpu_count', '-')}C`"
        )
    if g_url := payload.get("grafana_url"):
        lines.append(f"- **Grafana 监控窗口**: {g_url}")

    saturated = [s["id"] for s in payload.get("scenarios", []) if s.get("loadgen_saturated")]
    if saturated:
        lines.append(f"- **警告 (客户端 CPU >= 80%)**: `{', '.join(saturated)}` 阶段发压端可能已饱和")

    obs = payload.get("observability") or {}
    if md := obs.get("metrics_delta"):
        lines.append(
            f"- **服务端 `/metrics` 差值**: CPU `{md.get('cpu_seconds_delta')}s`, "
            f"RSS `{md.get('rss_mb_end')} MiB`, cgroup `{_fmt(md.get('cgroup_mb_end'))} MiB`, "
            f"Commands `{md.get('commands_delta'):,}`, "
            f"Flushes `{md.get('flushes_delta')}`, Compactions `{md.get('compactions_delta')}`, "
            f"WA `{_fmt(md.get('write_amplification'), '{:.2f}x')}`, "
            f"WAL `{md.get('wal_written_bytes_delta', 0):,} B`, "
            f"Compaction `{md.get('compaction_written_bytes_delta', 0):,} B`, "
            f"WriteStall `{md.get('write_stall_us_delta')} us`, "
            f"BlockCache `{_fmt(md.get('block_cache_hit_rate'), '{:.2%}')}`, "
            f"HotCache `{_fmt(md.get('hot_cache_hit_rate'), '{:.2%}')}` "
            f"(admission reject `{md.get('hot_cache_skipped_admission_delta', 0)}`), "
            f"DurableBatch/Fail `{md.get('durable_flush_batches_delta', 0)}`/`{md.get('durable_flush_failures_delta', 0)}` "
            f"Lag `{_fmt(md.get('durable_applied_lag_max_end'))}`"
        )
    elif info := obs.get("info_summary"):
        lines.append(
            f"- **服务端 `INFO` 摘要**: RSS `{info.get('rss_mb', '-')} MiB`, "
            f"cgroup `{info.get('cgroup_mb', '-')} MiB`, "
            f"总命令数 `{info.get('total_commands_processed', '-')}`"
        )

    lines.extend([
        "",
        "| 场景 | 状态 | QPS | P50 (us) | P99 (us) | P99.9 (us) | 发压 CPU% | 预热 |",
        "| :--- | :---: | ---: | ---: | ---: | ---: | ---: | :--- |",
    ])
    for sc in payload.get("scenarios", []):
        if sc.get("status") == "skipped":
            lines.append(f"| {sc['display_name']} | SKIP | - | - | - | - | - | {sc.get('reason', '')} |")
            continue
        warm = sc.get("warmup", {})
        warm_s = f"{warm.get('mode', 'none')}({warm.get('windows', 0)},{'ok' if warm.get('converged', True) else 'timeout'})"
        sat = "!" if sc.get("loadgen_saturated") else ""
        lines.append(
            f"| {sc['display_name']} | OK | {_fmt(sc.get('qps'), '{:,.0f}')} | "
            f"{_fmt(sc.get('p50_us'))} | {_fmt(sc.get('p99_us'))} | {_fmt(sc.get('p999_us'))} | "
            f"{_fmt(sc.get('loadgen_cpu_pct'))}%{sat} | {warm_s} |"
        )
    lines.append("")
    return "\n".join(lines)


def write_reports(reports_dir: Path, timestamp: str, label: str, payload: dict[str, Any]) -> tuple[Path, Path]:
    reports_dir.mkdir(parents=True, exist_ok=True)
    raw_dir = reports_dir / "raw"
    raw_dir.mkdir(parents=True, exist_ok=True)
    stem = f"{timestamp}-{label}"
    md_path = reports_dir / f"{stem}.md"
    json_path = raw_dir / f"{stem}.json"
    json_path.write_text(json.dumps(payload, indent=2, ensure_ascii=False), encoding="utf-8")
    md_path.write_text(render_markdown(payload), encoding="utf-8")
    return md_path, json_path


def compare_reports(paths: list[Path]) -> str:
    if len(paths) < 2:
        raise ValueError("compare 至少需要 2 份 raw JSON 文件")
    docs = [json.loads(p.read_text(encoding="utf-8")) for p in paths]
    headers = [f"{d.get('engine', '?')}:{d.get('label', p.stem)}" for d, p in zip(docs, paths, strict=True)]

    def _index(doc: dict[str, Any]) -> dict[str, dict[str, Any]]:
        return {sc["id"]: sc for sc in doc.get("scenarios", [])}

    maps = [_index(d) for d in docs]
    all_ids = list(dict.fromkeys(sid for m in maps for sid in m))
    lines = [
        f"# 横向性能对比 ({' vs '.join(headers)})",
        "",
        "| 场景 ID | " + " | ".join(f"{h} QPS (P99 us)" for h in headers) + " | 相对基准 (`[0]/[1]`) |",
        "| :--- | " + " | ".join("---:" for _ in headers) + " | ---: |",
    ]
    for sid in all_ids:
        cells = []
        for m in maps:
            item = m.get(sid)
            if not item or item.get("status") == "skipped":
                cells.append("SKIP" if item else "-")
            else:
                cells.append(f"{_fmt(item.get('qps'), '{:,.0f}')} ({_fmt(item.get('p99_us'))})")
        a = maps[0].get(sid, {}).get("qps")
        b = maps[1].get(sid, {}).get("qps")
        ratio = f"{a / b:.2f}x" if (a and b and b > 0) else "-"
        lines.append(f"| `{sid}` | " + " | ".join(cells) + f" | {ratio} |")
    lines.append("")
    return "\n".join(lines)
