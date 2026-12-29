"""黑盒目标适配器 `seam` (`TargetAdapter`): 外部在线端点 (`ExternalEndpoint`) 与受管进程 (`ManagedCluster`)."""

from __future__ import annotations

import os
import shutil
import subprocess
import tempfile
import time
from dataclasses import dataclass
from pathlib import Path
from typing import Any, Protocol

import redis
from redis.cluster import RedisCluster

from common.config import BlackboxConfig, alloc_free_port, resolve_aikv_binary


class TargetAdapter(Protocol):
    """黑盒目标适配器 `seam` 协议."""

    @property
    def mode_label(self) -> str: ...

    @property
    def entry_host(self) -> str: ...

    @property
    def entry_port(self) -> int: ...

    @property
    def is_cluster(self) -> bool: ...

    def start(self) -> None: ...

    def close(self) -> None: ...

    def master_endpoints(self) -> list[tuple[str, int]]: ...

    def slot_range(self) -> tuple[int, int]: ...

    def assert_nodes_healthy(self, excluded: set[int] | None = None) -> None: ...

    def dump_diagnostics(self, tail_lines: int = 80) -> str: ...

    def peak_rss_mb(self) -> float | None: ...


def _read_proc_rss_mb(pid: int) -> float | None:
    """读取 Linux `/proc/<pid>/status` 中 `VmHWM` 或 `VmRSS` (单位 MiB)."""
    status_path = Path(f"/proc/{pid}/status")
    if not status_path.is_file():
        return None
    try:
        text = status_path.read_text(encoding="utf-8", errors="replace")
    except OSError:
        return None
    fallback_kb: float | None = None
    for line in text.splitlines():
        if line.startswith("VmHWM:"):
            parts = line.split()
            if len(parts) >= 2 and parts[1].isdigit():
                return int(parts[1]) / 1024.0
        elif line.startswith("VmRSS:"):
            parts = line.split()
            if len(parts) >= 2 and parts[1].isdigit():
                fallback_kb = float(int(parts[1]))
    return fallback_kb / 1024.0 if fallback_kb is not None else None


