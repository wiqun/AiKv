"""黑盒测试环境变量配置加载."""

from __future__ import annotations

import os
from dataclasses import dataclass

_VALID_BITFIELD_MODES = frozenset({"msb", "lsb"})


def _parse_bool(raw: str | None, default: bool) -> bool:
    if raw is None:
        return default
    return raw.strip().lower() not in {"0", "false", "no", "off"}


@dataclass(frozen=True)
class BlackboxConfig:
    """纯粹由环境变量驱动的黑盒测试运行配置."""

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

    @classmethod
    def from_env(cls) -> BlackboxConfig:
        """从 BLACKBOX_* 环境变量构建并校验运行配置."""
        bitfield_mode = os.getenv("BLACKBOX_BITFIELD_MODE", "msb").strip().lower()
        if bitfield_mode not in _VALID_BITFIELD_MODES:
            raise ValueError(
                f"无效的 BLACKBOX_BITFIELD_MODE={bitfield_mode!r}, 仅支持 'msb' 或 'lsb'"
            )
        port = int(os.getenv("BLACKBOX_PORT", "6379"))
        db = int(os.getenv("BLACKBOX_DB", "0"))
        if port <= 0 or port > 65535:
            raise ValueError(f"无效的 BLACKBOX_PORT={port}")
        if db < 0:
            raise ValueError(f"无效的 BLACKBOX_DB={db}")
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
        )
