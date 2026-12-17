"""AiKv 六阶段可插拔性能测试流水线."""

from __future__ import annotations

import binascii
import os
import platform
import time
from collections.abc import Callable
from typing import Any

from benchmark.driver import DriverResult, DriverTarget, LoadDriver, LoadSpec
from benchmark.observability import compute_metrics_delta, fetch_metrics, parse_info_text
from benchmark.workloads import BenchmarkScenario, resp_exec, rewrite_cmd_for_cluster, seed_for_scenario


def is_steady_converged(samples: list[float], window: int = 3, threshold: float = 0.05) -> bool:
    """判定最近 `window` 个子窗 QPS 相对极差是否收敛到 `threshold` 以内."""
    if len(samples) < window:
        return False
    tail = samples[-window:]
    mean = sum(tail) / len(tail)
    if mean <= 0.0:
        return False
    return (max(tail) - min(tail)) / mean <= threshold


def _crc16_slot(tag: str) -> int:
    return binascii.crc_hqx(tag.encode("ascii"), 0) % 16384


def _build_cluster_routes_from_slots(
    slots_r: tuple[str, Any],
    fallback_host: str,
) -> tuple[list[tuple[str, int]], tuple[str, ...]]:
    """按 CLUSTER SLOTS 的每个独立槽段生成配对 `(endpoint, tag)`, 覆盖全部 DataGroup 并按节点轮询交错."""
    by_ep: dict[tuple[str, int], list[tuple[int, int]]] = {}
    if slots_r[0] == "*" and isinstance(slots_r[1], list):
        for entry in slots_r[1]:
            if entry[0] != "*" or len(entry[1]) < 3:
                continue
            lo, hi = int(entry[1][0][1]), int(entry[1][1][1])
            node_items = entry[1][2][1]
            m_host = node_items[0][1].decode() if isinstance(node_items[0][1], bytes) else fallback_host
            m_port = int(node_items[1][1])
            if m_host in ("", "0.0.0.0"):
                m_host = fallback_host
            by_ep.setdefault((m_host, m_port), []).append((lo, hi))

    if not by_ep:
        return [], ()

    masters = [(ep, sorted(ranges)) for ep, ranges in sorted(by_ep.items(), key=lambda x: (x[0][1], x[0][0]))]
    max_ranges = max(len(ranges) for _, ranges in masters)
    interleaved: list[tuple[tuple[str, int], tuple[int, int]]] = []
    for idx in range(max_ranges):
        for ep, ranges in masters:
            if idx < len(ranges):
                interleaved.append((ep, ranges[idx]))

    endpoints: list[tuple[str, int]] = []
    tags: list[str] = []
    cursor = 0
    for ep, (lo, hi) in interleaved:
        for _ in range(200_000):
            cand = f"b{cursor}"
            cursor += 1
            slot = _crc16_slot(cand)
            if lo <= slot <= hi:
                endpoints.append(ep)
                tags.append(f"{{{cand}}}")
                break
    return endpoints, tuple(tags)


def probe_target(host: str, port: int, password: str | None) -> tuple[DriverTarget, tuple[str, ...], set[str], str]:
    """Preflight: PING, CLUSTER SLOTS 拓扑探测与扩展命令能力探针."""
    ping = resp_exec(host, port, [("PING",)], password)[0]
    if ping[0] == "-":
        raise RuntimeError(f"PING failed on {host}:{port}: {ping[1]}")

    caps = {"GET", "SET", "HSET", "HGET", "ZADD", "ZRANGEBYSCORE", "DEL", "EVALSHA"}
    for cmd in ("JSON.SET", "JSON.GET", "ATOM.EXEC"):
        reply = resp_exec(host, port, [("COMMAND", "INFO", cmd)], password)[0]
        if reply[0] == "*" and reply[1] and reply[1][0][0] == "*":
            caps.add(cmd)

    info_r = resp_exec(host, port, [("INFO", "server")], password)[0]
    info_s = info_r[1].decode("utf-8", errors="replace") if info_r[0] == "$" and isinstance(info_r[1], bytes) else ""
    engine_guess = "aikv" if "aikv" in info_s.lower() else ("kvrocks" if "kvrocks" in info_s.lower() else "redis")

    cluster_r = resp_exec(host, port, [("CLUSTER", "INFO")], password)[0]
    is_cluster = cluster_r[0] == "$" and isinstance(cluster_r[1], bytes) and b"cluster_state:ok" in cluster_r[1]
    if not is_cluster:
        return DriverTarget(endpoints=[(host, port)], is_cluster=False, password=password), (), caps, engine_guess

    slots_r = resp_exec(host, port, [("CLUSTER", "SLOTS")], password)[0]
    eps, tags = _build_cluster_routes_from_slots(slots_r, host)
    if not eps:
        return DriverTarget(endpoints=[(host, port)], is_cluster=True, password=password), ("{b0}",), caps, engine_guess
    return DriverTarget(endpoints=eps, is_cluster=True, password=password), tags, caps, engine_guess


