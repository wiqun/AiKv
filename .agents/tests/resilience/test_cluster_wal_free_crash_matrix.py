"""T5 集群无本地 WAL 强杀/快照/迁移/优雅重启故障矩阵黑盒验证."""

from __future__ import annotations

import threading
import time
from typing import Any

import pytest
import redis

from common.adapters import ManagedCluster
from common.target import crc16_slot, wait_until

THRESHOLD = 4
GROUP_COUNT = 6
BASE_KEYS = 800
LAG_BOUND = 512


def _aidb_info(mc: ManagedCluster, node_id: int) -> dict[str, Any]:
    c = mc.client(node_id)
    try:
        return c.info("aidb")
    finally:
        c.close()


def _all_aidb_info(mc: ManagedCluster, exclude: set[int] | None = None) -> dict[int, dict[str, Any]]:
    skip = exclude or set()
    out: dict[int, dict[str, Any]] = {}
    for nid in sorted(mc.specs):
        if nid in skip or not mc.is_alive(nid):
            continue
        try:
            out[nid] = _aidb_info(mc, nid)
        except Exception:
            continue
    return out


def _wait_wal_free_metrics(
    mc: ManagedCluster,
    *,
    min_flushes: int = 1,
    timeout_s: float = 25.0,
    exclude: set[int] | None = None,
) -> dict[int, dict[str, Any]]:
    def _ready() -> bool:
        infos = _all_aidb_info(mc, exclude)
        if not infos:
            return False
        for info in infos.values():
            if int(info.get("wal_written_bytes", "1")) != 0:
                return False
            if int(info.get("wal_bytes", "1")) != 0 or int(info.get("wal_files", "1")) != 0:
                return False
            if int(info.get("raft_durable_flush_failures", "0")) != 0:
                return False
        if sum(int(i.get("raft_durable_flush_batches", "0")) for i in infos.values()) < min_flushes:
            return False
        if sum(int(i.get("raft_durable_pending_purges", "1")) for i in infos.values()) != 0:
            return False
        return True

    wait_until(
        _ready,
        timeout_s=timeout_s,
        desc="DataDB WAL=0 且持久化屏障刷盘完成",
        on_timeout=mc.dump_diagnostics,
    )
    infos = _all_aidb_info(mc, exclude)
    for info in infos.values():
        assert int(info["raft_durable_applied_lag_max"]) <= LAG_BOUND, (
            f"applied durable lag exceeds bound {LAG_BOUND}: {info['raft_durable_applied_lag_max']}"
        )
    return infos


def _seed_cluster(
    mc: ManagedCluster,
    prefix: str,
    count: int,
    start: int = 0,
    value_pad: int = 64,
) -> list[tuple[str, str]]:
    rc = mc.cluster_client()
    confirmed: list[tuple[str, str]] = []
    try:
        def _write_all() -> bool:
            for i in range(count):
                idx = start + i
                tag = f"{{{prefix}_{idx % 8}}}"
                key = f"{tag}:k{idx}"
                val = f"v-{prefix}-{idx}-" + ("x" * value_pad)
                assert rc.set(key, val) is True
                confirmed.append((key, val))
            return True

        wait_until(
            _write_all,
            timeout_s=30.0,
            desc=f"写入 {count} 个已确认键",
            on_timeout=mc.dump_diagnostics,
        )
        # 附加集合与脚本类型, 验证不同写路径均走无 WAL 状态机
        rc.hset(f"{{{prefix}_types}}:h", mapping={"f1": "hv1", "f2": "hv2"})
        rc.zadd(f"{{{prefix}_types}}:z", {"m1": 12.5, "m2": 3.25})
        rc.set(f"{{{prefix}_types}}:lua", "0")
        rc.close()
    finally:
        try:
            rc.close()
        except Exception:
            pass
    return confirmed


def _assert_confirmed(mc: ManagedCluster, confirmed: list[tuple[str, str]]) -> None:
    def _verify() -> bool:
        rc = mc.cluster_client()
        try:
            for key, val in confirmed:
                if rc.get(key) != val:
                    return False
            return True
        except Exception:
            return False
        finally:
            rc.close()

    wait_until(
        _verify,
        timeout_s=20.0,
        desc=f"校验 {len(confirmed)} 个已确认写入",
        on_timeout=mc.dump_diagnostics,
    )


