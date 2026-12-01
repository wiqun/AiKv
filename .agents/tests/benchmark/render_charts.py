#!/usr/bin/env python3
"""从性能基准 Markdown 报告第 5 节明细表生成多张横向对比 SVG 矢量柱状图."""

from __future__ import annotations

import argparse
import html
import math
import re
from dataclasses import dataclass
from pathlib import Path

FONT_STACK = "-apple-system, BlinkMacSystemFont, 'PingFang SC', 'Segoe UI', Roboto, sans-serif"
CARD_W = 860
LABEL_X = 240
PLOT_X = 256
PLOT_W = 504


@dataclass
class ParsedRow:
    """单行基准明细解析结果."""

    label: str
    target: str
    qps: float | None
    p99_ms: float | None


def _parse_num(cell: str) -> float | None:
    cleaned = cell.strip().strip("`").replace(",", "")
    if not cleaned or cleaned in ("-", "—", "N/A"):
        return None
    try:
        return float(cleaned)
    except ValueError:
        return None


def _clean_label(raw: str) -> str:
    text = raw.strip().strip("`")
    return re.sub(r"^\[[A-Z]+\]\s*", "", text)


def parse_sections(text: str) -> dict[str, list[ParsedRow]]:
    """解析 `### 5.1` 与 `### 5.2` 节中的明细表."""
    secs: dict[str, list[ParsedRow]] = {"5.1": [], "5.2": []}
    cur: str | None = None
    for line in text.splitlines():
        s = line.strip()
        if s.startswith("### 5.1"):
            cur = "5.1"
        elif s.startswith("### 5.2"):
            cur = "5.2"
        elif s.startswith("## ") and not s.startswith("### 5."):
            cur = None
        elif cur and s.startswith("|"):
            cols = [c.strip() for c in s.strip("|").split("|")]
            if len(cols) >= 5 and not cols[0].startswith(("场景", ":---")):
                secs[cur].append(
                    ParsedRow(
                        label=_clean_label(cols[0]),
                        target=cols[1].strip("`"),
                        qps=_parse_num(cols[2]),
                        p99_ms=_parse_num(cols[4]),
                    )
                )
    return secs


def _pair_rows(rows: list[ParsedRow]) -> tuple[list[tuple[str, ParsedRow, ParsedRow]], str, str]:
    order: list[str] = []
    by_label: dict[str, dict[str, ParsedRow]] = {}
    targets: list[str] = []
    for r in rows:
        if r.label not in by_label:
            order.append(r.label)
            by_label[r.label] = {}
        by_label[r.label][r.target] = r
        if r.target not in targets:
            targets.append(r.target)
    if len(targets) < 2:
        return [], targets[0] if targets else "a", "b"
    if "cluster" in targets and "standalone" in targets:
        cur_t, ref_t = "cluster", "standalone"
    else:
        cur_t, ref_t = targets[0], targets[-1]
    paired = [
        (lbl, by_label[lbl][cur_t], by_label[lbl][ref_t])
        for lbl in order
        if cur_t in by_label[lbl] and ref_t in by_label[lbl]
    ]
    return paired, cur_t, ref_t


def _nice_axis_max(val: float) -> tuple[float, list[float]]:
    raw = max(val * 1.15, 0.5)
    step_base = 10 ** math.floor(math.log10(raw / 4.0))
    for mul in (1.0, 2.0, 2.5, 5.0, 10.0):
        step = step_base * mul
        top = math.ceil(raw / step) * step
        if top / step <= 6:
            return top, [round(step * i, 4) for i in range(int(round(top / step)) + 1)]
    return raw, [0.0, round(raw / 2, 2), round(raw, 2)]