def default_cleanup(target: DriverTarget, mode: str, prefix: str) -> None:
    """安全清理测试数据 (`prefix` 仅删本轮前缀, `flush` 清全库, `none` 保留)."""
    if mode == "none":
        return
    for host, port in dict.fromkeys(target.endpoints):
        if mode == "flush":
            resp_exec(host, port, [("FLUSHDB",)], target.password)
            continue
        cursor = "0"
        pattern = f"*{prefix}:*" if target.is_cluster else f"{prefix}:*"
        while True:
            reply = resp_exec(host, port, [("SCAN", cursor, "MATCH", pattern, "COUNT", "500")], target.password)[0]
            if reply[0] != "*" or not isinstance(reply[1], list) or len(reply[1]) < 2:
                break
            next_cur = reply[1][0][1].decode() if isinstance(reply[1][0][1], bytes) else "0"
            keys_raw = reply[1][1][1] or []
            keys = [k[1] for k in keys_raw if k[0] == "$" and k[1] is not None]
            for i in range(0, len(keys), 256):
                resp_exec(host, port, [("DEL", *keys[i : i + 256])], target.password)
            if next_cur == "0":
                break
            cursor = next_cur


def _substitute_template(tpl: tuple[str, ...], prefix: str, lua_sha: str, heavy_sha: str) -> tuple[str, ...]:
    return tuple(
        tok.replace("{prefix}", prefix).replace("{lua_sha}", lua_sha).replace("{heavy_lua_sha}", heavy_sha)
        for tok in tpl
    )