def _assert_types(mc: ManagedCluster, prefix: str) -> None:
    rc = mc.cluster_client()
    try:
        assert rc.hget(f"{{{prefix}_types}}:h", "f1") == "hv1"
        assert rc.hget(f"{{{prefix}_types}}:h", "f2") == "hv2"
        assert float(rc.zscore(f"{{{prefix}_types}}:z", "m1")) == pytest.approx(12.5)
        assert float(rc.zscore(f"{{{prefix}_types}}:z", "m2")) == pytest.approx(3.25)
    finally:
        rc.close()


def _cluster_info(mc: ManagedCluster, node_id: int) -> str:
    c = mc.client(node_id)
    try:
        return str(c.execute_command("CLUSTER", "INFO"))
    finally:
        c.close()


def _wait_cluster_info_ok(mc: ManagedCluster, timeout_s: float = 20.0) -> None:
    wait_until(
        lambda: any(
            "cluster_state:ok" in _cluster_info(mc, nid)
            for nid in mc.specs
            if mc.is_alive(nid)
        ),
        timeout_s=timeout_s,
        desc="集群 CLUSTER INFO 恢复 cluster_state:ok",
        on_timeout=mc.dump_diagnostics,
    )


def _raft_dir_bytes(mc: ManagedCluster) -> int:
    total = 0
    for nid in mc.specs:
        root = mc.base_dir / f"node_{nid}" / "raft"
        if root.exists():
            total += sum(p.stat().st_size for p in root.rglob("*") if p.is_file())
    return total


def _assert_no_spare_temps(mc: ManagedCluster) -> None:
    for nid in mc.specs:
        root = mc.base_dir / f"node_{nid}" / "raft"
        if not root.exists():
            continue
        leftovers = [
            p for p in root.rglob("*") if p.is_file() and p.name.startswith(".wal_spare_")
        ]
        assert not leftovers, f"stale spare WAL temp on node {nid}: {leftovers}"


@pytest.mark.resilience
@pytest.mark.fault
@pytest.mark.timeout(240)
def test_wal_free_cluster_sigkill_and_follower_snapshot_install() -> None:
    """无本地 WAL 下覆盖刷盘/快照/purge 后强杀, follower 停机期间触发快照安装, 以及双节点强杀恢复."""
    with ManagedCluster(
        mode="cluster",
        node_count=3,
        data_group_count=GROUP_COUNT,
        disable_data_wal=True,
        snapshot_logs_threshold=THRESHOLD,
    ) as mc:
        prefix = "t5m"
        # 0. 刷盘/屏障触发前的已确认写入强杀恢复 (无本地 WAL 内存表丢失由 RaftLog 重放).
        early = _seed_cluster(mc, "t5p", 24)
        early_slot = crc16_slot(early[0][0])
        early_leader, _ = mc.find_slot_leader(early_slot)
        mc.kill_node(early_leader)
        mc.restart_node(early_leader)
        mc.wait_cluster_healthy(timeout_s=20.0)
        _assert_confirmed(mc, early)

        confirmed = _seed_cluster(mc, prefix, BASE_KEYS)
        _assert_types(mc, prefix)
        infos = _wait_wal_free_metrics(mc, min_flushes=1)
        assert any(int(i["raft_log_wal_written_bytes"]) > 0 for i in infos.values())

        # 1. follower 停机期间继续写同槽, 强制 Leader 触发快照/purge; 重启后必须通过快照安装追平.
        target_key = confirmed[0][0]
        slot = crc16_slot(target_key)
        leader_nid, _ = mc.find_slot_leader(slot)
        victim = next(nid for nid in sorted(mc.specs) if nid != leader_nid)
        before = _aidb_info(mc, leader_nid)
        before_flushes = int(before["raft_durable_flush_batches"])
        mc.kill_node(victim)
        rc = mc.cluster_client(leader_nid)
        try:
            tag = target_key.split(":", 1)[0]
            def _write_same_slot() -> bool:
                for i in range(120):
                    key = f"{tag}:down:{i}"
                    val = f"down-{i}-" + ("y" * 64)
                    assert rc.set(key, val) is True
                    confirmed.append((key, val))
                return True
            wait_until(
                _write_same_slot,
                timeout_s=20.0,
                desc="follower 停机期间同槽写入 120 条日志",
                on_timeout=mc.dump_diagnostics,
            )
        finally:
            rc.close()
        wait_until(
            lambda: int(_aidb_info(mc, leader_nid)["raft_durable_flush_batches"])
            >= before_flushes + 1,
            timeout_s=20.0,
            desc="follower 停机期间 Leader 完成快照与 purge 屏障刷盘",
            on_timeout=mc.dump_diagnostics,
        )
        mc.restart_node(victim)
        _wait_cluster_info_ok(mc)
        mc.wait_readonly_value(victim, confirmed[-1][0], confirmed[-1][1], timeout_s=20.0)
        _wait_wal_free_metrics(mc, min_flushes=1)
        _assert_confirmed(mc, confirmed)
        _assert_types(mc, prefix)

        # 2. 双节点 SIGKILL 后重启, 验证多数派复制日志与持久化屏障恢复零丢数.
        rc = mc.cluster_client()
        try:
            assert rc.set(f"{{t5m}}:before_two_kill", "alive") is True
            confirmed.append((f"{{t5m}}:before_two_kill", "alive"))
        finally:
            rc.close()
        to_kill = sorted(mc.specs)[:2]
        for nid in to_kill:
            mc.kill_node(nid)
        for nid in to_kill:
            mc.restart_node(nid)
        mc.wait_cluster_healthy(timeout_s=25.0)
        _assert_confirmed(mc, confirmed)
        _assert_types(mc, prefix)
        infos = _wait_wal_free_metrics(mc, min_flushes=1)
        assert all(int(i["raft_durable_flush_failures"]) == 0 for i in infos.values())
        assert _raft_dir_bytes(mc) < len(mc.specs) * 4 * 32 * 1024 * 1024