def _svg_header(title: str, subtitle: str, legend: list[tuple[str, str, bool]], h: int) -> list[str]:
    out = [
        f'<svg xmlns="http://www.w3.org/2000/svg" width="{CARD_W}" height="{h}" viewBox="0 0 {CARD_W} {h}">',
        f'  <rect x="1" y="1" width="{CARD_W - 2}" height="{h - 2}" rx="12" fill="#FFFFFF" stroke="#CBD5E1" stroke-width="1"/>',
        f'  <text x="24" y="34" font-family="{FONT_STACK}" font-size="16" font-weight="700" fill="#0F172A">{html.escape(title)}</text>',
        f'  <text x="24" y="54" font-family="{FONT_STACK}" font-size="12" fill="#64748B">{html.escape(subtitle)}</text>',
    ]
    lx = 24
    for text, color, is_line in legend:
        if is_line:
            out.append(f'  <line x1="{lx}" y1="73" x2="{lx + 16}" y2="73" stroke="{color}" stroke-width="2" stroke-dasharray="4,3"/>')
        else:
            out.append(f'  <rect x="{lx}" y="67" width="12" height="12" rx="3" fill="{color}"/>')
        tx = lx + (22 if is_line else 18)
        out.append(f'  <text x="{tx}" y="77" font-family="{FONT_STACK}" font-size="12" fill="#334155">{html.escape(text)}</text>')
        lx = tx + len(text) * 10 + 22
    return out


def _svg_grid(ticks: list[float], x_max: float, top_y: int, bot_y: int, unit: str) -> list[str]:
    out: list[str] = []
    for t in ticks:
        x = PLOT_X + (t / x_max) * PLOT_W
        out.append(f'  <line x1="{x:.1f}" y1="{top_y}" x2="{x:.1f}" y2="{bot_y}" stroke="#E2E8F0" stroke-width="1" stroke-dasharray="3,3"/>')
        out.append(f'  <text x="{x:.1f}" y="{bot_y + 18}" text-anchor="middle" font-family="{FONT_STACK}" font-size="11" fill="#64748B">{html.escape(f"{t:g}{unit}")}</text>')
    return out


def _ratio_color(ratio: float) -> str:
    if ratio >= 1.05:
        return "#2563EB"
    if ratio >= 0.85:
        return "#64748B"
    return "#F97316"


def render_ratio_svg(title: str, subtitle: str, ref_label: str, items: list[tuple[str, float]]) -> str:
    row_h, top_y = 34, 98
    bot_y = top_y + len(items) * row_h
    x_max, ticks = _nice_axis_max(max([v for _, v in items] + [1.0]))
    legend = [
        ("领先 (>=1.05x)", "#2563EB", False),
        ("持平 (0.85~1.05x)", "#64748B", False),
        ("落后 (<0.85x)", "#F97316", False),
        (f"{ref_label} 1.0x 基线", "#DC2626", True),
    ]
    out = _svg_header(title, subtitle, legend, bot_y + 38)
    out.extend(_svg_grid(ticks, x_max, top_y, bot_y, "x"))
    ref_x = PLOT_X + (1.0 / x_max) * PLOT_W
    out.append(f'  <line x1="{ref_x:.1f}" y1="{top_y - 4}" x2="{ref_x:.1f}" y2="{bot_y}" stroke="#DC2626" stroke-width="1.5" stroke-dasharray="5,4"/>')
    for idx, (label, ratio) in enumerate(items):
        cy = top_y + idx * row_h
        w = max(2.0, (ratio / x_max) * PLOT_W)
        color = _ratio_color(ratio)
        out.append(f'  <text x="{LABEL_X}" y="{cy + 21}" text-anchor="end" font-family="{FONT_STACK}" font-size="12" fill="#1E293B">{html.escape(label)}</text>')
        out.append(f'  <rect x="{PLOT_X}" y="{cy + 6}" width="{w:.1f}" height="20" rx="5" fill="{color}"/>')
        out.append(f'  <text x="{PLOT_X + w + 8:.1f}" y="{cy + 21}" font-family="{FONT_STACK}" font-size="12" font-weight="700" fill="{color}">{ratio:.2f}x</text>')
    out.append("</svg>")
    return "\n".join(out) + "\n"


