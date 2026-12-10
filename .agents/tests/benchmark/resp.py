"""零依赖流式 RESP2 编解码与 MOVED 重定向解析."""

from __future__ import annotations

from typing import Any


def encode_command(*args: object) -> bytes:
    """将单条命令编码为 RESP2 数组字节串."""
    parts = [f"*{len(args)}\r\n".encode("ascii")]
    for arg in args:
        raw = arg if isinstance(arg, (bytes, bytearray)) else str(arg).encode("utf-8")
        parts.append(f"${len(raw)}\r\n".encode("ascii") + raw + b"\r\n")
    return b"".join(parts)


def encode_pipeline(commands: list[tuple[object, ...]]) -> bytes:
    """将多条命令连续编码为单个字节缓冲."""
    return b"".join(encode_command(*cmd) for cmd in commands)


def parse_moved_error(msg: str) -> tuple[int, str, int] | None:
    """解析 `MOVED <slot> <host>:<port>` 错误信息."""
    parts = msg.strip().split()
    if len(parts) != 3 or parts[0] != "MOVED" or ":" not in parts[2]:
        return None
    host, port_s = parts[2].rsplit(":", 1)
    try:
        return int(parts[1]), host, int(port_s)
    except ValueError:
        return None


class RespParser:
    """支持半包与粘包的流式 RESP2 解析器."""

    def __init__(self) -> None:
        self._buf = bytearray()
        self._pos = 0

    def feed(self, chunk: bytes) -> None:
        if self._pos > 0:
            del self._buf[: self._pos]
            self._pos = 0
        self._buf.extend(chunk)

    def _parse_at(self, idx: int) -> tuple[Any, int] | None:
        if idx >= len(self._buf):
            return None
        crlf = self._buf.find(b"\r\n", idx)
        if crlf == -1:
            return None
        prefix = chr(self._buf[idx])
        body = bytes(self._buf[idx + 1 : crlf])
        nxt = crlf + 2

        if prefix in ("+", "-"):
            return (prefix, body.decode("utf-8", errors="replace")), nxt
        if prefix == ":":
            return (":", int(body)), nxt
        if prefix == "$":
            size = int(body)
            if size == -1:
                return ("$", None), nxt
            end = nxt + size
            if len(self._buf) < end + 2:
                return None
            return ("$", bytes(self._buf[nxt:end])), end + 2
        if prefix == "*":
            count = int(body)
            if count == -1:
                return ("*", None), nxt
            items: list[Any] = []
            cur = nxt
            for _ in range(count):
                parsed = self._parse_at(cur)
                if parsed is None:
                    return None
                val, cur = parsed
                items.append(val)
            return ("*", items), cur
        raise ValueError(f"unsupported RESP prefix: {prefix!r}")

    def pop_reply(self) -> tuple[str, Any] | None:
        parsed = self._parse_at(self._pos)
        if parsed is None:
            return None
        val, new_pos = parsed
        self._pos = new_pos
        if self._pos == len(self._buf):
            self._buf.clear()
            self._pos = 0
        return val