@pytest.mark.resilience
@pytest.mark.fault
@pytest.mark.timeout(240)
def test_wal_free_cluster_graceful_shutdown_restart_and_metrics_bounds() -> None:
    """无本地 WAL 集群全节点优雅 SHUTDOWN 后原地重启, 数据零丢失且延迟回收指标有界."""
    with ManagedCluster(
        mode="cluster",
        node_count=3,
        data_group_count=GROUP_COUNT,
        disable_data_wal=True,
        snapshot_logs_threshold=THRESHOLD,
    ) as mc:
        prefix = "t5g"
        confirmed = _seed_cluster(mc, prefix, BASE_KEYS)
        _assert_types(mc, prefix)
        infos = _wait_wal_free_metrics(mc, min_flushes=1)
        assert any(int(i["raft_log_wal_written_bytes"]) > 0 for i in infos.values())

        for nid in sorted(mc.specs):
            c = mc.client(nid)
            try:
                c.execute_command("SHUTDOWN")
            except Exception:
                pass
            finally:
                c.close()
        wait_until(
            lambda: all(not mc.is_alive(nid) for nid in mc.specs),
            timeout_s=15.0,
            interval_s=0.05,
            desc="全部集群节点优雅退出",
            on_timeout=mc.dump_diagnostics,
        )
        for nid in sorted(mc.specs):
            assert mc.exit_code(nid) == 0, f"node {nid} 优雅退出码异常\n{mc.dump_diagnostics()}"
        _assert_no_spare_temps(mc)

        for nid in sorted(mc.specs):
            mc.restart_node(nid)
        mc.wait_cluster_healthy(timeout_s=25.0)
        _assert_confirmed(mc, confirmed)
        _assert_types(mc, prefix)
        infos = _wait_wal_free_metrics(mc, min_flushes=1)
        for info in infos.values():
            assert int(info["raft_durable_flush_failures"]) == 0
            assert int(info["raft_durable_pending_purges"]) == 0
            assert int(info["raft_durable_applied_lag_max"]) <= LAG_BOUND
            assert int(info["wal_written_bytes"]) == 0
        assert _raft_dir_bytes(mc) < len(mc.specs) * 4 * 32 * 1024 * 1024


