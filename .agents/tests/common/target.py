"""统一黑盒目标门面 (`TargetContext`), 命名空间 (`CaseNamespace`) 与协议辅助工具."""

from __future__ import annotations

import hashlib
import json
import socket
import time
import uuid
from collections.abc import Callable
from dataclasses import dataclass, field
from datetime import datetime, timezone
from typing import Any

import redis
from redis.cluster import RedisCluster
from redis.exceptions import NoScriptError

from common.adapters import ExternalEndpoint, ManagedCluster, TargetAdapter
from common.config import BlackboxConfig

_CRC16_POLY = 0x1021


def as_dict(raw: Any) -> dict[Any, Any]:
    """将 `HGETALL` 返回的 dict 或平铺 `[k, v, ...]` 列表统一转换为字典."""
    if isinstance(raw, dict):
        return raw
    if isinstance(raw, (list, tuple)):
        return {raw[i]: raw[i + 1] for i in range(0, len(raw) - 1, 2)}
    raise TypeError(f"无法将 {type(raw).__name__} 转换为 dict")


def unwrap_json_doc(raw: Any) -> dict[str, Any]:
    """将服务端返回的单元素 JSON 数组包装解包为字典."""
    text = raw.decode("utf-8") if isinstance(raw, bytes) else str(raw)
    parsed = json.loads(text)
    if isinstance(parsed, list):
        return parsed[0]
    return parsed


def _crc16_ccitt(data: bytes) -> int:
    crc = 0
    for byte in data:
        crc ^= byte << 8
        for _ in range(8):
            if crc & 0x8000:
                crc = ((crc << 1) ^ _CRC16_POLY) & 0xFFFF
            else:
                crc = (crc << 1) & 0xFFFF
    return crc


def crc16_slot(key: str | bytes) -> int:
    """计算符合 Redis Cluster 规范的 CRC16 槽位 (支持 `{hash_tag}` 提取)."""
    raw = key.encode("utf-8") if isinstance(key, str) else key
    start = raw.find(b"{")
    if start != -1:
        end = raw.find(b"}", start + 1)
        if end != -1 and end > start + 1:
            raw = raw[start + 1 : end]
    return _crc16_ccitt(raw) & 0x3FFF


def script_sha1(script: str) -> str:
    """计算 Lua 脚本的 40 位十六进制 SHA1 摘要."""
    return hashlib.sha1(script.encode("utf-8")).hexdigest()


def reverse_byte_bits(val: int) -> int:
    """将单字节 (`0..255`) 的 8 个比特位反转, 用于 LSB/MSB 位序对照."""
    byte = val & 0xFF
    out = 0
    for _ in range(8):
        out = (out << 1) | (byte & 1)
        byte >>= 1
    return out


def wait_until(
    predicate: Callable[[], bool],
    *,
    timeout_s: float = 10.0,
    interval_s: float = 0.1,
    desc: str = "condition",
    on_timeout: Callable[[], str] | None = None,
) -> None:
    """统一外部状态轮询等待器, 超时附带诊断信息."""
    deadline = time.monotonic() + timeout_s
    last_exc: Exception | None = None
    while time.monotonic() < deadline:
        try:
            if predicate():
                return
            last_exc = None
        except Exception as exc:
            last_exc = exc
        time.sleep(interval_s)
    diag = f"\n{on_timeout()}" if on_timeout is not None else ""
    extra = f" (last error: {last_exc})" if last_exc is not None else ""
    raise AssertionError(f"timed out after {timeout_s}s waiting for {desc}{extra}{diag}")


def raw_resp_exchange(
    host: str, port: int, commands: list[bytes], timeout_s: float = 3.0
) -> bytes:
    """通过原生 TCP socket 发送原始 RESP 帧并读取响应字节 (用于验证 RESP2/RESP3 线格式)."""
    with socket.create_connection((host, port), timeout=timeout_s) as sock:
        sock.settimeout(timeout_s)
        for frame in commands:
            sock.sendall(frame)
        chunks: list[bytes] = []
        sock.settimeout(0.25)
        while True:
            try:
                data = sock.recv(65536)
                if not data:
                    break
                chunks.append(data)
            except socket.timeout:
                break
        return b"".join(chunks)


def _build_redis_client(
    cfg: BlackboxConfig,
    *,
    host: str,
    port: int,
    decode_responses: bool = True,
    db: int | None = None,
) -> redis.Redis[Any]:
    return redis.Redis(
        host=host,
        port=port,
        password=cfg.password,
        username=cfg.username,
        db=cfg.db if db is None else db,
        decode_responses=decode_responses,
        socket_connect_timeout=cfg.connect_timeout,
        socket_timeout=cfg.socket_timeout,
    )