class BenchmarkPipeline:
    def __init__(
        self,
        *,
        driver: LoadDriver,
        target: DriverTarget,
        supported_capabilities: set[str],
        cluster_tags: tuple[str, ...] = (),
        metrics_url: str | None = None,
        cleanup_fn: Callable[[str, str], None] | None = None,
    ) -> None:
        self._driver = driver
        self._target = target
        self._caps = supported_capabilities
        self._tags = cluster_tags
        self._metrics_url = metrics_url
        self._cleanup_fn = cleanup_fn or (lambda m, p: default_cleanup(target, m, p))

    def _build_load_spec(
        self,
        sc: BenchmarkScenario,
        *,
        prefix: str,
        lua_sha: str,
        heavy_sha: str,
        duration_override: float | None = None,
        requests_override: int | None = None,
    ) -> LoadSpec:
        tpl = rewrite_cmd_for_cluster(sc.cmd_template) if self._target.is_cluster else sc.cmd_template
        tpl = _substitute_template(tpl, prefix, lua_sha, heavy_sha)
        mixed = None
        if sc.mixed_read_template:
            mt = rewrite_cmd_for_cluster(sc.mixed_read_template) if self._target.is_cluster else sc.mixed_read_template
            mixed = _substitute_template(mt, prefix, lua_sha, heavy_sha)
        return LoadSpec(
            cmd_template=tpl,
            clients=sc.clients,
            workers=sc.workers,
            pipeline=sc.pipeline,
            duration_s=duration_override if duration_override is not None else sc.duration_s,
            requests=requests_override if requests_override is not None else sc.requests,
            keyspace=sc.keyspace,
            mixed_read_template=mixed,
            read_pct=sc.read_pct,
            cluster_tags=self._tags,
        )

    def _run_warmup(self, sc: BenchmarkScenario, prefix: str, lua_sha: str, heavy_sha: str, skip: bool) -> dict[str, Any]:
        if skip or sc.warmup_mode == "none":
            return {"mode": "none", "windows": 0, "converged": True}
        warm_spec = self._build_load_spec(
            sc, prefix=prefix, lua_sha=lua_sha, heavy_sha=heavy_sha,
            duration_override=sc.warmup_window_s, requests_override=0,
        )
        if sc.warmup_mode == "fixed":
            self._driver.run(self._target, warm_spec)
            return {"mode": "fixed", "windows": 1, "converged": True}

        max_win = max(3, int(sc.max_warmup_s // max(0.5, sc.warmup_window_s)))
        qps_samples: list[float] = []
        for _ in range(max_win):
            r = self._driver.run(self._target, warm_spec)
            qps_samples.append(r.qps)
            if is_steady_converged(qps_samples):
                return {"mode": "steady", "windows": len(qps_samples), "converged": True}
        return {"mode": "steady", "windows": len(qps_samples), "converged": False}

    def run(
        self,
        scenarios: list[BenchmarkScenario],
        *,
        prefix: str,
        skip_seed: bool = False,
        skip_warmup: bool = False,
        cleanup: str = "prefix",
    ) -> dict[str, Any]:
        t_start_ms = int(time.time() * 1000)
        prom_before = fetch_metrics(self._metrics_url)
        rows: list[dict[str, Any]] = []
        seeded_modes: set[str] = set()
        lua_sha = heavy_sha = ""
        try:
            for sc in scenarios:
                missing_caps = [c for c in sc.requires_capabilities if c not in self._caps]
                if missing_caps:
                    rows.append({
                        "id": sc.id,
                        "display_name": sc.display_name,
                        "status": "skipped",
                        "reason": f"unsupported: {','.join(missing_caps)}",
                    })
                    continue

                if not skip_seed and (not lua_sha or (sc.seed_mode and sc.seed_mode not in seeded_modes)):
                    lua_sha, heavy_sha = seed_for_scenario(
                        self._target.endpoints, self._tags, prefix, sc.seed_mode, sc.keyspace, self._target.password
                    )
                    if sc.seed_mode:
                        seeded_modes.add(sc.seed_mode)

                if sc.prep_cmds:
                    if self._target.is_cluster and self._tags:
                        pairs = list(zip(self._target.endpoints, self._tags))
                    else:
                        pairs = [(ep, "") for ep in dict.fromkeys(self._target.endpoints)]
                    for (host, port), tag in pairs:
                        p = f"{tag}:{prefix}" if tag else prefix
                        cmds = [tuple(tok.replace("{prefix}", p) for tok in c) for c in sc.prep_cmds]
                        resp_exec(host, port, cmds, self._target.password)

                warm_info = self._run_warmup(sc, prefix, lua_sha, heavy_sha, skip_warmup)
                spec = self._build_load_spec(sc, prefix=prefix, lua_sha=lua_sha, heavy_sha=heavy_sha)
                res: DriverResult = self._driver.run(self._target, spec)
                rows.append({
                    "id": sc.id,
                    "display_name": sc.display_name,
                    "status": "ok",
                    "ops": res.ops,
                    "errors": res.errors,
                    "duration_s": round(res.duration_s, 3),
                    "qps": round(res.qps, 1),
                    "avg_us": round(res.avg_us, 1),
                    "p50_us": round(res.p50_us, 1),
                    "p95_us": round(res.p95_us, 1),
                    "p99_us": round(res.p99_us, 1),
                    "p999_us": round(res.p999_us, 1),
                    "max_us": round(res.max_us, 1),
                    "loadgen_cpu_pct": res.loadgen_cpu_pct,
                    "loadgen_saturated": res.loadgen_saturated,
                    "warmup": warm_info,
                })
        finally:
            self._cleanup_fn(cleanup, prefix)

        t_end_ms = int(time.time() * 1000)
        prom_after = fetch_metrics(self._metrics_url)
        obs: dict[str, Any] = {}
        if prom_before is not None and prom_after is not None:
            obs["metrics_delta"] = compute_metrics_delta(prom_before, prom_after)
        else:
            try:
                ep = self._target.endpoints[0]
                ir = resp_exec(ep[0], ep[1], [("INFO",)], self._target.password)[0]
                if ir[0] == "$" and isinstance(ir[1], bytes):
                    obs["info_summary"] = parse_info_text(ir[1].decode("utf-8", errors="replace"))
            except Exception:
                pass

        return {
            "environment": {
                "os": f"{platform.system()} {platform.release()}",
                "arch": platform.machine(),
                "cpu_count": os.cpu_count() or 1,
                "cluster": self._target.is_cluster,
                "endpoints": [f"{h}:{p}" for h, p in self._target.endpoints],
            },
            "window_ms": {"from": t_start_ms, "to": t_end_ms},
            "observability": obs,
            "scenarios": rows,
        }
