"""压测场景定义, TOML 配置加载, 集群 HashTag 改写与底库 Seeding."""

from __future__ import annotations

import socket
import tomllib
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any

from benchmark.resp import RespParser, encode_command, encode_pipeline

LUA_LIGHT = "return redis.call('INCR', KEYS[1])"
LUA_HEAVY = (
    "local raw = redis.call('HGET', KEYS[1], 'doc') "
    "local obj = raw and cjson.decode(raw) or {cnt = 0, tags = {}} "
    "obj.cnt = obj.cnt + 1 "
    "obj.tags[#obj.tags + 1] = ARGV[1] "
    "if #obj.tags > 8 then table.remove(obj.tags, 1) end "
    "redis.call('HSET', KEYS[1], 'doc', cjson.encode(obj)) "
    "return redis.call('ZADD', KEYS[2], obj.cnt, ARGV[2])"
)
ATOM_DOC = '[{"Version":1,"Val":1}]'
ATOM_BATCH = (
    '[["JSON.NUMINCRBY","{prefix}:atom:d1","$[*].Val","1"],'
    '["JSON.NUMINCRBY","{prefix}:atom:d2","$[*].Val","1"]]'
)


@dataclass(frozen=True)
class BenchmarkScenario:
    id: str
    display_name: str
    group: str
    cmd_template: tuple[str, ...]
    clients: int = 32
    workers: int = 2
    pipeline: int = 1
    duration_s: float = 5.0
    requests: int = 0
    keyspace: int = 20_000
    seed_mode: str = ""
    warmup_mode: str = "fixed"
    warmup_window_s: float = 2.0
    max_warmup_s: float = 10.0
    mixed_read_template: tuple[str, ...] | None = None
    read_pct: int = 0
    requires_capabilities: tuple[str, ...] = ()
    prep_cmds: tuple[tuple[str, ...], ...] = ()
    extra: dict[str, Any] = field(default_factory=dict)


def varying_payload(size: int, fill: str = "x") -> str:
    token = "{id}"
    if size < len(token):
        raise ValueError(f"payload size {size} must be >= {len(token)}")
    return fill * (size - len(token)) + token


def rewrite_cmd_for_cluster(cmd_template: tuple[str, ...]) -> tuple[str, ...]:
    """将含 `{prefix}` 的键参数改写为 `{tag}:{prefix}...` 以确保集群同槽路由."""
    out: list[str] = []
    for tok in cmd_template:
        if "{prefix}" in tok and not tok.startswith("{tag}:") and not tok.startswith("[["):
            out.append(tok.replace("{prefix}", "{tag}:{prefix}", 1))
        elif "{prefix}" in tok and tok.startswith("[["):
            out.append(tok.replace("{prefix}", "{tag}:{prefix}"))
        else:
            out.append(tok)
    return tuple(out)


def _expand_tokens(tokens: list[str]) -> tuple[str, ...]:
    out: list[str] = []
    for tok in tokens:
        if tok == "$VAL_64":
            out.append(varying_payload(64, "v"))
        elif tok == "$VAL_128":
            out.append(varying_payload(128, "h"))
        elif tok == "$VAL_1K":
            out.append(varying_payload(1024, "x"))
        elif tok == "$ATOM_BATCH":
            out.append(ATOM_BATCH)
        else:
            out.append(tok)
    return tuple(out)


def load_profile(path: Path) -> list[BenchmarkScenario]:
    raw = tomllib.loads(path.read_text(encoding="utf-8"))
    out: list[BenchmarkScenario] = []
    for item in raw.get("scenarios", []):
        mixed = item.get("mixed_read_template")
        prep = tuple(tuple(p) for p in item.get("prep_cmds", []))
        out.append(
            BenchmarkScenario(
                id=item["id"],
                display_name=item["display_name"],
                group=item.get("group", "generic"),
                cmd_template=_expand_tokens(list(item["cmd_template"])),
                clients=int(item.get("clients", 32)),
                workers=int(item.get("workers", 2)),
                pipeline=int(item.get("pipeline", 1)),
                duration_s=float(item.get("duration_s", 5.0)),
                requests=int(item.get("requests", 0)),
                keyspace=int(item.get("keyspace", 20_000)),
                seed_mode=item.get("seed_mode", ""),
                warmup_mode=item.get("warmup_mode", "fixed"),
                warmup_window_s=float(item.get("warmup_window_s", 2.0)),
                max_warmup_s=float(item.get("max_warmup_s", 10.0)),
                mixed_read_template=_expand_tokens(list(mixed)) if mixed else None,
                read_pct=int(item.get("read_pct", 0)),
                requires_capabilities=tuple(item.get("requires_capabilities", [])),
                prep_cmds=prep,
            )
        )
    return out