def render_grouped_p99_svg(
    title: str, subtitle: str, names: tuple[str, str], groups: list[tuple[str, float, float]]
) -> str:
    grp_h, top_y = 48, 98
    bot_y = top_y + len(groups) * grp_h
    x_max, ticks = _nice_axis_max(max(max(a, b) for _, a, b in groups))
    legend = [(names[0], "#2563EB", False), (names[1], "#94A3B8", False)]
    out = _svg_header(title, subtitle, legend, bot_y + 38)
    out.extend(_svg_grid(ticks, x_max, top_y, bot_y, " ms"))
    for idx, (label, v1, v2) in enumerate(groups):
        gy = top_y + idx * grp_h
        w1 = max(2.0, (v1 / x_max) * PLOT_W)
        w2 = max(2.0, (v2 / x_max) * PLOT_W)
        out.append(f'  <text x="{LABEL_X}" y="{gy + 27}" text-anchor="end" font-family="{FONT_STACK}" font-size="12" fill="#1E293B">{html.escape(label)}</text>')
        out.append(f'  <rect x="{PLOT_X}" y="{gy + 5}" width="{w1:.1f}" height="15" rx="4" fill="#2563EB"/>')
        out.append(f'  <text x="{PLOT_X + w1 + 8:.1f}" y="{gy + 17}" font-family="{FONT_STACK}" font-size="11.5" font-weight="700" fill="#2563EB">{v1:.2f} ms</text>')
        out.append(f'  <rect x="{PLOT_X}" y="{gy + 24}" width="{w2:.1f}" height="15" rx="4" fill="#94A3B8"/>')
        out.append(f'  <text x="{PLOT_X + w2 + 8:.1f}" y="{gy + 36}" font-family="{FONT_STACK}" font-size="11.5" font-weight="600" fill="#475569">{v2:.2f} ms</text>')
    out.append("</svg>")
    return "\n".join(out) + "\n"


def generate_for_report(report_path: Path) -> list[Path]:
    """解析单份报告并在同级 `charts/` 生成 3 张 SVG 图表."""
    secs = parse_sections(report_path.read_text(encoding="utf-8"))
    chart_dir = report_path.parent / "charts"
    chart_dir.mkdir(parents=True, exist_ok=True)
    stem = report_path.stem
    written: list[Path] = []

    for sec_id, suffix, title in (
        ("5.1", "generic", "通用标准基准相对吞吐倍率"),
        ("5.2", "business", "业务专项基准相对吞吐倍率"),
    ):
        paired, cur_t, ref_t = _pair_rows(secs[sec_id])
        items = [
            (lbl, cur.qps / ref.qps)
            for lbl, cur, ref in paired
            if cur.qps and ref.qps and ref.qps > 0
        ]
        if items:
            p = chart_dir / f"{stem}-{suffix}.svg"
            sub = f"基于 {cur_t} / {ref_t} 吞吐倍率 (>1.0 领先)"
            p.write_text(render_ratio_svg(title, sub, ref_t, items), encoding="utf-8")
            written.append(p)

    paired_all, cur_t, ref_t = _pair_rows(secs["5.1"] + secs["5.2"])
    p99_groups = [
        (lbl, cur.p99_ms, ref.p99_ms)
        for lbl, cur, ref in paired_all
        if cur.p99_ms is not None and ref.p99_ms is not None
    ]
    if p99_groups:
        p = chart_dir / f"{stem}-p99.svg"
        p.write_text(
            render_grouped_p99_svg(
                "核心场景 P99 尾延迟对比",
                "单位: ms (数值越低代表尾延迟隔离性越优)",
                (cur_t, ref_t),
                p99_groups,
            ),
            encoding="utf-8",
        )
        written.append(p)
    return written


def main() -> int:
    parser = argparse.ArgumentParser(description="生成性能基准对比 SVG 图表")
    parser.add_argument("reports", nargs="+", type=Path)
    args = parser.parse_args()
    for path in args.reports:
        for svg in generate_for_report(path):
            print(f"generated: {svg}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
