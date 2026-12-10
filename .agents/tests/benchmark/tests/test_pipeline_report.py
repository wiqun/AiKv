"""切片 5 TDD 测试: 六阶段流水线 (能力探测 SKIP, steady 收敛, 清理兜底) 与报告对比."""

from __future__ import annotations

import json
from pathlib import Path

from benchmark.driver import DriverResult, DriverTarget
from benchmark.pipeline import BenchmarkPipeline, is_steady_converged
from benchmark.report import compare_reports, write_reports
from benchmark.workloads import BenchmarkScenario


class FakeDriver:
    def __init__(self, qps_seq: list[float]) -> None:
        self.calls: list[tuple[tuple[str, ...], float, int]] = []
        self._seq = list(qps_seq)

    def run(self, target: DriverTarget, spec) -> DriverResult:
        self.calls.append((spec.cmd_template, spec.duration_s, spec.requests))
        qps = self._seq.pop(0) if self._seq else 50000.0
        return DriverResult(
            ops=int(qps * max(1.0, spec.duration_s)),
            errors=0,
            duration_s=max(1.0, spec.duration_s),
            qps=qps,
            avg_us=100.0,
            p50_us=80.0,
            p95_us=150.0,
            p99_us=220.0,
            p999_us=450.0,
            max_us=900.0,
            loadgen_cpu_pct=25.0,
            loadgen_saturated=False,
        )


def test_steady_convergence_and_capability_skip() -> None:
    assert is_steady_converged([10000.0, 10100.0, 10050.0], window=3, threshold=0.05)
    assert not is_steady_converged([10000.0, 13000.0, 10050.0], window=3, threshold=0.05)

    sc_ok = BenchmarkScenario(
        id="get_p1",
        display_name="[PG] GET",
        group="generic",
        cmd_template=("GET", "{prefix}:str:{id}"),
        warmup_mode="steady",
        warmup_window_s=1.0,
        max_warmup_s=5.0,
    )
    sc_skip = BenchmarkScenario(
        id="atom_exec_p1",
        display_name="[PB] ATOM.EXEC",
        group="business",
        cmd_template=("ATOM.EXEC", "[]"),
        requires_capabilities=("ATOM.EXEC",),
    )

    cleaned: list[str] = []
    driver = FakeDriver([10000.0, 10100.0, 10050.0, 10200.0])
    pipe = BenchmarkPipeline(
        driver=driver,
        target=DriverTarget(endpoints=[("127.0.0.1", 6379)]),
        supported_capabilities={"GET", "SET"},
        cleanup_fn=lambda mode, prefix: cleaned.append(f"{mode}:{prefix}"),
    )
    out = pipe.run([sc_ok, sc_skip], prefix="bench:test", skip_seed=True, skip_warmup=False, cleanup="prefix")
    assert out["scenarios"][0]["status"] == "ok"
    assert out["scenarios"][0]["warmup"]["converged"] is True
    assert out["scenarios"][1]["status"] == "skipped"
    assert cleaned == ["prefix:bench:test"]


def test_write_reports_and_compare(tmp_path: Path) -> None:
    base = {
        "engine": "aikv",
        "profile": "smoke",
        "label": "cand",
        "timestamp": "20261210-160000",
        "grafana_url": "http://127.0.0.1:3000/d/aikv?from=1&to=2",
        "scenarios": [
            {
                "id": "get_p1",
                "display_name": "[PG] GET",
                "status": "ok",
                "qps": 120000.0,
                "p50_us": 80.0,
                "p99_us": 200.0,
                "p999_us": 400.0,
                "loadgen_cpu_pct": 30.0,
                "loadgen_saturated": False,
                "warmup": {"mode": "fixed", "windows": 1, "converged": True},
            }
        ],
    }
    other = {
        **base,
        "engine": "kvrocks",
        "label": "ref",
        "scenarios": [{**base["scenarios"][0], "qps": 60000.0, "p99_us": 400.0}],
    }
    md_p, raw_p = write_reports(tmp_path / "reports", "20261210-160000", "cand", base)
    assert md_p == tmp_path / "reports" / "20261210-160000-cand.md"
    assert raw_p == tmp_path / "reports" / "raw" / "20261210-160000-cand.json"
    assert "http://127.0.0.1:3000/d/aikv" in md_p.read_text(encoding="utf-8")

    p1 = tmp_path / "a.json"
    p2 = tmp_path / "b.json"
    p1.write_text(json.dumps(base), encoding="utf-8")
    p2.write_text(json.dumps(other), encoding="utf-8")
    cmp_md = compare_reports([p1, p2])
    assert "2.00x" in cmp_md
