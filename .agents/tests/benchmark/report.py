"""按 `doc-as-code` 五节 `BASELINE.md` 模板生成性能基准 Markdown 报告."""

from __future__ import annotations

import os
import platform
import subprocess
from pathlib import Path

from benchmark.scenarios import BenchResult
from common.config import repo_root


def _git_version_tag() -> str:
    root = repo_root()
    try:
        branch = subprocess.check_output(
            ["git", "rev-parse", "--abbrev-ref", "HEAD"], cwd=root, text=True
        ).strip()
        sha = subprocess.check_output(
            ["git", "rev-parse", "--short", "HEAD"], cwd=root, text=True
        ).strip()
        dirty = subprocess.check_output(
            ["git", "status", "--porcelain"], cwd=root, text=True
        ).strip()
        state = "dirty" if dirty else "clean"
        return f"`{branch}@{sha}` (`{state}`)"
    except Exception:
        return "`unknown`"


def _hardware_summary() -> str:
    cpu = platform.processor() or platform.machine()
    cores = os.cpu_count() or 1
    mem_gb = "unknown"
    meminfo = Path("/proc/meminfo")
    if meminfo.is_file():
        for line in meminfo.read_text(encoding="utf-8", errors="replace").splitlines():
            if line.startswith("MemTotal:"):
                kb = int(line.split()[1])
                mem_gb = f"{kb / 1024 / 1024:.1f} GiB"
                break
    return (
        f"CPU: `{cpu} ({cores} cores)`<br>"
        f"内存: `{mem_gb}`<br>"
        f"系统: `{platform.system()} {platform.release()}`"
    )


def _pair_comparisons(
    results: list[BenchResult], primary_target: str, ref_target: str
) -> list[tuple[BenchResult, BenchResult]]:
    order: list[str] = []
    by_key: dict[str, dict[str, BenchResult]] = {}
    for item in results:
        if item.key not in by_key:
            order.append(item.key)
            by_key[item.key] = {}
        by_key[item.key][item.target] = item
    pairs: list[tuple[BenchResult, BenchResult]] = []
    for k in order:
        grp = by_key[k]
        if primary_target in grp and ref_target in grp:
            pairs.append((grp[primary_target], grp[ref_target]))
    return pairs


def _fmt_num(val: float | None, digits: int = 2) -> str:
    return f"{val:.{digits}f}" if val is not None else "-"


