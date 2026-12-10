"""切片 3 TDD 测试: 场景配置加载, 集群 HashTag 改写与 Seeding 命令生成."""

from __future__ import annotations

from pathlib import Path

from benchmark.workloads import load_profile, rewrite_cmd_for_cluster, varying_payload


def test_varying_payload_and_cluster_rewrite() -> None:
    p = varying_payload(64, "x")
    assert len(p) == 64
    assert p.endswith("{id}")

    tpl = ("SET", "{prefix}:str:{id}", "val")
    assert rewrite_cmd_for_cluster(tpl) == ("SET", "{tag}:{prefix}:str:{id}", "val")

    eval_tpl = ("EVALSHA", "{lua_sha}", "1", "{prefix}:lua:{id}")
    assert rewrite_cmd_for_cluster(eval_tpl) == ("EVALSHA", "{lua_sha}", "1", "{tag}:{prefix}:lua:{id}")


def test_load_profiles_smoke_generic_business() -> None:
    profiles_dir = Path(__file__).resolve().parents[1] / "profiles"
    smoke = load_profile(profiles_dir / "smoke.toml")
    generic = load_profile(profiles_dir / "generic.toml")
    business = load_profile(profiles_dir / "business.toml")
    assert len(smoke) >= 2
    assert any(s.id == "mixed_rw_80_20" for s in generic)
    assert any(s.id == "atom_exec_p1" for s in business)
    assert any(s.id == "evalsha_heavy_p1" for s in business)
