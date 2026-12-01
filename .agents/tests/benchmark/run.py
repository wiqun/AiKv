#!/usr/bin/env python3
"""AiKv 性能基准测试驱动 (`[PG]` 通用基准 + `[PB]` 业务专项)."""

from __future__ import annotations

import argparse
import re
import shutil
import subprocess
import sys
import threading
import time
from concurrent.futures import ThreadPoolExecutor
from dataclasses import dataclass
from pathlib import Path
from typing import Any

TESTS_ROOT = Path(__file__).resolve().parents[1]
if str(TESTS_ROOT) not in sys.path:
    sys.path.insert(0, str(TESTS_ROOT))

from common.harness import ManagedCluster  # noqa: E402

PROFILES: dict[str, dict[str, int]] = {
    "quick": {"c": 16, "n_p1": 4000, "n_p16": 12000, "py_threads": 8, "py_ops": 80},
    "dev": {"c": 50, "n_p1": 20000, "n_p16": 50000, "py_threads": 16, "py_ops": 150},
    "full": {"c": 50, "n_p1": 50000, "n_p16": 100000, "py_threads": 16, "py_ops": 400},
}


@dataclass
class BenchMetric:
    """单条基准观测结果."""

    suite: str
    scenario: str
    mode: str
    qps: float
    p99_ms: float
    driver: str


def _parse_redis_benchmark_csv(stdout: str, mode: str) -> list[BenchMetric]:
    out: list[BenchMetric] = []
    pat = re.compile(r'^"([^"]+)",([0-9.]+)')
    for line in stdout.splitlines():
        m = pat.match(line.strip())
        if m:
            cmd, rps = m.group(1), float(m.group(2))
            out.append(BenchMetric("PG", cmd, mode, rps, 0.0, "redis-benchmark"))
    return out


def _run_generic_bench(mc: ManagedCluster, mode: str, prof: dict[str, int]) -> list[BenchMetric]:
    port = mc.specs[1].client_port
    if shutil.which("redis-benchmark"):
        metrics: list[BenchMetric] = []
        for pipe, total in ((1, prof["n_p1"]), (16, prof["n_p16"])):
            cmd = [
                "redis-benchmark", "-h", "127.0.0.1", "-p", str(port),
                "-c", str(prof["c"]), "-n", str(total), "-r", "10000",
                "-t", "set,get,hset", "-P", str(pipe), "--csv",
            ]
            if mode == "cluster":
                cmd.insert(1, "--cluster")
            res = subprocess.run(cmd, capture_output=True, text=True, timeout=120, check=True)
            for item in _parse_redis_benchmark_csv(res.stdout, mode):
                item.scenario = f"{item.scenario} (P={pipe})"
                metrics.append(item)
        return metrics
    return _run_python_ops_bench(mc, mode, prof, "PG", ("SET", "GET", "HSET"))


def _run_business_bench(mc: ManagedCluster, mode: str, prof: dict[str, int]) -> list[BenchMetric]:
    return _run_python_ops_bench(mc, mode, prof, "PB", ("EVALSHA", "ZADD", "RANGE16K"))


def _run_python_ops_bench(
    mc: ManagedCluster,
    mode: str,
    prof: dict[str, int],
    suite: str,
    ops: tuple[str, ...],
) -> list[BenchMetric]:
    threads = prof["py_threads"]
    ops_per_t = prof["py_ops"]

    def make_cli() -> Any:
        return mc.cluster_client() if mode == "cluster" else mc.client(1)

    init_cli = make_cli()
    script = "return redis.call('GET', KEYS[1])"
    sha = init_cli.script_load(script)
    payload_16k = "B" * 16384
    for tid in range(threads):
        tag = f"{{bench_{tid}}}"
        init_cli.set(f"{tag}:get", "val")
        init_cli.set(f"{tag}:blob", payload_16k)
        init_cli.hset(f"{tag}:h", "f", "v")
        init_cli.zadd(f"{tag}:z", {"m": 1.0})
    init_cli.close()

    results: list[BenchMetric] = []
    for op in ops:
        lat_ms: list[float] = []
        lock = threading.Lock()

        def worker(tid: int) -> None:
            cli = make_cli()
            tag = f"{{bench_{tid}}}"
            local: list[float] = []
            try:
                for i in range(ops_per_t):
                    t0 = time.perf_counter()
                    if op == "SET":
                        cli.set(f"{tag}:set", f"v{i}")
                    elif op == "GET":
                        cli.get(f"{tag}:get")
                    elif op == "HSET":
                        cli.hset(f"{tag}:h", f"f{i % 32}", f"v{i}")
                    elif op == "ZADD":
                        cli.zadd(f"{tag}:z", {f"m{i % 64}": float(i)})
                    elif op == "EVALSHA":
                        try:
                            cli.evalsha(sha, 1, f"{tag}:get")
                        except Exception:
                            cli.eval(script, 1, f"{tag}:get")
                    elif op == "RANGE16K":
                        cli.getrange(f"{tag}:blob", 4096, 8191)
                    local.append((time.perf_counter() - t0) * 1000.0)
            finally:
                cli.close()
            with lock:
                lat_ms.extend(local)

        t_start = time.perf_counter()
        with ThreadPoolExecutor(max_workers=threads) as pool:
            list(pool.map(worker, range(threads)))
        elapsed = time.perf_counter() - t_start
        lat_ms.sort()
        p99 = lat_ms[min(len(lat_ms) - 1, int(len(lat_ms) * 0.99))]
        results.append(BenchMetric(suite, op, mode, (threads * ops_per_t) / elapsed, p99, "python-client"))
    return results


def _format_markdown(metrics: list[BenchMetric], profile: str) -> str:
    lines = [
        "# AiKv 性能基准测试报告",
        "",
        f"- **档位**: `{profile}`",
        "- **口径披露**: 单机模式默认 `storage.sync_wal = false`; 集群模式 `RaftLogDB` 默认强刷 `fdatasync`",
        "",
        "## 原生明细表",
        "",
        "| 套件 | 场景 | 模式 | QPS | P99 (ms) | 驱动 |",
        "| :--- | :--- | :--- | ---: | ---: | :--- |",
    ]
    for m in metrics:
        p99_str = f"{m.p99_ms:.2f}" if m.p99_ms > 0 else "-"
        lines.append(f"| `{m.suite}` | `{m.scenario}` | `{m.mode}` | `{m.qps:.1f}` | `{p99_str}` | `{m.driver}` |")
    return "\n".join(lines) + "\n"


def main() -> int:
    parser = argparse.ArgumentParser(description="AiKv 外部黑盒性能基准")
    parser.add_argument("--profile", choices=tuple(PROFILES.keys()), default="dev")
    parser.add_argument("--mode", choices=("standalone", "cluster", "both"), default="both")
    parser.add_argument("--suite", choices=("generic", "business", "all"), default="all")
    parser.add_argument("--report", type=Path, default=None)
    args = parser.parse_args()

    prof = PROFILES[args.profile]
    modes = ("standalone", "cluster") if args.mode == "both" else (args.mode,)
    metrics: list[BenchMetric] = []
    for mode in modes:
        with ManagedCluster(mode=mode) as mc:
            if args.suite in ("generic", "all"):
                metrics.extend(_run_generic_bench(mc, mode, prof))
            if args.suite in ("business", "all"):
                metrics.extend(_run_business_bench(mc, mode, prof))

    md = _format_markdown(metrics, args.profile)
    print(md)
    if args.report:
        args.report.parent.mkdir(parents=True, exist_ok=True)
        args.report.write_text(md, encoding="utf-8")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