def format_baseline_report(
    results: list[BenchResult],
    *,
    profile: str,
    elapsed_s: float,
    repro_cmd: str,
    primary_target: str,
    ref_target: str,
    report_stem: str,
) -> str:
    """生成严格对齐 `doc-as-code` 五节 `BASELINE.md` 模板的性能报告."""
    pairs = _pair_comparisons(results, primary_target, ref_target)
    lead, flat, lag = 0, 0, 0
    lead_lines: list[str] = []
    flat_lines: list[str] = []
    lag_lines: list[str] = []
    summary_rows: list[str] = []

    for cur, ref in pairs:
        if cur.qps is None or ref.qps is None or ref.qps <= 0:
            summary_rows.append(
                f"| `{cur.label}` | `{_fmt_num(cur.qps, 1)}` | `{_fmt_num(ref.qps, 1)}` | `不可比` | `首次建线` |"
            )
            continue
        ratio = cur.qps / ref.qps
        if ratio >= 1.05:
            lead += 1
            verdict = f"领先 ({ratio:.2f}x)"
            lead_lines.append(f"  - `{cur.label}`: `{ratio:.2f}x` (`{cur.qps:.1f}` vs `{ref.qps:.1f}` QPS)")
        elif ratio >= 0.85:
            flat += 1
            verdict = f"持平 ({ratio:.2f}x)"
            flat_lines.append(f"  - `{cur.label}`: `{ratio:.2f}x` (`{cur.qps:.1f}` vs `{ref.qps:.1f}` QPS)")
        else:
            lag += 1
            verdict = f"落后 ({ratio:.2f}x)"
            lag_lines.append(f"  - `{cur.label}`: `{ratio:.2f}x` (`{cur.qps:.1f}` vs `{ref.qps:.1f}` QPS)")
        summary_rows.append(
            f"| `{cur.label}` | `{cur.qps:.1f} QPS / {_fmt_num(cur.p99_ms)} ms` | `{ref.qps:.1f} QPS / {_fmt_num(ref.p99_ms)} ms` | `{verdict}` | `首次建线` |"
        )

    pg_rows = [r for r in results if r.suite == "PG"]
    pb_rows = [r for r in results if r.suite == "PB"]

    lines = [
        f"# AiKv 性能基准报告 ({profile})",
        "",
        "| 字段 | 内容 |",
        "| :--- | :--- |",
        f"| **版本** | {_git_version_tag()} |",
        "| **报告性质** | `过程调试` |",
        f"| **总耗时** | `{elapsed_s:.2f}s` |",
        f"| **对比基线** | 横向: `{primary_target}` vs `{ref_target}`<br>纵向: `首次建线` |",
        f"| **测试环境** | {_hardware_summary()} |",
        f"| **复现命令** | `{repro_cmd}` |",
        "",
        "## 1. 快速结论",
        "",
        "### 1.1 总体评价",
        "",
        f"- `{primary_target}` 相对 `{ref_target}`: `{lead}` 项领先, `{flat}` 项持平, `{lag}` 项落后 (无对照数据时详见第 5 节实测明细).",
        "",
        "### 1.2 相对上一基线变化",
        "",
        "- **显著提升**: `首次建线`",
        "- **显著倒退**: `无`",
        "- **变化原因**: `首次建线`.",
        "",
        "### 1.3 相对对照基线关键结果",
        "",
        "- **显著领先**:",
        *(lead_lines or ["  - `无`"]),
        "- **基本持平**:",
        *(flat_lines or ["  - `无`"]),
        "- **主要短板**:",
        *(lag_lines or ["  - `无`"]),
        "- **环境差异不可比**:",
        "  - `单机 vs 集群`: 单机 `storage.sync_wal = false` 而集群 `RaftLogDB` 强刷 `fdatasync`.",
        "",
        "## 2. 直观图表对比",
        "",
        f"![通用标准基准相对基线吞吐倍率](./charts/{report_stem}-generic.svg)",
        "",
        f"![业务专项基准相对基线吞吐倍率](./charts/{report_stem}-business.svg)",
        "",
        f"![核心场景 P99 尾延迟对比](./charts/{report_stem}-p99.svg)",
        "",
        "## 3. 核心场景对比摘要",
        "",
        "| 场景 | 被测系统 | 对照基线 | 相对表现 | 相对上版变化 |",
        "| :--- | ---: | ---: | :---: | :---: |",
        *(summary_rows or ["| `无配对对照` | `-` | `-` | `-` | `首次建线` |"]),
        "",
        "## 4. 测试环境与公平对齐说明",
        "",
        f"- **软件与工具链**: `Python {platform.python_version()}`, `BenchProfile={profile}`, `[PG]` 优先 `redis-benchmark` + 预热, `[PB]` Python 预热分位采样.",
        "- **公平对齐配置**:",
        "",
        "| 配置维度 | 被测系统 | 对照基线 | 对齐说明 |",
        "| :--- | :--- | :--- | :--- |",
        "| 并发与预热 | 统一 `BenchProfile` | 统一 `BenchProfile` | 正式采样前丢弃预热轮 |",
        "| 刷盘语义 | 集群 `RaftLogDB fdatasync` | 单机 `sync_wal = false` | 跨模式存在落盘强同步差异 |",
        "",
        "- **已知不可对齐差异披露**: 单机 `storage.sync_wal = false`, 集群 `RaftLogDB` 强刷 `fdatasync`; 外部基线若无 `JSON.*`/`ATOM.EXEC` 命令则在 `[PB]` 中标记跳过.",
        "",
        "## 5. 原始实测明细",
        "",
        "### 5.1 通用标准基准",
        "",
        *_format_detail_table(pg_rows),
        "",
        "### 5.2 业务专项基准",
        "",
        *_format_detail_table(pb_rows),
        "",
    ]
    return "\n".join(lines)


def _format_detail_table(rows: list[BenchResult]) -> list[str]:
    out = [
        "| 场景 | 目标 | QPS | P50 (ms) | P99 (ms) | P999 (ms) | 峰值 RSS (MiB) | 驱动 | 标识 |",
        "| :--- | :--- | ---: | ---: | ---: | ---: | ---: | :--- | :--- |",
    ]
    for r in rows:
        out.append(
            f"| `{r.label}` | `{r.target}` | `{_fmt_num(r.qps, 1)}` | "
            f"`{_fmt_num(r.p50_ms)}` | `{_fmt_num(r.p99_ms)}` | `{_fmt_num(r.p999_ms)}` | "
            f"`{_fmt_num(r.rss_mb, 1)}` | `{r.driver}` | `{r.key}` |"
        )
    return out