class ExternalEndpoint:
    """外部已运行端点适配器 (承接在线黑盒与外部基准对照)."""

    def __init__(
        self,
        cfg: BlackboxConfig | None = None,
        *,
        host: str | None = None,
        port: int | None = None,
        label: str | None = None,
    ) -> None:
        base = cfg or BlackboxConfig()
        self._cfg = BlackboxConfig(
            host=host or base.host,
            port=port if port is not None else base.port,
            password=base.password,
            username=base.username,
            db=base.db,
            connect_timeout=base.connect_timeout,
            socket_timeout=base.socket_timeout,
            bitfield_mode=base.bitfield_mode,
            prefix=base.prefix,
            cleanup=base.cleanup,
        )
        self._label = label
        self._is_cluster = False
        self._primary_host = self._cfg.host
        self._primary_port = self._cfg.port
        self._slot_range = (0, 16383)
        self._masters: list[tuple[str, int]] = [(self._cfg.host, self._cfg.port)]
        self._started = False

    def __enter__(self) -> ExternalEndpoint:
        self.start()
        return self

    def __exit__(self, *_: object) -> None:
        self.close()

    @property
    def mode_label(self) -> str:
        if self._label:
            return self._label
        return "cluster" if self._is_cluster else "standalone"

    @property
    def entry_host(self) -> str:
        return self._primary_host

    @property
    def entry_port(self) -> int:
        return self._primary_port

    @property
    def is_cluster(self) -> bool:
        return self._is_cluster

    def start(self) -> None:
        """单次探测 `PING` / `CLUSTER INFO` / `CLUSTER SLOTS` 并缓存主节点拓扑."""
        probe = redis.Redis(
            host=self._cfg.host,
            port=self._cfg.port,
            password=self._cfg.password,
            username=self._cfg.username,
            db=0,
            decode_responses=True,
            socket_connect_timeout=self._cfg.connect_timeout,
            socket_timeout=self._cfg.socket_timeout,
        )
        try:
            if not probe.ping():
                raise RuntimeError(f"目标 {self._cfg.host}:{self._cfg.port} 未响应 PING")
            self._probe_cluster_state(probe)
            self._started = True
        finally:
            probe.close()

    def _probe_cluster_state(self, probe: redis.Redis[Any]) -> None:
        try:
            info = str(probe.execute_command("CLUSTER", "INFO"))
        except redis.ResponseError:
            self._is_cluster = False
            self._masters = [(self._cfg.host, self._cfg.port)]
            return
        if "cluster_state:ok" not in info:
            self._is_cluster = False
            self._masters = [(self._cfg.host, self._cfg.port)]
            return
        if "cluster_slots_assigned:16384" not in info:
            raise RuntimeError(f"集群 {self._cfg.host}:{self._cfg.port} 槽位未全部分配 (非 16384)")
        slots = probe.execute_command("CLUSTER", "SLOTS")
        if not slots:
            raise RuntimeError(f"集群 {self._cfg.host}:{self._cfg.port} CLUSTER SLOTS 为空")
        start, end, master = int(slots[0][0]), int(slots[0][1]), slots[0][2]
        m_host = str(master[0]) if master[0] else self._cfg.host
        m_port = int(master[1])
        seen: list[tuple[str, int]] = []
        for entry in slots:
            node = entry[2]
            ep = (str(node[0]) if node[0] else self._cfg.host, int(node[1]))
            if ep not in seen:
                seen.append(ep)
        self._is_cluster = True
        self._primary_host = m_host
        self._primary_port = m_port
        self._slot_range = (start, end)
        self._masters = seen or [(m_host, m_port)]

    def close(self) -> None:
        self._started = False

    def master_endpoints(self) -> list[tuple[str, int]]:
        return list(self._masters)

    def slot_range(self) -> tuple[int, int]:
        return self._slot_range

    def assert_nodes_healthy(self, excluded: set[int] | None = None) -> None:
        _ = excluded
        for host, port in self._masters:
            conn = redis.Redis(
                host=host,
                port=port,
                password=self._cfg.password,
                username=self._cfg.username,
                decode_responses=True,
                socket_connect_timeout=self._cfg.connect_timeout,
                socket_timeout=self._cfg.socket_timeout,
            )
            try:
                assert conn.ping() is True, f"外部端点 {host}:{port} PING 失败"
            finally:
                conn.close()

    def dump_diagnostics(self, tail_lines: int = 80) -> str:
        _ = tail_lines
        return f"ExternalEndpoint({self._primary_host}:{self._primary_port}, masters={self._masters})"

    def peak_rss_mb(self) -> float | None:
        return None


@dataclass
class NodeSpec:
    """单节点外部进程规格."""

    node_id: int
    client_port: int
    raft_port: int
    bootstrap: bool
    cfg_path: Path
    log_path: Path


