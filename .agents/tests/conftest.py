"""黑盒测试全局 pytest fixtures."""

from __future__ import annotations

import uuid
from typing import Iterator

import pytest

from common.client import CaseNamespace, TargetContext, create_target_context
from common.config import BlackboxConfig


@pytest.fixture(scope="session")
def target() -> Iterator[TargetContext]:
    """会话级目标数据库连接与前置健康检查, 结束时按前缀清理."""
    try:
        cfg = BlackboxConfig.from_env()
        ctx = create_target_context(cfg)
    except Exception as exc:
        pytest.exit(
            f"目标数据库不可用 (请检查 BLACKBOX_HOST / BLACKBOX_PORT): {exc}",
            returncode=1,
        )
    try:
        yield ctx
    finally:
        ctx.cleanup()
        ctx.close()


@pytest.fixture
def ns(target: TargetContext, request: pytest.FixtureRequest) -> CaseNamespace:
    """用例级键命名空间, 共享同一 Hash Tag 并按用例名与短随机串隔离."""
    short_id = f"{request.node.name[:24]}_{uuid.uuid4().hex[:6]}"
    return CaseNamespace(target=target, case_id=short_id)


@pytest.fixture
def bitfield_mode(target: TargetContext) -> str:
    """返回当前配置的 BITFIELD 位序模式 ('msb' 或 'lsb')."""
    return target.config.bitfield_mode
