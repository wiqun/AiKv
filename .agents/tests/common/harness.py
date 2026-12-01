"""独占隔离黑盒进程编排器 (`ManagedCluster`), 仅供外部黑盒测试使用."""

from __future__ import annotations

import os
import shutil
import socket
import subprocess
import tempfile
import time
from dataclasses import dataclass
from pathlib import Path
from typing import Any

import redis
from redis.cluster import RedisCluster


def repo_root() -> Path:
    """定位 `AiKv` 仓库根目录."""
    return Path(__file__).resolve().parents[3]


def resolve_aikv_binary() -> Path:
    """按 `BLACKBOX_BIN` -> `target/release/aikv` -> `target/debug/aikv` 顺序查找二进制."""
    env_bin = os.getenv("BLACKBOX_BIN", "").strip()
    if env_bin:
        p = Path(env_bin).expanduser().resolve()
        if p.is_file():
            return p
        raise FileNotFoundError(f"BLACKBOX_BIN 指向的可执行文件不存在: {p}")
    root = repo_root()
    for rel in ("target/release/aikv", "target/debug/aikv"):
        cand = root / rel
        if cand.is_file():
            return cand
    raise FileNotFoundError("未找到 aikv 可执行文件, 请先运行 `cargo build --release`")


def alloc_free_port() -> int:
    """动态分配本机可用 TCP 端口."""
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
        s.bind(("127.0.0.1", 0))
        return int(s.getsockname()[1])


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
    """独占临时目录与动态端口的外部 `aikv` 单机/集群生命周期管理器."""

    def __init__(
        self,
        *,
        mode: str = "cluster",
        node_count: int = 3,
        data_group_count: int = 16,
        auto_balance_leaders: bool = True,
        sync_wal: bool = False,
        rust_log: str = "warn,openraft=warn",
    ) -> None:
        if mode not in {"standalone", "cluster"}:
            raise ValueError(f"unsupported mode: {mode}")
        self.mode = mode
        self.node_count = 1 if mode == "standalone" else node_count
        self.data_group_count = data_group_count
        self.auto_balance_leaders = auto_balance_leaders
        self.sync_wal = sync_wal
        self.rust_log = rust_log
        self.binary = resolve_aikv_binary()
        self.base_dir = Path(tempfile.mkdtemp(prefix="aikv_bb_"))
        self.specs: dict[int, NodeSpec] = {}
        self.procs: dict[int, subprocess.Popen[bytes]] = {}
        self._log_files: dict[int, Any] = {}

    def __enter__(self) -> ManagedCluster:
        self.start()
        return self

    def __exit__(self, *_: object) -> None:
        self.cleanup()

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

    def _write_toml(
        self,
        nid: int,
        cport: int,
        rport: int,
        bootstrap: bool,
        peers: list[tuple[int, int, int]],
    ) -> Path:
        nd = self.base_dir / f"node_{nid}"
        nd.mkdir(parents=True, exist_ok=True)
        cluster_enabled = self.mode == "cluster"
        peers_toml = "\n".join(
            f'[[cluster.peers]]\nnode_id = {p[0]}\nclient_addr = "127.0.0.1:{p[1]}"\nraft_addr = "127.0.0.1:{p[2]}"'
            for p in peers
        )
        toml_text = (
            f'[server]\n'
            f'bind = "127.0.0.1:{cport}"\n'
            f'storage_worker_threads = 4\n'
            f'script_worker_threads = 2\n\n'
            f'[storage]\n'
            f'data_dir = "{nd / "data"}"\n'
            f'sync_wal = {"true" if self.sync_wal else "false"}\n\n'
            f'[cluster]\n'
            f'enabled = {"true" if cluster_enabled else "false"}\n'
            f'node_id = {nid}\n'
            f'data_group_count = {self.data_group_count}\n'
            f'raft_bind = "127.0.0.1:{rport}"\n'
            f'raft_log_dir = "{nd / "raft"}"\n'
            f'auto_balance_leaders = {"true" if self.auto_balance_leaders else "false"}\n'
            f'bootstrap = {"true" if bootstrap else "false"}\n'
            f'{peers_toml if cluster_enabled else ""}\n'
        )
        cfg_path = nd / "aikv.toml"
        cfg_path.write_text(toml_text, encoding="utf-8")
        return cfg_path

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

    def _wait_ready(self, timeout_s: float = 20.0) -> None:
        deadline = time.monotonic() + timeout_s
        while time.monotonic() < deadline:
            if self._all_nodes_ready():
                return
            time.sleep(0.1)
        raise RuntimeError(f"ManagedCluster ({self.mode}) did not become ready within {timeout_s}s")

    def _all_nodes_ready(self) -> bool:
        for nid, spec in self.specs.items():
            if self.procs[nid].poll() is not None:
                raise RuntimeError(f"node {nid} exited prematurely")
            try:
                r = redis.Redis(host="127.0.0.1", port=spec.client_port, decode_responses=True, socket_timeout=1.0)
                ok = r.ping()
                if ok and self.mode == "cluster":
                    info = str(r.execute_command("CLUSTER", "INFO"))
                    slots = r.execute_command("CLUSTER", "SLOTS")
                    leaders = {int(e[2][1]) for e in slots}
                    ok = (
                        "cluster_state:ok" in info
                        and "cluster_slots_assigned:16384" in info
                        and len(slots) >= self.data_group_count
                        and (not self.auto_balance_leaders or len(leaders) >= min(2, self.node_count))
                    )
                r.close()
                if not ok:
                    return False
            except Exception:
                return False
        return True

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

    def kill_node(self, node_id: int) -> None:
        """发送 SIGKILL 强杀指定节点."""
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
            deadline = time.monotonic() + 15.0
            while time.monotonic() < deadline:
                try:
                    c = self.client(node_id)
                    if c.ping():
                        c.close()
                        return
                    c.close()
                except Exception:
                    pass
                time.sleep(0.1)
            raise RuntimeError(f"node {node_id} did not respond after restart")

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

    def node_log_stats(self) -> dict[int, tuple[int, int, int]]:
        """返回各节点日志 `(总行数, frame_errs, rpc_timeouts)` 统计."""
        stats: dict[int, tuple[int, int, int]] = {}
        for nid, spec in self.specs.items():
            if spec.log_path.exists():
                lines = spec.log_path.read_text(errors="replace").splitlines()
                frame_errs = sum(1 for l in lines if "RPC frame exceeds max size" in l)
                timeouts = sum(1 for l in lines if "RPC timeout" in l)
                stats[nid] = (len(lines), frame_errs, timeouts)
        return stats

    def stop_all(self) -> None:
        """停止全部受管进程并关闭日志句柄."""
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

    def cleanup(self) -> None:
        """停止进程并清理临时目录."""
        self.stop_all()
        shutil.rmtree(self.base_dir, ignore_errors=True)