class ManagedCluster:
    """独占临时目录与动态端口的外部 `aikv` 单机/集群生命周期适配器."""

    def __init__(
        self,
        *,
        mode: str = "cluster",
        node_count: int = 3,
        data_group_count: int = 16,
        auto_balance_leaders: bool = True,
        sync_wal: bool = False,
        disable_data_wal: bool = False,
        snapshot_logs_threshold: int | None = None,
        rust_log: str = "warn,openraft=warn",
        binary: Path | None = None,
    ) -> None:
        if mode not in {"standalone", "cluster"}:
            raise ValueError(f"unsupported mode: {mode}")
        if snapshot_logs_threshold is not None and snapshot_logs_threshold <= 0:
            raise ValueError("snapshot_logs_threshold must be positive")
        self.mode = mode
        self.node_count = 1 if mode == "standalone" else node_count
        self.data_group_count = data_group_count
        self.auto_balance_leaders = auto_balance_leaders
        self.sync_wal = sync_wal
        self.disable_data_wal = disable_data_wal
        self.snapshot_logs_threshold = snapshot_logs_threshold
        self.rust_log = rust_log
        self.binary = resolve_aikv_binary(binary)
        self.base_dir = Path(tempfile.mkdtemp(prefix="aikv_bb_"))
        self.specs: dict[int, NodeSpec] = {}
        self.procs: dict[int, subprocess.Popen[bytes]] = {}
        self._log_files: dict[int, Any] = {}
        self._peak_rss_cache: float | None = None
        self._primary_port: int | None = None
        self._slot_range: tuple[int, int] = (0, 16383)

    def __enter__(self) -> ManagedCluster:
        self.start()
        return self

    def __exit__(self, *_: object) -> None:
        self.close()

    @property
    def mode_label(self) -> str:
        return self.mode

    @property
    def entry_host(self) -> str:
        return "127.0.0.1"

    @property
    def entry_port(self) -> int:
        return self._primary_port if self._primary_port is not None else self.specs[1].client_port

    @property
    def is_cluster(self) -> bool:
        return self.mode == "cluster"

    def start(self) -> None:
        """生成配置, 拉起全部节点并等待就绪."""
        peers = [
            (nid, alloc_free_port(), alloc_free_port())
            for nid in range(1, self.node_count + 1)
        ]
        for nid, cport, rport in peers:
            cfg = self._write_toml(nid, cport, rport, nid == 1, peers)
            log = self.base_dir / f"node_{nid}.log"
            self.specs[nid] = NodeSpec(nid, cport, rport, nid == 1, cfg, log)
            self._spawn_node(nid)
        self._wait_ready()
        if self.mode == "cluster":
            self._probe_primary_slot()

    def _probe_primary_slot(self) -> None:
        c = self.client(1)
        try:
            slots = c.execute_command("CLUSTER", "SLOTS")
        finally:
            c.close()
        if not slots:
            raise RuntimeError("ManagedCluster CLUSTER SLOTS 为空")
        counts: dict[int, int] = {}
        for entry in slots:
            port = int(entry[2][1])
            counts[port] = counts.get(port, 0) + 1
        min_count = min(counts.values())
        chosen = next(e for e in slots if counts[int(e[2][1])] == min_count)
        self._primary_port = int(chosen[2][1])
        self._slot_range = (int(chosen[0]), int(chosen[1]))

    def _write_toml(
        self,
        nid: int,
        cport: int,
        rport: int,
        bootstrap: bool,
        peers: list[tuple[int, int, int]],
        join: bool = False,
    ) -> Path:
        nd = self.base_dir / f"node_{nid}"
        nd.mkdir(parents=True, exist_ok=True)
        cluster_enabled = self.mode == "cluster"
        peers_toml = (
            ""
            if join or not cluster_enabled
            else "\n".join(
                f'[[cluster.peers]]\nnode_id = {p[0]}\nclient_addr = "127.0.0.1:{p[1]}"\nraft_addr = "127.0.0.1:{p[2]}"'
                for p in peers
            )
        )
        join_line = "join = true\n" if join else ""
        snapshot_line = (
            f"snapshot_logs_threshold = {self.snapshot_logs_threshold}\n"
            if self.snapshot_logs_threshold is not None
            else ""
        )
        backend = os.environ.get("BLACKBOX_CONSENSUS_BACKEND", "").strip()
        if backend:
            raise ValueError("BLACKBOX_CONSENSUS_BACKEND is deprecated after T30 (ReadyLoop is the sole engine)")
        witness = os.environ.get("BLACKBOX_WITNESS_REPLICAS", "").strip()
        witness_line = f"witness_replicas = {witness}\n" if witness else ""
        sync_log = os.environ.get("BLACKBOX_RAFT_SYNC_LOG", "").strip().lower()
        sync_log_line = (
            f"raft_sync_log = {sync_log}\n" if sync_log in {"true", "false"} else ""
        )
        toml_text = (
            f"[server]\n"
            f'bind = "127.0.0.1:{cport}"\n'
            f"storage_worker_threads = 4\n"
            f"script_worker_threads = 2\n\n"
            f"[storage]\n"
            f'data_dir = "{nd / "data"}"\n'
            f'sync_wal = {"true" if self.sync_wal else "false"}\n\n'
            f"[cluster]\n"
            f'enabled = {"true" if cluster_enabled else "false"}\n'
            f"node_id = {nid}\n"
            f"data_group_count = {self.data_group_count}\n"
            f'raft_bind = "127.0.0.1:{rport}"\n'
            f'raft_log_dir = "{nd / "raft"}"\n'
            f'auto_balance_leaders = {"true" if self.auto_balance_leaders else "false"}\n'
            f'bootstrap = {"true" if bootstrap else "false"}\n'
            f'disable_data_wal = {"true" if self.disable_data_wal else "false"}\n'
            f"{witness_line}"
            f"{sync_log_line}"
            f"{snapshot_line}"
            f"{join_line}"
            f"{peers_toml}\n"
        )
        cfg_path = nd / "aikv.toml"
        cfg_path.write_text(toml_text, encoding="utf-8")
        return cfg_path

    def spawn_join_node(self, node_id: int, timeout_s: float = 15.0) -> NodeSpec:
        """以 `join = true` 空配置拉起新扩容节点并等待其 `PING` 就绪."""
        cport, rport = alloc_free_port(), alloc_free_port()
        cfg = self._write_toml(node_id, cport, rport, False, [], join=True)
        log = self.base_dir / f"node_{node_id}.log"
        spec = NodeSpec(node_id, cport, rport, False, cfg, log)
        self.specs[node_id] = spec
        self._spawn_node(node_id)
        self._wait_node_pong(node_id, timeout_s=timeout_s)
        return spec

    def _spawn_node(self, node_id: int) -> None:
        spec = self.specs[node_id]
        env = os.environ.copy()
        env["RUST_LOG"] = self.rust_log
        fh = open(spec.log_path, "ab")
        self._log_files[node_id] = fh
        self.procs[node_id] = subprocess.Popen(
            [str(self.binary), "--config", str(spec.cfg_path)],
            stdout=fh,
            stderr=subprocess.STDOUT,
            env=env,
        )

    def wait_cluster_ready(self, timeout_s: float = 20.0) -> None:
        """等待全部受管节点与集群路由重新就绪."""
        self._wait_ready(timeout_s)

    def wait_cluster_healthy(self, timeout_s: float = 20.0) -> None:
        """等待全部节点存活且集群槽位恢复 ready (不要求 Leader 分布均衡)."""
        deadline = time.monotonic() + timeout_s
        last_err: Exception | None = None
        while time.monotonic() < deadline:
            try:
                all_ok = True
                for nid in sorted(self.specs):
                    if not self.is_alive(nid):
                        all_ok = False
                        break
                    c = self.client(nid)
                    try:
                        if not c.ping():
                            all_ok = False
                            break
                        if self.mode == "cluster":
                            info = str(c.execute_command("CLUSTER", "INFO"))
                            if not (
                                "cluster_state:ok" in info
                                and "cluster_slots_assigned:16384" in info
                                and "cluster_slots_ok:16384" in info
                            ):
                                all_ok = False
                                break
                    finally:
                        c.close()
                if all_ok:
                    return
            except Exception as exc:
                last_err = exc
            time.sleep(0.1)
        extra = f" (last error: {last_err})" if last_err is not None else ""
        raise RuntimeError(
            f"ManagedCluster ({self.mode}) did not become healthy within {timeout_s}s{extra}\n"
            f"{self.dump_diagnostics()}"
        )

    def _wait_ready(self, timeout_s: float = 20.0) -> None:
        deadline = time.monotonic() + timeout_s
        while time.monotonic() < deadline:
            if self._all_nodes_ready():
                return
            time.sleep(0.1)
        raise RuntimeError(
            f"ManagedCluster ({self.mode}) did not become ready within {timeout_s}s\n"
            f"{self.dump_diagnostics()}"
        )

    def _all_nodes_ready(self) -> bool:
        for nid, spec in self.specs.items():
            if self.procs[nid].poll() is not None:
                raise RuntimeError(f"node {nid} exited prematurely\n{self.dump_diagnostics()}")
            try:
                r = redis.Redis(
                    host="127.0.0.1",
                    port=spec.client_port,
                    decode_responses=True,
                    socket_timeout=1.0,
                )
                ok = bool(r.ping())
                if ok and self.mode == "cluster":
                    ok = self._check_cluster_ready(r)
                r.close()
                if not ok:
                    return False
            except Exception:
                return False
        return True

    def _check_cluster_ready(self, conn: redis.Redis[Any]) -> bool:
        info = str(conn.execute_command("CLUSTER", "INFO"))
        slots = conn.execute_command("CLUSTER", "SLOTS")
        if not (
            "cluster_state:ok" in info
            and "cluster_slots_assigned:16384" in info
            and len(slots) >= self.data_group_count
        ):
            return False
        if not self.auto_balance_leaders:
            return True
        counts: dict[int, int] = {}
        for entry in slots:
            port = int(entry[2][1])
            counts[port] = counts.get(port, 0) + 1
        min_nodes = min(self.node_count, self.data_group_count)
        if len(counts) < min_nodes:
            return False
        if len(counts) == self.node_count:
            return max(counts.values()) - min(counts.values()) <= 1
        return max(counts.values()) <= 1

    def master_endpoints(self) -> list[tuple[str, int]]:
        return [("127.0.0.1", spec.client_port) for spec in self.specs.values()]

    def slot_range(self) -> tuple[int, int]:
        return self._slot_range

    def client(self, node_id: int = 1, decode_responses: bool = True) -> redis.Redis[Any]:
        """创建指向指定节点的单节点客户端."""
        return redis.Redis(
            host="127.0.0.1",
            port=self.specs[node_id].client_port,
            decode_responses=decode_responses,
            socket_connect_timeout=2.0,
            socket_timeout=5.0,
        )

    def cluster_client(self, node_id: int = 1, decode_responses: bool = True) -> RedisCluster:
        """创建集群客户端."""
        return RedisCluster(
            host="127.0.0.1",
            port=self.specs[node_id].client_port,
            decode_responses=decode_responses,
            socket_connect_timeout=2.0,
            socket_timeout=5.0,
        )

    def is_alive(self, node_id: int) -> bool:
        return self.procs[node_id].poll() is None

    def exit_code(self, node_id: int) -> int | None:
        return self.procs[node_id].poll()

    def kill_node(self, node_id: int) -> None:
        """发送 `SIGKILL` 强杀指定节点."""
        proc = self.procs[node_id]
        if proc.poll() is None:
            proc.kill()
            proc.wait(timeout=5)

    def restart_node(self, node_id: int, wait_pong: bool = True) -> None:
        """原地重启指定节点并等待 `PING` 恢复."""
        old = self.procs[node_id]
        if old.poll() is None:
            old.terminate()
            old.wait(timeout=5)
        fh = self._log_files.pop(node_id, None)
        if fh is not None:
            fh.close()
        self._spawn_node(node_id)
        if wait_pong:
            self._wait_node_pong(node_id)

    def _wait_node_pong(self, node_id: int, timeout_s: float = 15.0) -> None:
        deadline = time.monotonic() + timeout_s
        while time.monotonic() < deadline:
            if not self.is_alive(node_id):
                raise RuntimeError(
                    f"node {node_id} exited during restart\n{self.dump_diagnostics()}"
                )
            try:
                c = self.client(node_id)
                if c.ping():
                    c.close()
                    return
                c.close()
            except Exception:
                pass
            time.sleep(0.1)
        raise RuntimeError(f"node {node_id} did not respond after restart\n{self.dump_diagnostics()}")

    def find_slot_leader(self, slot: int, via_node_id: int = 1) -> tuple[int, int]:
        """查询目标 `Slot` 当前所属 Leader 的 `(node_id, client_port)`."""
        c = self.client(via_node_id)
        try:
            for entry in c.execute_command("CLUSTER", "SLOTS"):
                if int(entry[0]) <= slot <= int(entry[1]):
                    port = int(entry[2][1])
                    for nid, spec in self.specs.items():
                        if spec.client_port == port:
                            return nid, port
            raise RuntimeError(f"slot {slot} leader not found")
        finally:
            c.close()

    def wait_new_leader(
        self, slot: int, dead_nid: int, timeout_s: float = 15.0
    ) -> tuple[int, int]:
        """等待目标 `Slot` 在其余存活节点上完成选主."""
        deadline = time.monotonic() + timeout_s
        alive_ids = [nid for nid in self.specs if nid != dead_nid]
        while time.monotonic() < deadline:
            for nid in alive_ids:
                try:
                    lid, port = self.find_slot_leader(slot, via_node_id=nid)
                    if lid != dead_nid:
                        return lid, port
                except Exception:
                    pass
            time.sleep(0.1)
        raise AssertionError(
            f"slot {slot} did not elect new leader after node {dead_nid} died\n"
            f"{self.dump_diagnostics()}"
        )

    def wait_readonly_value(
        self, node_id: int, key: str, expected: Any, timeout_s: float = 12.0
    ) -> None:
        """通过 `READONLY` 副本连接等待目标键追平期望值."""
        ro = self.client(node_id)
        try:
            assert ro.execute_command("READONLY") in (True, "OK")
            deadline = time.monotonic() + timeout_s
            while time.monotonic() < deadline:
                try:
                    if ro.get(key) == expected:
                        return
                except Exception:
                    pass
                time.sleep(0.1)
        finally:
            ro.close()
        raise AssertionError(
            f"node {node_id} did not catch up key {key!r}={expected!r} via READONLY\n"
            f"{self.dump_diagnostics()}"
        )

    def assert_nodes_healthy(self, excluded: set[int] | None = None) -> None:
        """纯外部进程健康断言: 校验非排除节点均存活且可响应 `PING`."""
        skip = excluded or set()
        for nid in self.specs:
            if nid in skip:
                continue
            code = self.exit_code(nid)
            assert code is None, (
                f"node {nid} exited unexpectedly (code={code})\n{self.dump_diagnostics()}"
            )
            conn = self.client(nid)
            try:
                assert conn.ping() is True, f"node {nid} failed PING\n{self.dump_diagnostics()}"
            finally:
                conn.close()

    def dump_diagnostics(self, tail_lines: int = 80) -> str:
        """仅在断言失败时输出各节点尾部日志辅助排错."""
        chunks: list[str] = []
        for nid, spec in self.specs.items():
            if spec.log_path.exists():
                lines = spec.log_path.read_text(errors="replace").splitlines()
                tail = "\n".join(lines[-tail_lines:])
                chunks.append(f"=== node_{nid} ({spec.log_path.name}, total={len(lines)}) ===\n{tail}")
        return "\n".join(chunks)

    def peak_rss_mb(self) -> float | None:
        """采样当前全部活跃受管进程的峰值 RSS 总和 (MiB)."""
        total = 0.0
        found = False
        for proc in self.procs.values():
            if proc.poll() is None:
                val = _read_proc_rss_mb(proc.pid)
                if val is not None:
                    total += val
                    found = True
        if found:
            self._peak_rss_cache = max(self._peak_rss_cache or 0.0, total)
        return self._peak_rss_cache

    def stop_all(self) -> None:
        """停止全部受管进程并关闭日志句柄."""
        self.peak_rss_mb()
        for proc in self.procs.values():
            if proc.poll() is None:
                proc.terminate()
                try:
                    proc.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    proc.kill()
                    proc.wait(timeout=3)
        for fh in self._log_files.values():
            try:
                fh.close()
            except Exception:
                pass
        self._log_files.clear()

    def close(self) -> None:
        """停止进程并清理临时目录."""
        self.stop_all()
        shutil.rmtree(self.base_dir, ignore_errors=True)

    def cleanup(self) -> None:
        """`close()` 兼容别名."""
        self.close()