def _pick_isolated_prefix(
    cfg: BlackboxConfig, is_cluster: bool, start_slot: int, end_slot: int
) -> tuple[str, int]:
    """生成本轮唯一 `{prefix:<run_id>:<idx>}` Hash Tag, 集群模式下确保落在目标分片."""
    run_id = datetime.now(timezone.utc).strftime("%Y%m%d%H%M%S") + uuid.uuid4().hex[:6]
    if not is_cluster:
        tag = f"{{{cfg.prefix}:{run_id}:0}}"
        return tag, crc16_slot(tag)
    for idx in range(65536):
        candidate = f"{{{cfg.prefix}:{run_id}:{idx}}}"
        slot = crc16_slot(candidate)
        if start_slot <= slot <= end_slot:
            return candidate, slot
    raise RuntimeError(f"未能找到落在槽位区间 [{start_slot}, {end_slot}] 内的 Hash Tag")


@dataclass(frozen=True)
class CaseNamespace:
    """单条测试用例的局部键命名空间, 保证用例间键空间零交叉."""

    target: TargetContext
    case_id: str

    @property
    def prefix(self) -> str:
        return self.target.prefix

    def k(self, *parts: str) -> str:
        return self.target.key(self.case_id, *parts)

    def raw_k(self, *parts: bytes) -> bytes:
        return self.target.raw_key(self.case_id.encode("utf-8"), *parts)


