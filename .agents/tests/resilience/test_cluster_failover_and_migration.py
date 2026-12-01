"""[RF] 集群主节点 SIGKILL 强杀切主恢复与并发写入期在线 SlotMigration 黑盒验证."""

from __future__ import annotations

import threading
import time

import pytest
import redis

from common.client import crc16_slot
from common.harness import ManagedCluster


def _wait_new_leader(mc: ManagedCluster, slot: int, dead_nid: int, timeout_s: float = 12.0) -> tuple[int, int]:
    deadline = time.monotonic() + timeout_s
    alive_ids = [nid for nid in mc.specs if nid != dead_nid]
    while time.monotonic() < deadline:
        for nid in alive_ids:
            try:
                lid, port = mc.find_slot_leader(slot, via_node_id=nid)
                if lid != dead_nid:
                    return lid, port
            except Exception:
                pass
        time.sleep(0.1)
    raise AssertionError(f"slot {slot} did not elect new leader after node {dead_nid} died")


@pytest.mark.resilience
@pytest.mark.fault
def test_sigkill_leader_failover_and_readonly_catchup() -> None:
    """强杀目标 Slot 主节点, 验证自动切主继续读写, 重启后 READONLY 追平增量且日志无帧错位."""
    with ManagedCluster(mode="cluster", node_count=3) as mc:
        tag = "{rf_kill_01}"
        k_str, k_hash, k_zset, k_after = f"{tag}:s", f"{tag}:h", f"{tag}:z", f"{tag}:after"
        slot = crc16_slot(k_str)

        rc = mc.cluster_client()
        rc.set(k_str, "before_kill")
        rc.hset(k_hash, "f1", "hv1")
        rc.zadd(k_zset, {"m1": 7.5})
        rc.close()

        dead_nid, _ = mc.find_slot_leader(slot)
        mc.kill_node(dead_nid)

        new_nid, new_port = _wait_new_leader(mc, slot, dead_nid)
        assert new_nid != dead_nid

        rc2 = mc.cluster_client(node_id=new_nid)
        deadline = time.monotonic() + 8.0
        while time.monotonic() < deadline:
            try:
                assert rc2.get(k_str) == "before_kill"
                assert rc2.hget(k_hash, "f1") == "hv1"
                assert float(rc2.zscore(k_zset, "m1")) == 7.5
                assert rc2.set(k_after, "after_kill") is True
                break
            except Exception:
                time.sleep(0.1)
        else:
            raise AssertionError("failover cluster failed to read/write within timeout")
        rc2.close()

        mc.restart_node(dead_nid)
        ro = mc.client(dead_nid)
        assert ro.execute_command("READONLY") is True
        catchup_deadline = time.monotonic() + 10.0
        while time.monotonic() < catchup_deadline:
            try:
                if ro.get(k_after) == "after_kill":
                    break
            except Exception:
                pass
            time.sleep(0.1)
        else:
            raise AssertionError("restarted node did not catch up via READONLY")
        ro.close()

        for nid, (_, frame_errs, timeouts) in mc.node_log_stats().items():
            assert frame_errs == 0, f"node {nid} had frame_errs={frame_errs}"
            assert timeouts == 0, f"node {nid} had rpc_timeouts={timeouts}"


@pytest.mark.resilience
@pytest.mark.fault
def test_online_slot_migration_under_concurrent_writes() -> None:
    """并发写入期执行 CLUSTER MIGRATE, 验证切主, 多类型数据完整, 零丢写与日志零错误."""
    with ManagedCluster(mode="cluster", node_count=3) as mc:
        adm = mc.client(1)
        slots_info = adm.execute_command("CLUSTER", "SLOTS")
        src_slot = int(slots_info[0][0])
        src_port = int(slots_info[0][2][1])
        dst_entry = next(e for e in slots_info if int(e[2][1]) != src_port)
        dst_port = int(dst_entry[2][1])
        dst_node_id = dst_entry[2][2]

        tag = next(f"{{rf_mig_{i}}}" for i in range(100000) if crc16_slot(f"{{rf_mig_{i}}}:k") == src_slot)
        other_tag = f"{{rf_other_{src_slot + 1}}}"
        big_val = "M" * 6144

        rc = mc.cluster_client()
        rc.set(f"{tag}:str", "hello_mig")
        rc.set(f"{tag}:big", big_val)
        rc.hset(f"{tag}:h", "f1", "hv1")
        rc.zadd(f"{tag}:z", {"m1": 12.5})
        rc.eval("return redis.call('SET', KEYS[1], ARGV[1])", 1, f"{tag}:lua", "luav")
        rc.set(f"{other_tag}:keep", "isolated")
        rc.close()

        stop_ev = threading.Event()
        confirmed: list[tuple[str, str]] = []
        errors: list[str] = []

        def writer_fn() -> None:
            wc = mc.cluster_client()
            seq = 0
            while not stop_ev.is_set() and seq < 50:
                k, v = f"{tag}:conc:{seq}", f"cv_{seq}"
                try:
                    assert wc.set(k, v) is True
                    confirmed.append((k, v))
                except Exception as ex:
                    errors.append(f"seq={seq}: {ex}")
                seq += 1
                time.sleep(0.01)
            wc.close()

        wt = threading.Thread(target=writer_fn)
        wt.start()
        try:
            time.sleep(0.05)
            assert adm.execute_command("CLUSTER", "MIGRATE", src_slot, dst_node_id) in ("OK", True)
            assert "migration_completed:1" in str(adm.execute_command("CLUSTER", "MIGRATION", "STATUS"))
        finally:
            stop_ev.set()
            wt.join()
        assert not errors, f"concurrent write errors: {errors}"
        assert len(confirmed) > 0

        _, new_port = mc.find_slot_leader(src_slot)
        assert new_port == dst_port
        adm.close()

        rc2 = mc.cluster_client()
        assert rc2.get(f"{tag}:str") == "hello_mig"
        assert rc2.get(f"{tag}:big") == big_val
        assert rc2.hget(f"{tag}:h", "f1") == "hv1"
        assert float(rc2.zscore(f"{tag}:z", "m1")) == 12.5
        assert rc2.get(f"{tag}:lua") == "luav"
        assert rc2.get(f"{other_tag}:keep") == "isolated"
        for k, v in confirmed:
            assert rc2.get(k) == v
        rc2.close()

        for nid, (_, frame_errs, timeouts) in mc.node_log_stats().items():
            assert frame_errs == 0, f"node {nid} had frame_errs={frame_errs}"
            assert timeouts == 0, f"node {nid} had rpc_timeouts={timeouts}"
