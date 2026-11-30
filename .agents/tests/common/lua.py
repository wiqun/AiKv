"""Lua 脚本执行, SHA1 缓存回退与位序辅助工具."""

from __future__ import annotations

import hashlib
from typing import Any

import redis
from redis.exceptions import NoScriptError

# 递归展开数组元素的 Lua 片段, 替代 unpack 以兼容集群代理限制.
LUA_RECURSIVE_TVALUES = """
local function tValues(t, idx)
    idx = idx or 1
    if idx > #t then
        return
    end
    return t[idx], tValues(t, idx + 1)
end
"""


def script_sha1(script: str) -> str:
    """计算 Lua 脚本的 40 位十六进制 SHA1 摘要."""
    return hashlib.sha1(script.encode("utf-8")).hexdigest()


def eval_sha_with_fallback(
    client: redis.Redis[Any],
    script: str,
    keys: list[str | bytes],
    args: list[Any],
    *,
    force_evalsha: bool = True,
) -> Any:
    """优先执行 EVALSHA, 仅在触发 NOSCRIPT 时回退到 EVAL 加载执行."""
    if not force_evalsha:
        return client.eval(script, len(keys), *keys, *args)
    sha = script_sha1(script)
    try:
        return client.evalsha(sha, len(keys), *keys, *args)
    except NoScriptError:
        return client.eval(script, len(keys), *keys, *args)
    except redis.ResponseError as exc:
        if "NOSCRIPT" not in str(exc).upper() and "NO MATCHING SCRIPT" not in str(exc).upper():
            raise
        return client.eval(script, len(keys), *keys, *args)


def reverse_byte_bits(val: int) -> int:
    """将单字节 (0..255) 的 8 个比特位反转, 用于 LSB/MSB 位序对照."""
    byte = val & 0xFF
    out = 0
    for _ in range(8):
        out = (out << 1) | (byte & 1)
        byte >>= 1
    return out