@dataclass
class TargetContext:
    """统一黑盒目标上下文: 收拢连接, 命名空间, 脚本回退, 前置检查与全节点清理."""

    adapter: TargetAdapter
    client: redis.Redis[Any]
    raw_client: redis.Redis[bytes]
    cluster_client: RedisCluster | None
    config: BlackboxConfig
    is_cluster: bool
    primary_host: str
    primary_port: int
    prefix: str
    slot: int
    owns_adapter: bool = False
    _extra_clients: list[redis.Redis[Any]] = field(default_factory=list)
    _extra_patterns: list[str] = field(default_factory=list)

    @classmethod
    def from_config(cls, cfg: BlackboxConfig | None = None) -> TargetContext:
        """按配置自动选择 `ExternalEndpoint` 或 `ManagedCluster` 并完成初始化."""
        resolved = cfg or BlackboxConfig.from_env()
        if resolved.managed in {"standalone", "cluster"}:
            adapter: TargetAdapter = ManagedCluster(
                mode=resolved.managed, binary=resolved.binary
            )
            adapter.start()
            return cls.from_adapter(adapter, resolved, owns_adapter=True)
        adapter = ExternalEndpoint(resolved)
        adapter.start()
        return cls.from_adapter(adapter, resolved, owns_adapter=True)

    @classmethod
    def from_adapter(
        cls,
        adapter: TargetAdapter,
        cfg: BlackboxConfig | None = None,
        *,
        owns_adapter: bool = False,
    ) -> TargetContext:
        """基于已就绪 `TargetAdapter` 构建 `TargetContext` 并通过前置健康检查."""
        resolved = cfg or BlackboxConfig()
        start_slot, end_slot = adapter.slot_range()
        prefix, slot = _pick_isolated_prefix(
            resolved, adapter.is_cluster, start_slot, end_slot
        )
        db_num = 0 if adapter.is_cluster else resolved.db
        client = _build_redis_client(
            resolved,
            host=adapter.entry_host,
            port=adapter.entry_port,
            decode_responses=True,
            db=db_num,
        )
        raw_client = _build_redis_client(
            resolved,
            host=adapter.entry_host,
            port=adapter.entry_port,
            decode_responses=False,
            db=db_num,
        )
        cluster_client: RedisCluster | None = None
        if adapter.is_cluster:
            cluster_client = RedisCluster(
                host=adapter.entry_host,
                port=adapter.entry_port,
                password=resolved.password,
                username=resolved.username,
                decode_responses=True,
                socket_connect_timeout=resolved.connect_timeout,
                socket_timeout=resolved.socket_timeout,
            )
        ctx = cls(
            adapter=adapter,
            client=client,
            raw_client=raw_client,
            cluster_client=cluster_client,
            config=resolved,
            is_cluster=adapter.is_cluster,
            primary_host=adapter.entry_host,
            primary_port=adapter.entry_port,
            prefix=prefix,
            slot=slot,
            owns_adapter=owns_adapter,
        )
        ctx.preflight_check()
        return ctx

    def namespace(self, case_id: str) -> CaseNamespace:
        return CaseNamespace(target=self, case_id=case_id)

    def key(self, scope: str, *parts: str) -> str:
        """构造共享同一 `HashTag` 的字符串 Key."""
        suffix = ":".join(parts)
        return f"{self.prefix}:{scope}:{suffix}" if suffix else f"{self.prefix}:{scope}"

    def raw_key(self, scope: bytes, *parts: bytes) -> bytes:
        """构造共享同一 `HashTag` 的二进制安全 Key."""
        base = self.prefix.encode("utf-8") + b":" + scope
        if not parts:
            return base
        return base + b":" + b":".join(parts)

    def eval_sha(
        self,
        script: str,
        keys: list[str | bytes],
        args: list[Any],
        *,
        raw: bool = False,
        force_evalsha: bool = True,
        client: redis.Redis[Any] | None = None,
    ) -> Any:
        """优先执行 `EVALSHA`, 仅在触发 `NOSCRIPT` 时回退 `EVAL`."""
        conn = client or (self.raw_client if raw else self.client)
        if not force_evalsha:
            return conn.eval(script, len(keys), *keys, *args)
        sha = script_sha1(script)
        try:
            return conn.evalsha(sha, len(keys), *keys, *args)
        except NoScriptError:
            return conn.eval(script, len(keys), *keys, *args)
        except redis.ResponseError as exc:
            upper = str(exc).upper()
            if "NOSCRIPT" not in upper and "NO MATCHING SCRIPT" not in upper:
                raise
            return conn.eval(script, len(keys), *keys, *args)

    def make_connection(
        self,
        decode_responses: bool = True,
        *,
        host: str | None = None,
        port: int | None = None,
    ) -> redis.Redis[Any]:
        """创建并登记额外连接 (支持定向连接指定集群节点)."""
        conn = _build_redis_client(
            self.config,
            host=host or self.primary_host,
            port=port if port is not None else self.primary_port,
            decode_responses=decode_responses,
            db=0 if self.is_cluster else self.config.db,
        )
        self._extra_clients.append(conn)
        return conn

    def track_cleanup_pattern(self, pattern: str) -> None:
        """登记额外的清理前缀模式 (禁止全库清空)."""
        if pattern not in self._extra_patterns:
            self._extra_patterns.append(pattern)

    def preflight_check(self) -> None:
        """执行启动前连通性与探针读写删自检."""
        if not self.client.ping():
            raise RuntimeError("前置健康检查失败: PING 未返回 True")
        probe_key = self.key("_preflight", "probe")
        self.client.set(probe_key, "ok", ex=10)
        if self.client.get(probe_key) != "ok":
            raise RuntimeError("前置健康检查失败: 探针读写不一致")
        self.client.delete(probe_key)

    def cleanup(self) -> None:
        """遍历全部主节点按隔离前缀执行 `SCAN` + `DEL` 清理 (严禁 `FLUSHALL` / `FLUSHDB`)."""
        if not self.config.cleanup:
            return
        patterns = [f"{self.prefix}:*", *self._extra_patterns]
        endpoints = self.adapter.master_endpoints()
        for host, port in endpoints:
            conn = _build_redis_client(
                self.config,
                host=host,
                port=port,
                decode_responses=False,
                db=0 if self.is_cluster else self.config.db,
            )
            try:
                for pattern in patterns:
                    self._delete_by_scan(conn, pattern.encode("utf-8"))
            finally:
                conn.close()

    def _delete_by_scan(self, conn: redis.Redis[bytes], match_pat: bytes) -> None:
        try:
            batch: list[bytes] = []
            for key in conn.scan_iter(match=match_pat, count=500):
                batch.append(key)
                if len(batch) >= 200:
                    conn.delete(*batch)
                    batch.clear()
            if batch:
                conn.delete(*batch)
        except Exception:
            # 清理采用尽力而为策略, 所有测试键均已按 run_id 前缀隔离.
            pass

    def close(self) -> None:
        """关闭全部客户端连接, 并在拥有适配器时回收之."""
        for conn in self._extra_clients:
            try:
                conn.close()
            except Exception:
                pass
        self._extra_clients.clear()
        if self.cluster_client is not None:
            try:
                self.cluster_client.close()
            except Exception:
                pass
        for conn in (self.raw_client, self.client):
            try:
                conn.close()
            except Exception:
                pass
        if self.owns_adapter:
            self.adapter.close()
