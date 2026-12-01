"""AiKv 性能基准场景定义, 预热采样与双驱动 (`redis-benchmark` + Python) 执行器."""

from __future__ import annotations

import csv
import io
import json
import shutil
import statistics
import subprocess
import threading
import time
from concurrent.futures import ThreadPoolExecutor
from dataclasses import dataclass
from typing import Any

import redis
from redis.cluster import RedisCluster
from redis.exceptions import NoScriptError

from common.adapters import TargetAdapter

PROFILES: dict[str, dict[str, int]] = {
    "quick": {"c": 16, "warmup_n": 1000, "n_p1": 4000, "n_p16": 12000, "py_threads": 8, "py_warmup": 20, "py_ops": 80, "rounds": 1},
    "dev": {"c": 50, "warmup_n": 4000, "n_p1": 20000, "n_p16": 50000, "py_threads": 16, "py_warmup": 40, "py_ops": 160, "rounds": 1},
    "full": {"c": 50, "warmup_n": 8000, "n_p1": 50000, "n_p16": 100000, "py_threads": 16, "py_warmup": 80, "py_ops": 400, "rounds": 3},
}


@dataclass
class BenchResult:
    """单条基准实测指标."""

    suite: str
    key: str
    label: str
    target: str
    qps: float | None
    p50_ms: float | None
    p99_ms: float | None
    p999_ms: float | None
    rss_mb: float | None
    driver: str
    note: str = ""


def _percentile(sorted_vals: list[float], pct: float) -> float:
    if not sorted_vals:
        return 0.0
    idx = min(len(sorted_vals) - 1, int(len(sorted_vals) * pct))
    return sorted_vals[idx]


def _make_client(adapter: TargetAdapter) -> Any:
    if adapter.is_cluster:
        return RedisCluster(
            host=adapter.entry_host,
            port=adapter.entry_port,
            decode_responses=True,
            socket_connect_timeout=3.0,
            socket_timeout=5.0,
        )
    return redis.Redis(
        host=adapter.entry_host,
        port=adapter.entry_port,
        decode_responses=True,
        socket_connect_timeout=3.0,
        socket_timeout=5.0,
    )


def _parse_redis_benchmark_csv(
    stdout: str, pipe: int, target_name: str, rss_mb: float | None
) -> list[BenchResult]:
    out: list[BenchResult] = []
    reader = csv.reader(io.StringIO(stdout))
    for row in reader:
        if not row or row[0] == "test" or len(row) < 2:
            continue
        try:
            rps = float(row[1])
        except ValueError:
            continue
        raw_name = row[0].split()[0].upper()
        key = f"{raw_name.lower()}_p{pipe}"
        label = f"[PG] {raw_name} (P={pipe})"
        p50 = float(row[4]) if len(row) >= 7 else None
        p99 = float(row[6]) if len(row) >= 7 else None
        out.append(
            BenchResult(
                suite="PG",
                key=key,
                label=label,
                target=target_name,
                qps=rps,
                p50_ms=p50,
                p99_ms=p99,
                p999_ms=None,
                rss_mb=rss_mb,
                driver="redis-benchmark",
            )
        )
    return out


def _run_redis_bench_cmd(
    adapter: TargetAdapter, c: int, total: int, pipe: int
) -> str:
    cmd = [
        "redis-benchmark",
        "-h", adapter.entry_host,
        "-p", str(adapter.entry_port),
        "-c", str(c),
        "-n", str(total),
        "-r", "10000",
        "-t", "set,get,hset,zadd",
        "-P", str(pipe),
        "--csv",
    ]
    if adapter.is_cluster:
        cmd.insert(1, "--cluster")
    res = subprocess.run(cmd, capture_output=True, text=True, timeout=180, check=True)
    return res.stdout


