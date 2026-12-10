"""LoadDriver Seam 与自研多进程非阻塞 PythonAsyncDriver 实现."""

from __future__ import annotations

import multiprocessing
import os
import random
import selectors
import socket
import time
from dataclasses import dataclass, field
from typing import Any, Protocol

from benchmark.histogram import LogHistogram
from benchmark.resp import RespParser, encode_command, encode_pipeline


@dataclass(frozen=True)
class DriverTarget:
    endpoints: list[tuple[str, int]]
    is_cluster: bool = False
    password: str | None = None


@dataclass(frozen=True)
class LoadSpec:
    cmd_template: tuple[str, ...]
    clients: int = 16
    workers: int = 2
    pipeline: int = 1
    duration_s: float = 0.0
    requests: int = 0
    keyspace: int = 10_000
    hot_pct: float = 0.0
    mixed_read_template: tuple[str, ...] | None = None
    read_pct: int = 0
    cluster_tags: tuple[str, ...] = ()
    seed: int = 2026


@dataclass
class DriverResult:
    ops: int
    errors: int
    duration_s: float
    qps: float
    avg_us: float
    p50_us: float
    p95_us: float
    p99_us: float
    p999_us: float
    max_us: float
    loadgen_cpu_pct: float
    loadgen_saturated: bool
    histogram: LogHistogram = field(default_factory=LogHistogram)


class LoadDriver(Protocol):
    def run(self, target: DriverTarget, spec: LoadSpec) -> DriverResult: ...


def _render_cmd(
    template: tuple[str, ...],
    rng: random.Random,
    keyspace: int,
    hot_pct: float,
    tag: str,
) -> tuple[object, ...]:
    if hot_pct > 0.0 and rng.random() < hot_pct:
        hot_span = max(1, int(keyspace * 0.01))
        idx = rng.randrange(hot_span)
    else:
        idx = rng.randrange(max(1, keyspace))
    id_str = f"{idx:08d}"
    out: list[object] = []
    for tok in template:
        val = tok.replace("{id}", id_str)
        if "{tag}" in val:
            val = val.replace("{tag}", tag)
        out.append(val)
    return tuple(out)


class _ConnSlot:
    def __init__(self, host: str, port: int, tag: str, password: str | None) -> None:
        self.sock = socket.create_connection((host, port), timeout=5.0)
        self.sock.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
        if password:
            self.sock.sendall(encode_command("AUTH", password))
            p = RespParser()
            while (r := p.pop_reply()) is None:
                chunk = self.sock.recv(4096)
                if not chunk:
                    raise EOFError("AUTH closed")
                p.feed(chunk)
            if r[0] == "-":
                raise RuntimeError(f"AUTH failed: {r[1]}")
        self.sock.setblocking(False)
        self.tag = tag
        self.parser = RespParser()
        self.outbuf = bytearray()
        self.in_flight_ts: list[int] = []
        self.pending_count = 0

    def close(self) -> None:
        try:
            self.sock.close()
        except OSError:
            pass


