#!/usr/bin/env python3
"""从性能基准 Markdown 报告生成 Standalone vs Cluster 横向对比 SVG 图表."""

from __future__ import annotations

import argparse
import html
import re
from pathlib import Path


def parse_rows(text: str) -> list[tuple[str, str, float]]:
    rows: list[tuple[str, str, float]] = []
    for line in text.splitlines():
        if not line.startswith("| `P"):
            continue
        cols = [c.strip().strip("`") for c in line.strip("|").split("|")]
        if len(cols) >= 4:
            try:
                rows.append((cols[1], cols[2], float(cols[3])))
            except ValueError:
                pass
    return rows


def render_svg(rows: list[tuple[str, str, float]]) -> str:
    max_qps = max((q for _, _, q in rows), default=1.0)
    bar_h, gap, pad_l, plot_w = 22, 8, 220, 480
    height = 40 + len(rows) * (bar_h + gap)
    parts = [f'<svg xmlns="http://www.w3.org/2000/svg" width="780" height="{height}">']
    for idx, (scn, mode, qps) in enumerate(rows):
        y = 20 + idx * (bar_h + gap)
        w = max(2.0, (qps / max_qps) * plot_w)
        color = "#1c7ed6" if mode == "standalone" else "#f76707"
        label = html.escape(f"{scn} ({mode})")
        parts.append(f'<text x="{pad_l - 8}" y="{y + 15}" text-anchor="end" font-size="12">{label}</text>')
        parts.append(f'<rect x="{pad_l}" y="{y}" width="{w:.1f}" height="{bar_h}" fill="{color}" rx="3"/>')
        parts.append(f'<text x="{pad_l + w + 6:.1f}" y="{y + 15}" font-size="12">{qps:.1f}</text>')
    parts.append("</svg>")
    return "\n".join(parts)


def main() -> int:
    parser = argparse.ArgumentParser(description="生成性能基准对比 SVG")
    parser.add_argument("report", type=Path)
    parser.add_argument("-o", "--output", type=Path, default=None)
    args = parser.parse_args()
    rows = parse_rows(args.report.read_text(encoding="utf-8"))
    svg = render_svg(rows)
    out = args.output or args.report.with_suffix(".svg")
    out.write_text(svg, encoding="utf-8")
    print(f"wrote {out}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