def _aggregate_rounds(rounds_data: list[list[BenchResult]]) -> list[BenchResult]:
    """多轮采样时按 `key` 取 `QPS` 中位数对应轮的结果."""
    if len(rounds_data) == 1:
        return rounds_data[0]
    by_key: dict[str, list[BenchResult]] = {}
    order: list[str] = []
    for rnd in rounds_data:
        for item in rnd:
            if item.key not in by_key:
                order.append(item.key)
                by_key[item.key] = []
            by_key[item.key].append(item)
    merged: list[BenchResult] = []
    for key in order:
        items = sorted(by_key[key], key=lambda x: x.qps or 0.0)
        merged.append(items[len(items) // 2])
    return merged


def run_generic_suite(
    adapter: TargetAdapter, prof: dict[str, int], target_name: str
) -> list[BenchResult]:
    """运行 `[PG]` 通用协议吞吐与延迟基准 (优先 `redis-benchmark`, 含预热)."""
    if shutil.which("redis-benchmark"):
        _run_redis_bench_cmd(adapter, prof["c"], prof["warmup_n"], 1)
        rounds_out: list[list[BenchResult]] = []
        for _ in range(prof["rounds"]):
            rnd_items: list[BenchResult] = []
            for pipe, total in ((1, prof["n_p1"]), (16, prof["n_p16"])):
                stdout = _run_redis_bench_cmd(adapter, prof["c"], total, pipe)
                rss = adapter.peak_rss_mb()
                rnd_items.extend(_parse_redis_benchmark_csv(stdout, pipe, target_name, rss))
            rounds_out.append(rnd_items)
        return _aggregate_rounds(rounds_out)
    return _run_python_ops(
        adapter,
        prof,
        target_name,
        "PG",
        [
            ("set_p1", "[PG] SET (P=1)"),
            ("get_p1", "[PG] GET (P=1)"),
            ("hset_p1", "[PG] HSET (P=1)"),
            ("zadd_p1", "[PG] ZADD (P=1)"),
        ],
    )


def run_business_suite(
    adapter: TargetAdapter, prof: dict[str, int], target_name: str
) -> list[BenchResult]:
    """运行 `[PB]` 业务专项基准 (多 Key Lua, ZADD/ZREM, 1.5 MiB 局部读写, JSON/ATOM)."""
    rounds_out: list[list[BenchResult]] = []
    specs = [
        ("evalsha_multi_key", "[PB] 多 Key Lua 状态机 (EVALSHA)"),
        ("zadd_zrem_tail", "[PB] ZADD / ZREM 混合尾延迟"),
        ("chunked_partial_rw_1_5m", "[PB] 1.5 MiB ChunkedString 局部读写"),
        ("json_atom_exec", "[PB] JSON.UPDATE / ATOM.EXEC 文档事务"),
    ]
    for _ in range(prof["rounds"]):
        rounds_out.append(_run_python_ops(adapter, prof, target_name, "PB", specs))
    return _aggregate_rounds(rounds_out)


def _seed_python_bench(
    adapter: TargetAdapter, threads: int
) -> tuple[str, str, bool]:
    cli = _make_client(adapter)
    script = "local v = redis.call('INCR', KEYS[1]); redis.call('HSET', KEYS[2], 'last', tostring(v)); return v"
    sha = cli.script_load(script)
    sparse_off = 1_572_864 - 12
    supports_json = True
    try:
        for tid in range(threads):
            tag = f"{{bench_{tid}}}"
            cli.set(f"{tag}:get", "val")
            cli.hset(f"{tag}:h", "f", "v")
            cli.zadd(f"{tag}:z", {"m0": 1.0})
            cli.setrange(f"{tag}:blob15m", sparse_off, b"123456789012")
            try:
                cli.execute_command("JSON.SET", f"{tag}:doc1", "$", json.dumps([{"Version": 1, "Val": 1}]), "0")
                cli.execute_command("JSON.SET", f"{tag}:doc2", "$", json.dumps([{"Version": 1, "Val": 2}]), "0")
            except redis.ResponseError:
                supports_json = False
    finally:
        cli.close()
    return script, sha, supports_json


def _exec_single_op(
    cli: Any, op_key: str, tag: str, script: str, sha: str, step: int
) -> None:
    sparse_off = 1_572_864 - 12
    if op_key == "set_p1":
        cli.set(f"{tag}:set", f"v{step}")
    elif op_key == "get_p1":
        cli.get(f"{tag}:get")
    elif op_key == "hset_p1":
        cli.hset(f"{tag}:h", f"f{step % 32}", f"v{step}")
    elif op_key == "zadd_p1":
        cli.zadd(f"{tag}:z", {f"m{step % 64}": float(step)})
    elif op_key == "evalsha_multi_key":
        try:
            cli.evalsha(sha, 2, f"{tag}:lua_c", f"{tag}:lua_h")
        except NoScriptError:
            cli.eval(script, 2, f"{tag}:lua_c", f"{tag}:lua_h")
    elif op_key == "zadd_zrem_tail":
        member = f"m{step % 128}"
        if step % 2 == 0:
            cli.zadd(f"{tag}:ztail", {member: float(step)})
        else:
            cli.zrem(f"{tag}:ztail", member)
    elif op_key == "chunked_partial_rw_1_5m":
        if step % 2 == 0:
            cli.getrange(f"{tag}:blob15m", sparse_off, sparse_off + 11)
        else:
            cli.setrange(f"{tag}:blob15m", 4096, f"{step % 10:04d}")
    elif op_key == "json_atom_exec":
        batch = json.dumps([
            ["JSON.NUMINCRBY", f"{tag}:doc1", "$[*].Val", "1"],
            ["JSON.NUMINCRBY", f"{tag}:doc2", "$[*].Val", "1"],
        ])
        if isinstance(cli, RedisCluster):
            cli.execute_command(
                "ATOM.EXEC", batch, target_nodes=cli.get_node_from_key(f"{tag}:doc1")
            )
        else:
            cli.execute_command("ATOM.EXEC", batch)


def _run_python_ops(
    adapter: TargetAdapter,
    prof: dict[str, int],
    target_name: str,
    suite: str,
    specs: list[tuple[str, str]],
) -> list[BenchResult]:
    threads = prof["py_threads"]
    warmup = prof["py_warmup"]
    ops_per_t = prof["py_ops"]
    sha, supports_json = None, True
    script, sha, supports_json = _seed_python_bench(adapter, threads)
    results: list[BenchResult] = []

    for op_key, label in specs:
        if op_key == "json_atom_exec" and not supports_json:
            results.append(
                BenchResult(
                    suite=suite,
                    key=op_key,
                    label=label,
                    target=target_name,
                    qps=None,
                    p50_ms=None,
                    p99_ms=None,
                    p999_ms=None,
                    rss_mb=adapter.peak_rss_mb(),
                    driver="python-client",
                    note="目标不支持 JSON.*/ATOM.EXEC (已跳过)",
                )
            )
            continue

        lat_ms: list[float] = []
        lock = threading.Lock()

        def worker(tid: int) -> None:
            cli = _make_client(adapter)
            tag = f"{{bench_{tid}}}"
            local: list[float] = []
            try:
                for w in range(warmup):
                    _exec_single_op(cli, op_key, tag, script, sha, w)
                for i in range(ops_per_t):
                    t0 = time.perf_counter()
                    _exec_single_op(cli, op_key, tag, script, sha, i)
                    local.append((time.perf_counter() - t0) * 1000.0)
            finally:
                cli.close()
            with lock:
                lat_ms.extend(local)

        t_start = time.perf_counter()
        with ThreadPoolExecutor(max_workers=threads) as pool:
            list(pool.map(worker, range(threads)))
        elapsed = max(time.perf_counter() - t_start, 1e-6)
        lat_ms.sort()
        results.append(
            BenchResult(
                suite=suite,
                key=op_key,
                label=label,
                target=target_name,
                qps=(threads * ops_per_t) / elapsed,
                p50_ms=statistics.median(lat_ms) if lat_ms else 0.0,
                p99_ms=_percentile(lat_ms, 0.99),
                p999_ms=_percentile(lat_ms, 0.999),
                rss_mb=adapter.peak_rss_mb(),
                driver="python-client",
            )
        )
    return results