def _worker_main(args: tuple[DriverTarget, LoadSpec, int, int, int]) -> dict[str, Any]:
    target, spec, wid, conns_cnt, req_limit = args
    rng = random.Random(spec.seed + wid * 7919)
    sel = selectors.DefaultSelector()
    slots: list[_ConnSlot] = []
    tags = spec.cluster_tags or ("{bench}",)

    for i in range(conns_cnt):
        ep = target.endpoints[(wid * conns_cnt + i) % len(target.endpoints)]
        tag = tags[(wid * conns_cnt + i) % len(tags)]
        slot = _ConnSlot(ep[0], ep[1], tag, target.password)
        sel.register(slot.sock, selectors.EVENT_READ | selectors.EVENT_WRITE, slot)
        slots.append(slot)

    hist = LogHistogram()
    ops = 0
    errors = 0
    issued = 0
    t_start = time.perf_counter()
    deadline = (t_start + spec.duration_s) if spec.duration_s > 0 else None

    def _enqueue(slot: _ConnSlot) -> None:
        nonlocal issued
        cmds: list[tuple[object, ...]] = []
        for _ in range(spec.pipeline):
            if req_limit > 0 and issued >= req_limit:
                break
            tpl = (
                spec.mixed_read_template
                if spec.mixed_read_template and rng.randrange(100) < spec.read_pct
                else spec.cmd_template
            )
            cmds.append(_render_cmd(tpl, rng, spec.keyspace, spec.hot_pct, slot.tag))
            issued += 1
        if cmds:
            slot.outbuf.extend(encode_pipeline(cmds))
            slot.pending_count += len(cmds)
            slot.in_flight_ts.append(time.perf_counter_ns())

    for slot in slots:
        _enqueue(slot)

    try:
        while True:
            now = time.perf_counter()
            if deadline is not None and now >= deadline:
                break
            if req_limit > 0 and ops >= req_limit:
                break
            events = sel.select(timeout=0.05)
            for key, mask in events:
                slot = key.data
                if (mask & selectors.EVENT_WRITE) and slot.outbuf:
                    try:
                        sent = slot.sock.send(slot.outbuf)
                        del slot.outbuf[:sent]
                    except BlockingIOError:
                        pass
                if mask & selectors.EVENT_READ:
                    try:
                        chunk = slot.sock.recv(65536)
                    except BlockingIOError:
                        chunk = b""
                    if not chunk:
                        raise EOFError("connection closed")
                    slot.parser.feed(chunk)
                    while (reply := slot.parser.pop_reply()) is not None:
                        ops += 1
                        if reply[0] == "-":
                            errors += 1
                        slot.pending_count -= 1
                        if slot.pending_count <= 0 and slot.in_flight_ts:
                            t0 = slot.in_flight_ts.pop(0)
                            hist.record_us((time.perf_counter_ns() - t0) // 1000)
                if (
                    slot.pending_count == 0
                    and not slot.outbuf
                    and (deadline is None or time.perf_counter() < deadline)
                    and (req_limit == 0 or issued < req_limit)
                ):
                    _enqueue(slot)
                want_events = selectors.EVENT_READ | (selectors.EVENT_WRITE if slot.outbuf else 0)
                if key.events != want_events:
                    sel.modify(slot.sock, want_events, slot)
    finally:
        sel.close()
        for slot in slots:
            slot.close()

    elapsed = max(1e-6, time.perf_counter() - t_start)
    return {
        "ops": ops,
        "errors": errors,
        "elapsed": elapsed,
        "buckets": hist.buckets,
        "count": hist.count,
        "sum_us": hist.sum_us,
        "max_us": hist.max_us,
    }


def _read_cpu_times_total() -> float:
    t = os.times()
    return t.user + t.system + t.children_user + t.children_system


class PythonAsyncDriver:
    """多进程 + selectors 非阻塞 raw RESP2 发压驱动."""

    def run(self, target: DriverTarget, spec: LoadSpec) -> DriverResult:
        workers = max(1, min(spec.workers, spec.clients))
        base_conns = spec.clients // workers
        rem_conns = spec.clients % workers
        base_reqs = spec.requests // workers if spec.requests > 0 else 0
        rem_reqs = spec.requests % workers if spec.requests > 0 else 0

        tasks = [
            (
                target,
                spec,
                wid,
                base_conns + (1 if wid < rem_conns else 0),
                (base_reqs + (1 if wid < rem_reqs else 0)) if spec.requests > 0 else 0,
            )
            for wid in range(workers)
        ]

        cpu0 = _read_cpu_times_total()
        t0 = time.perf_counter()
        if workers == 1:
            worker_results = [_worker_main(tasks[0])]
        else:
            ctx = multiprocessing.get_context("spawn")
            with ctx.Pool(processes=workers) as pool:
                worker_results = pool.map(_worker_main, tasks)
        wall = max(1e-6, time.perf_counter() - t0)
        cpu_delta = max(0.0, _read_cpu_times_total() - cpu0)
        host_cores = max(1, os.cpu_count() or 1)
        loadgen_cpu_pct = min(100.0, (cpu_delta / (wall * host_cores)) * 100.0)

        hists = [
            LogHistogram(r["buckets"], r["count"], r["sum_us"], r["max_us"])
            for r in worker_results
        ]
        merged = LogHistogram.merge(hists)
        total_ops = sum(r["ops"] for r in worker_results)
        total_errors = sum(r["errors"] for r in worker_results)
        qps = total_ops / wall

        return DriverResult(
            ops=total_ops,
            errors=total_errors,
            duration_s=wall,
            qps=qps,
            avg_us=merged.avg_us(),
            p50_us=merged.percentile(0.50),
            p95_us=merged.percentile(0.95),
            p99_us=merged.percentile(0.99),
            p999_us=merged.percentile(0.999),
            max_us=float(merged.max_us),
            loadgen_cpu_pct=round(loadgen_cpu_pct, 1),
            loadgen_saturated=loadgen_cpu_pct >= 80.0,
            histogram=merged,
        )
