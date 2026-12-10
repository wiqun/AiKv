#!/usr/bin/env python3
"""AiKv 黑盒性能测试套件 CLI (`run | compare | list`)."""

from __future__ import annotations

import argparse
import os
import sys
import uuid
from datetime import datetime, timezone
from pathlib import Path

TESTS_ROOT = Path(__file__).resolve().parents[1]
if str(TESTS_ROOT) not in sys.path:
    sys.path.insert(0, str(TESTS_ROOT))

from benchmark.driver import PythonAsyncDriver  # noqa: E402
from benchmark.observability import build_grafana_url  # noqa: E402
from benchmark.pipeline import BenchmarkPipeline, probe_target  # noqa: E402
from benchmark.report import compare_reports, write_reports  # noqa: E402
from benchmark.workloads import load_profile  # noqa: E402

BENCH_DIR = Path(__file__).resolve().parent


def _load_local_dotenv() -> None:
    for candidate in (BENCH_DIR / ".env", TESTS_ROOT.parents[1] / ".env"):
        if not candidate.is_file():
            continue
        for raw in candidate.read_text(encoding="utf-8").splitlines():
            line = raw.strip()
            if not line or line.startswith("#") or "=" not in line:
                continue
            k, v = line.split("=", 1)
            os.environ.setdefault(k.strip(), v.strip().strip("\"'"))


def _cmd_run(args: argparse.Namespace) -> int:
    profile_path = BENCH_DIR / "profiles" / f"{args.profile}.toml"
    scenarios = load_profile(profile_path)
    if args.scenario:
        wanted = {s.strip() for s in args.scenario.split(",") if s.strip()}
        scenarios = [s for s in scenarios if s.id in wanted]
        if not scenarios:
            raise SystemExit(f"no matching scenario in {args.profile}: {args.scenario}")

    target, tags, caps, engine_guess = probe_target(args.host, args.port, args.password)
    pipe = BenchmarkPipeline(
        driver=PythonAsyncDriver(),
        target=target,
        supported_capabilities=caps,
        cluster_tags=tags,
        metrics_url=args.metrics_url,
    )
    prefix = f"bench:{uuid.uuid4().hex[:8]}"
    result = pipe.run(
        scenarios,
        prefix=prefix,
        skip_seed=args.skip_seed,
        skip_warmup=args.skip_warmup,
        cleanup=args.cleanup,
    )
    ts = datetime.now(timezone.utc).strftime("%Y%m%d-%H%M%S")
    label = args.label or f"{engine_guess}-{args.profile}"
    grafana_url = ""
    if args.grafana_url:
        win = result["window_ms"]
        grafana_url = build_grafana_url(
            args.grafana_url,
            from_ms=win["from"],
            to_ms=win["to"],
            host_name=args.grafana_host_name,
            container_name=args.grafana_container_name,
        )

    payload = {
        "engine": engine_guess,
        "profile": args.profile,
        "label": label,
        "timestamp": ts,
        "grafana_url": grafana_url,
        **result,
    }
    md_path, json_path = write_reports(BENCH_DIR / "reports", ts, label, payload)
    print(f"[REPORT] {md_path}")
    print(f"[RAW]    {json_path}")
    return 0


def main(argv: list[str] | None = None) -> int:
    _load_local_dotenv()
    parser = argparse.ArgumentParser(description="AiKv 纯协议六阶段黑盒性能测试")
    sub = parser.add_subparsers(dest="cmd", required=True)

    p_run = sub.add_parser("run", help="执行性能基准测试")
    p_run.add_argument("--host", default=os.environ.get("BLACKBOX_HOST", "127.0.0.1"))
    p_run.add_argument("--port", type=int, default=int(os.environ.get("BLACKBOX_PORT", "6379")))
    p_run.add_argument("--password", default=os.environ.get("BLACKBOX_PASSWORD"))
    p_run.add_argument("--metrics-url", default=os.environ.get("AIKV_METRICS_URL"))
    p_run.add_argument("--grafana-url", default=os.environ.get("GRAFANA_URL"))
    p_run.add_argument("--grafana-host-name", default=os.environ.get("GRAFANA_HOST_NAME", ""))
    p_run.add_argument("--grafana-container-name", default=os.environ.get("GRAFANA_CONTAINER_NAME", ""))
    p_run.add_argument("--profile", default="smoke", choices=["smoke", "generic", "business"])
    p_run.add_argument("--scenario", default=None, help="逗号分隔场景 ID 过滤")
    p_run.add_argument("--skip-seed", action="store_true")
    p_run.add_argument("--skip-warmup", action="store_true")
    p_run.add_argument("--cleanup", default="prefix", choices=["prefix", "flush", "none"])
    p_run.add_argument("--label", default=None)

    p_cmp = sub.add_parser("compare", help="对比多份 raw JSON 报告")
    p_cmp.add_argument("files", nargs="+", type=Path)

    p_list = sub.add_parser("list", help="列出指定 profile 的全部场景")
    p_list.add_argument("--profile", default="generic", choices=["smoke", "generic", "business"])

    args = parser.parse_args(argv)
    if args.cmd == "run":
        return _cmd_run(args)
    if args.cmd == "compare":
        print(compare_reports(args.files))
        return 0
    for sc in load_profile(BENCH_DIR / "profiles" / f"{args.profile}.toml"):
        print(f"{sc.id:<24} {sc.display_name} ({' '.join(sc.cmd_template[:2])})")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
