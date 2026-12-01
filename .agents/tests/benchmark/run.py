#!/usr/bin/env python3
"""AiKv 性能基准测试驱动 (`[PG]` 通用基准 + `[PB]` 业务专项)."""

from __future__ import annotations

import argparse
import sys
import time
from pathlib import Path

TESTS_ROOT = Path(__file__).resolve().parents[1]
if str(TESTS_ROOT) not in sys.path:
    sys.path.insert(0, str(TESTS_ROOT))

from benchmark.render_charts import generate_for_report  # noqa: E402
from benchmark.report import format_baseline_report  # noqa: E402
from benchmark.scenarios import (  # noqa: E402
    PROFILES,
    BenchResult,
    run_business_suite,
    run_generic_suite,
)
from common.adapters import ExternalEndpoint, ManagedCluster, TargetAdapter  # noqa: E402


def _parse_host_port(raw: str) -> tuple[str, int]:
    if ":" not in raw:
        raise ValueError(f"--baseline 格式应为 HOST:PORT, 当前为 {raw!r}")
    host, port_s = raw.rsplit(":", 1)
    return host.strip() or "127.0.0.1", int(port_s)


def _run_for_adapter(
    adapter: TargetAdapter,
    target_name: str,
    suite: str,
    prof: dict[str, int],
) -> list[BenchResult]:
    out: list[BenchResult] = []
    if suite in ("generic", "all"):
        out.extend(run_generic_suite(adapter, prof, target_name))
    if suite in ("business", "all"):
        out.extend(run_business_suite(adapter, prof, target_name))
    return out


def main() -> int:
    parser = argparse.ArgumentParser(description="AiKv 外部黑盒性能基准")
    parser.add_argument("--profile", choices=tuple(PROFILES.keys()), default="dev")
    parser.add_argument("--mode", choices=("standalone", "cluster", "both"), default="both")
    parser.add_argument("--suite", choices=("generic", "business", "all"), default="all")
    parser.add_argument("--baseline", type=str, default=None, help="外部对照端点 HOST:PORT")
    parser.add_argument("--baseline-label", type=str, default="baseline")
    parser.add_argument("--report", type=Path, default=None)
    parser.add_argument("--render-charts", action="store_true", help="生成同级 charts/*.svg")
    args = parser.parse_args()

    prof = PROFILES[args.profile]
    modes = ("standalone", "cluster") if args.mode == "both" else (args.mode,)
    results: list[BenchResult] = []
    t0 = time.perf_counter()

    for mode in modes:
        with ManagedCluster(mode=mode) as mc:
            results.extend(_run_for_adapter(mc, mode, args.suite, prof))

    if args.baseline:
        b_host, b_port = _parse_host_port(args.baseline)
        with ExternalEndpoint(host=b_host, port=b_port, label=args.baseline_label) as ext:
            results.extend(_run_for_adapter(ext, args.baseline_label, args.suite, prof))
        primary_target = "cluster" if "cluster" in modes else modes[0]
        ref_target = args.baseline_label
    else:
        primary_target = "cluster" if "cluster" in modes else modes[0]
        ref_target = "standalone"

    elapsed_s = time.perf_counter() - t0
    stem = args.report.stem if args.report else f"bench-{args.profile}"
    repro = " ".join(sys.argv)
    md = format_baseline_report(
        results,
        profile=args.profile,
        elapsed_s=elapsed_s,
        repro_cmd=repro,
        primary_target=primary_target,
        ref_target=ref_target,
        report_stem=stem,
    )
    print(md)
    if args.report:
        args.report.parent.mkdir(parents=True, exist_ok=True)
        args.report.write_text(md, encoding="utf-8")
        if args.render_charts:
            for svg in generate_for_report(args.report):
                print(f"generated chart: {svg}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