def resp_exec(host: str, port: int, commands: list[tuple[object, ...]], password: str | None = None) -> list[tuple[str, Any]]:
    """同步发送一批命令并返回解析后的 RESP2 结果."""
    with socket.create_connection((host, port), timeout=15.0) as sock:
        sock.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
        parser = RespParser()
        if password:
            sock.sendall(encode_command("AUTH", password))
            while (r := parser.pop_reply()) is None:
                chunk = sock.recv(65536)
                if not chunk:
                    raise EOFError("AUTH closed")
                parser.feed(chunk)
            if r[0] == "-":
                raise RuntimeError(f"AUTH failed: {r[1]}")
        if not commands:
            return []
        sock.sendall(encode_pipeline(commands))
        replies: list[tuple[str, Any]] = []
        while len(replies) < len(commands):
            while (item := parser.pop_reply()) is not None:
                replies.append(item)
                if len(replies) == len(commands):
                    break
            if len(replies) < len(commands):
                chunk = sock.recv(65536)
                if not chunk:
                    raise EOFError("server closed connection during resp_exec")
                parser.feed(chunk)
        return replies


def seed_for_scenario(
    endpoints: list[tuple[str, int]],
    tags: tuple[str, ...],
    prefix: str,
    seed_mode: str,
    keyspace: int,
    password: str | None = None,
) -> tuple[str, str]:
    """按场景需求向单机或全部集群主节点灌入底库并返回 `(lua_sha, heavy_lua_sha)`."""
    lua_sha = ""
    heavy_sha = ""
    loaded_nodes: set[tuple[str, int]] = set()
    effective_tags = tags if tags else ("",)
    for idx, (host, port) in enumerate(endpoints):
        tag = effective_tags[idx % len(effective_tags)]
        tag_prefix = f"{tag}:{prefix}" if tag else prefix
        if (host, port) not in loaded_nodes:
            loaded_nodes.add((host, port))
            r1 = resp_exec(host, port, [("SCRIPT", "LOAD", LUA_LIGHT), ("SCRIPT", "LOAD", LUA_HEAVY)], password)
            if r1[0][0] == "$" and isinstance(r1[0][1], bytes):
                lua_sha = r1[0][1].decode()
            if r1[1][0] == "$" and isinstance(r1[1][1], bytes):
                heavy_sha = r1[1][1].decode()

        if not seed_mode:
            continue
        batch: list[tuple[object, ...]] = []
        if seed_mode == "string":
            val = b"x" * 256
            for i in range(keyspace):
                batch.append(("SET", f"{tag_prefix}:str:{i:08d}", val))
        elif seed_mode == "hash":
            for i in range(min(keyspace, 5000)):
                batch.append(("HSET", f"{tag_prefix}:h:{i:08d}", "f0", "v0", "f1", "v1", "f2", "v2", "f3", "v3", "f4", "v4", "f5", "v5", "f6", "v6", "f7", "v7", "f8", "v8", "f9", "v9"))
        elif seed_mode == "zset":
            for i in range(min(keyspace, 2000)):
                batch.append(("ZADD", f"{tag_prefix}:z:{i:08d}", "100", "m100", "120", "m120", "140", "m140"))
        elif seed_mode == "blob15m":
            blob = b"b" * (1536 * 1024)
            for i in range(min(keyspace, 8)):
                batch.append(("SET", f"{tag_prefix}:blob:{i:08d}", blob))
        elif seed_mode == "del":
            for i in range(keyspace):
                batch.append(("SET", f"{tag_prefix}:del:{i:08d}", "del_val"))
        elif seed_mode == "hdel":
            for i in range(keyspace):
                batch.append(("HSET", f"{tag_prefix}:hdel:{i:08d}", "f0", "v0"))
        elif seed_mode == "zrem":
            for i in range(min(keyspace, 1000)):
                batch.append(("ZADD", f"{tag_prefix}:zrem:{i:08d}", "1", "m00000001", "2", "m00000002"))
        elif seed_mode == "json":
            doc = '{"Version":1,"Val":10,"Tag":"t"}'
            for i in range(min(keyspace, 1000)):
                batch.append(("JSON.SET", f"{tag_prefix}:json:{i:08d}", "$", doc))
        for start in range(0, len(batch), 256):
            resp_exec(host, port, batch[start : start + 256], password)
    return lua_sha, heavy_sha