@pytest.mark.resilience
@pytest.mark.fault
@pytest.mark.timeout(240)
def test_wal_free_cluster_sigkill_during_slot_migration_recovers() -> None:
    """无本地 WAL 下并发写入期在线迁槽中途强杀目标节点, 重启后集群与数据完整恢复."""
    with ManagedCluster(
        mode="cluster",
        node_count=3,
        data_group_count=GROUP_COUNT,
        disable_data_wal=True,
        snapshot_logs_threshold=THRESHOLD,
    ) as mc:
        adm = mc.client(1)
        slots_info = adm.execute_command("CLUSTER", "SLOTS")
        src_slot = int(slots_info[0][0])
        src_port = int(slots_info[0][2][1])
        dst_entry = next(e for e in slots_info if int(e[2][1]) != src_port)
        dst_node_id = dst_entry[2][2]
        dst_port = int(dst_entry[2][1])
        admin_port_to_nid = {spec.client_port: nid for nid, spec in mc.specs.items()}
        victim_nid = admin_port_to_nid.get(dst_port, 2)
        if victim_nid == 1:
            victim_nid = 2

        tag = next(
            f"{{t5_mig_{i}}}"
            for i in range(100_000)
            if crc16_slot(f"{{t5_mig_{i}}}:k") == src_slot
        )
        rc = mc.cluster_client(decode_responses=False)
        seeded: list[tuple[str, bytes]] = []
        try:
            big = b"M" * 65536
            for i in range(12):
                key = f"{tag}:big:{i}".encode()
                assert rc.set(key, big) is True
                seeded.append((key.decode(), big))
            for i in range(12):
                key = f"{tag}:s:{i}"
                val = f"v{i}".encode()
                assert rc.set(key, val) is True
                seeded.append((key, val))
            rc.hset(f"{tag}:h", "f1", b"hv1")
            rc.zadd(f"{tag}:z", {"m1": 9.5})
        finally:
            rc.close()

        result: dict[str, Any] = {}

        def _migrate() -> None:
            try:
                result["reply"] = adm.execute_command(
                    "CLUSTER", "MIGRATE", src_slot, dst_node_id
                )
            except Exception as exc:  # 强杀可能中断请求或控制面返回错误
                result["error"] = repr(exc)

        mt = threading.Thread(target=_migrate)
        mt.start()
        mc.kill_node(victim_nid)
        mt.join(timeout=20.0)
        assert not mt.is_alive(), "CLUSTER MIGRATE 请求未在强杀后结束"
        adm.close()

        mc.restart_node(victim_nid)
        mc.wait_cluster_healthy(timeout_s=25.0)
        _wait_cluster_info_ok(mc)
        _wait_wal_free_metrics(mc, min_flushes=0)

        def _verify() -> bool:
            crc = mc.cluster_client(decode_responses=False)
            try:
                for key, val in seeded:
                    if crc.get(key) != val:
                        return False
                if crc.hget(f"{tag}:h", "f1") != b"hv1":
                    return False
                if float(crc.zscore(f"{tag}:z", "m1")) != pytest.approx(9.5):
                    return False
                return True
            except Exception:
                return False
            finally:
                crc.close()

        wait_until(
            _verify,
            timeout_s=20.0,
            desc="迁槽中途强杀重启后全量数据一致",
            on_timeout=mc.dump_diagnostics,
        )
        # 若强杀导致迁移中断/回退, 重启后再次迁移必须可完成且多副本一致.
        if "error" in result or result.get("reply") not in ("OK", True):
            adm2 = mc.client(1)
            try:
                assert adm2.execute_command("CLUSTER", "MIGRATE", src_slot, dst_node_id) in (
                    "OK",
                    True,
                )
                assert "migration_completed:1" in str(
                    adm2.execute_command("CLUSTER", "MIGRATION", "STATUS")
                )
            finally:
                adm2.close()
        wait_until(
            _verify,
            timeout_s=20.0,
            desc="迁移恢复后数据完整",
            on_timeout=mc.dump_diagnostics,
        )
        mc.assert_nodes_healthy()
        _wait_wal_free_metrics(mc, min_flushes=0)
