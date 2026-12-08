"""黑盒测试环境变量配置与进程定位加载."""

from __future__ import annotations

import os
import socket
from dataclasses import dataclass
from pathlib import Path

_VALID_BITFIELD_MODES = frozenset({"msb", "lsb"})
_VALID_MANAGED_MODES = frozenset({"", "standalone", "cluster"})


def _parse_bool(raw: str | None, default: bool) -> bool:
    if raw is None:
        return default
    return raw.strip().lower() not in {"0", "false", "no", "off"}


def repo_root() -> Path:
    """定位 `AiKv` 仓库根目录."""
    return Path(__file__).resolve().parents[3]


def resolve_aikv_binary(override: Path | None = None) -> Path:
    """按显式覆盖 -> `BLACKBOX_BIN` -> `target/release/aikv` -> `target/debug/aikv` 查找二进制."""
    if override is not None:
        p = override.expanduser().resolve()
        if p.is_file():
            return p
        raise FileNotFoundError(f"指定的可执行文件不存在: {p}")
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


@dataclass(frozen=True)
class BlackboxConfig:
    """由 `BLACKBOX_*` 环境变量驱动的黑盒测试运行配置."""

    host: str = "127.0.0.1"
    port: int = 6379
    password: str | None = None
    username: str | None = None
    db: int = 0
    connect_timeout: float = 3.0
    socket_timeout: float = 5.0
    bitfield_mode: str = "msb"
    prefix: str = "bb"
    cleanup: bool = True
    managed: str | None = None
    binary: Path | None = None
    metrics_port: int | None = None

    @classmethod
    def from_env(cls) -> BlackboxConfig:
        """从 `BLACKBOX_*` 环境变量构建并校验运行配置."""
        bitfield_mode = os.getenv("BLACKBOX_BITFIELD_MODE", "msb").strip().lower()
        if bitfield_mode not in _VALID_BITFIELD_MODES:
            raise ValueError(
                f"无效的 BLACKBOX_BITFIELD_MODE={bitfield_mode!r}, 仅支持 'msb' 或 'lsb'"
            )
        managed_raw = os.getenv("BLACKBOX_MANAGED", "").strip().lower()
        if managed_raw not in _VALID_MANAGED_MODES:
            raise ValueError(
                f"无效的 BLACKBOX_MANAGED={managed_raw!r}, 仅支持 'standalone' 或 'cluster'"
            )
        port = int(os.getenv("BLACKBOX_PORT", "6379"))
        db = int(os.getenv("BLACKBOX_DB", "0"))
        if port <= 0 or port > 65535:
            raise ValueError(f"无效的 BLACKBOX_PORT={port}")
        if db < 0:
            raise ValueError(f"无效的 BLACKBOX_DB={db}")
        bin_raw = os.getenv("BLACKBOX_BIN", "").strip()
        metrics_port_raw = os.getenv("BLACKBOX_METRICS_PORT", "").strip()
        metrics_port = int(metrics_port_raw) if metrics_port_raw else None
        if metrics_port is not None and (metrics_port <= 0 or metrics_port > 65535):
            raise ValueError(f"无效的 BLACKBOX_METRICS_PORT={metrics_port}")
        return cls(
            host=os.getenv("BLACKBOX_HOST", "127.0.0.1").strip() or "127.0.0.1",
            port=port,
            password=os.getenv("BLACKBOX_PASSWORD") or None,
            username=os.getenv("BLACKBOX_USERNAME") or None,
            db=db,
            connect_timeout=float(os.getenv("BLACKBOX_CONNECT_TIMEOUT", "3.0")),
            socket_timeout=float(os.getenv("BLACKBOX_SOCKET_TIMEOUT", "5.0")),
            bitfield_mode=bitfield_mode,
            prefix=os.getenv("BLACKBOX_PREFIX", "bb").strip() or "bb",
            cleanup=_parse_bool(os.getenv("BLACKBOX_CLEANUP"), default=True),
            managed=managed_raw or None,
            binary=Path(bin_raw).expanduser() if bin_raw else None,
            metrics_port=metrics_port,
        )
