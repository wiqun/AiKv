"""目标服务端连接, 集群探测, 前置健康检查与前缀隔离清理."""

from __future__ import annotations

import uuid
from dataclasses import dataclass, field
from datetime import datetime, timezone
from typing import Any

import redis
from redis.cluster import RedisCluster

from common.config import BlackboxConfig

_CRC16_POLY = 0x1021


def as_dict(raw: Any) -> dict[Any, Any]:
    """将 HGETALL 返回的 dict 或平铺 [k, v, ...] 列表统一转换为字典."""
    if isinstance(raw, dict):
        return raw
    if isinstance(raw, (list, tuple)):
        return {raw[i]: raw[i + 1] for i in range(0, len(raw) - 1, 2)}
    raise TypeError(f"无法将 {type(raw).__name__} 转换为 dict")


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
    """计算符合 Redis Cluster 规范的 CRC16 槽位 (支持 {hash_tag} 提取)."""
    raw = key.encode("utf-8") if isinstance(key, str) else key
    start = raw.find(b"{")
    if start != -1:
        end = raw.find(b"}", start + 1)
        if end != -1 and end > start + 1:
            raw = raw[start + 1 : end]
    return _crc16_ccitt(raw) & 0x3FFF


def _build_redis_client(
    cfg: BlackboxConfig,
    *,
    host: str | None = None,
    port: int | None = None,
    decode_responses: bool = True,
    db: int | None = None,
) -> redis.Redis[Any]:
    return redis.Redis(
        host=host or cfg.host,
        port=port or cfg.port,
        password=cfg.password,
        username=cfg.username,
        db=cfg.db if db is None else db,
        decode_responses=decode_responses,
        socket_connect_timeout=cfg.connect_timeout,
        socket_timeout=cfg.socket_timeout,
    )


def _detect_cluster_entry(cfg: BlackboxConfig) -> tuple[bool, str, int, int]:
    """探测单机或集群模式, 并返回入口主节点地址与所属槽位区间."""
    probe = _build_redis_client(cfg, decode_responses=True, db=0)
    try:
        if not probe.ping():
            raise RuntimeError(f"目标 {cfg.host}:{cfg.port} 未响应 PING")
        try:
            info = str(probe.execute_command("CLUSTER", "INFO"))
        except redis.ResponseError:
            return False, cfg.host, cfg.port, 0
        if "cluster_state:ok" not in info:
            return False, cfg.host, cfg.port, 0
        if "cluster_slots_assigned:16384" not in info:
            raise RuntimeError(f"集群 {cfg.host}:{cfg.port} 槽位未全部分配 (非 16384)")
        slots = probe.execute_command("CLUSTER", "SLOTS")
        if not slots:
            raise RuntimeError(f"集群 {cfg.host}:{cfg.port} CLUSTER SLOTS 为空")
        start, end, master = int(slots[0][0]), int(slots[0][1]), slots[0][2]
        m_host = str(master[0]) if master[0] else cfg.host
        m_port = int(master[1])
        return True, m_host, m_port, start
    finally:
        probe.close()


def _pick_isolated_prefix(cfg: BlackboxConfig, is_cluster: bool, start_slot: int, end_slot: int) -> tuple[str, int]:
    """生成本轮唯一 {prefix:<run_id>:<idx>} Hash Tag, 集群模式下确保落在目标分片."""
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


def _cluster_slot_range(cfg: BlackboxConfig) -> tuple[int, int]:
    probe = _build_redis_client(cfg, decode_responses=True, db=0)
    try:
        slots = probe.execute_command("CLUSTER", "SLOTS")
        return int(slots[0][0]), int(slots[0][1])
    finally:
        probe.close()


@dataclass
class TargetContext:
    """黑盒测试统一目标上下文, 封装主连接, 二进制连接, 集群连接与前缀清理."""

    client: redis.Redis[Any]
    raw_client: redis.Redis[bytes]
    cluster_client: RedisCluster | None
    config: BlackboxConfig
    is_cluster: bool
    primary_host: str
    primary_port: int
    prefix: str
    slot: int
    _extra_clients: list[redis.Redis[Any]] = field(default_factory=list)
    _extra_patterns: list[str] = field(default_factory=list)

    def key(self, scope: str, *parts: str) -> str:
        """构造共享同一 Hash Tag 的字符串 Key."""
        suffix = ":".join(parts)
        return f"{self.prefix}:{scope}:{suffix}" if suffix else f"{self.prefix}:{scope}"

    def raw_key(self, scope: bytes, *parts: bytes) -> bytes:
        """构造共享同一 Hash Tag 的二进制安全 Key."""
        base = self.prefix.encode("utf-8") + b":" + scope
        if not parts:
            return base
        return base + b":" + b":".join(parts)

    def make_connection(self, decode_responses: bool = True) -> redis.Redis[Any]:
        """创建并登记指向同一主节点的额外连接 (用于并发冲突与 Pub/Sub 测试)."""
        conn = _build_redis_client(
            self.config,
            host=self.primary_host,
            port=self.primary_port,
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
        """执行启动前连通性与读写删自检, 不通过则立即终止."""
        if not self.client.ping():
            raise RuntimeError("前置健康检查失败: PING 未返回 True")
        probe_key = self.key("_preflight", "probe")
        self.client.set(probe_key, "ok", ex=10)
        if self.client.get(probe_key) != "ok":
            raise RuntimeError("前置健康检查失败: 探针读写不一致")
        self.client.delete(probe_key)

    def cleanup(self) -> None:
        """按本轮隔离前缀清理残留键 (严禁使用 FLUSHALL / FLUSHDB)."""
        if not self.config.cleanup:
            return
        patterns = [f"{self.prefix}:*", *self._extra_patterns]
        for pattern in patterns:
            self._delete_by_scan(self.raw_client, pattern.encode("utf-8"))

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
        """关闭所有已打开的客户端连接."""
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


def create_target_context(cfg: BlackboxConfig | None = None) -> TargetContext:
    """根据配置初始化 TargetContext 并完成前置检查."""
    resolved = cfg or BlackboxConfig.from_env()
    is_cluster, m_host, m_port, _ = _detect_cluster_entry(resolved)
    start_slot, end_slot = _cluster_slot_range(resolved) if is_cluster else (0, 16383)
    prefix, slot = _pick_isolated_prefix(resolved, is_cluster, start_slot, end_slot)
    db_num = 0 if is_cluster else resolved.db

    client = _build_redis_client(
        resolved, host=m_host, port=m_port, decode_responses=True, db=db_num
    )
    raw_client = _build_redis_client(
        resolved, host=m_host, port=m_port, decode_responses=False, db=db_num
    )
    cluster_client: RedisCluster | None = None
    if is_cluster:
        cluster_client = RedisCluster(
            host=resolved.host,
            port=resolved.port,
            password=resolved.password,
            username=resolved.username,
            decode_responses=True,
            socket_connect_timeout=resolved.connect_timeout,
            socket_timeout=resolved.socket_timeout,
        )

    ctx = TargetContext(
        client=client,
        raw_client=raw_client,
        cluster_client=cluster_client,
        config=resolved,
        is_cluster=is_cluster,
        primary_host=m_host,
        primary_port=m_port,
        prefix=prefix,
        slot=slot,
    )
    ctx.preflight_check()
    return ctx
