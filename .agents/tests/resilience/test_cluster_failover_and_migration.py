"""[RF] 集群主节点 SIGKILL 强杀切主恢复与并发写入期在线 SlotMigration 黑盒验证."""

from __future__ import annotations

import threading
import time

import pytest

from common.adapters import ManagedCluster
from common.target import crc16_slot, wait_until


def _seed_migration_payloads(
    rc: object, tag: str, other_tag: str, big_val: bytes, sparse_off: int
) -> None:
    rc.set(f"{tag}:str", b"hello_mig")
    rc.set(f"{tag}:big", big_val)
    rc.setrange(f"{tag}:sparse", sparse_off, b"123456789012")
    rc.hset(f"{tag}:h", "f1", "hv1")
    rc.zadd(f"{tag}:z", {"m1": 12.5})
    rc.eval("return redis.call('SET', KEYS[1], ARGV[1])", 1, f"{tag}:lua", "luav")
    rc.set(f"{other_tag}:keep", b"isolated")


@pytest.mark.resilience
@pytest.mark.fault
@pytest.mark.timeout(120)
def test_sigkill_leader_failover_and_readonly_catchup() -> None:
    """强杀目标 Slot 主节点, 验证自动切主继续读写, 重启后 READONLY 追平增量."""
    with ManagedCluster(mode="cluster", node_count=3) as mc:
        tag = "{rf_kill_01}"
        k_str, k_hash, k_zset, k_after = f"{tag}:s", f"{tag}:h", f"{tag}:z", f"{tag}:after"
        slot = crc16_slot(k_str)

        rc = mc.cluster_client()

        def _seed_initial() -> bool:
            assert rc.set(k_str, "before_kill") is True
            assert rc.hset(k_hash, "f1", "hv1") >= 0
            assert rc.zadd(k_zset, {"m1": 7.5}) >= 0
            return True

        wait_until(
            _seed_initial,
            timeout_s=10.0,
            desc="集群初始写入多数派就绪",
            on_timeout=mc.dump_diagnostics,
        )
        rc.close()

        dead_nid, _ = mc.find_slot_leader(slot)
        mc.kill_node(dead_nid)

        new_nid, _ = mc.wait_new_leader(slot, dead_nid)
        assert new_nid != dead_nid
        mc.assert_nodes_healthy(excluded={dead_nid})

        rc2 = mc.cluster_client(node_id=new_nid)

        def _failover_rw() -> bool:
            assert rc2.get(k_str) == "before_kill"
            assert rc2.hget(k_hash, "f1") == "hv1"
            assert float(rc2.zscore(k_zset, "m1")) == 7.5
            assert rc2.set(k_after, "after_kill") is True
            return True

        wait_until(
            _failover_rw,
            timeout_s=10.0,
            desc="failover 后读写恢复",
            on_timeout=mc.dump_diagnostics,
        )
        rc2.close()

        mc.restart_node(dead_nid)
        mc.wait_readonly_value(dead_nid, k_after, "after_kill")
        mc.assert_nodes_healthy()


@pytest.mark.resilience
@pytest.mark.fault
@pytest.mark.timeout(120)
def test_online_slot_migration_under_concurrent_writes() -> None:
    """并发写入期执行 CLUSTER MIGRATE, 验证切主, 64 KiB/1.5 MiB ChunkedString 与多类型零丢写."""
    with ManagedCluster(mode="cluster", node_count=3) as mc:
        adm = mc.client(1)
        slots_info = adm.execute_command("CLUSTER", "SLOTS")
        src_slot = int(slots_info[0][0])
        src_port = int(slots_info[0][2][1])
        dst_entry = next(e for e in slots_info if int(e[2][1]) != src_port)
        dst_port = int(dst_entry[2][1])
        dst_node_id = dst_entry[2][2]

        tag = next(
            f"{{rf_mig_{i}}}" for i in range(100000) if crc16_slot(f"{{rf_mig_{i}}}:k") == src_slot
        )
        other_tag = f"{{rf_other_{src_slot + 1}}}"
        big_val = b"M" * 65536
        sparse_off = 1_572_864 - 12

        rc = mc.cluster_client(decode_responses=False)
        _seed_migration_payloads(rc, tag, other_tag, big_val, sparse_off)
        rc.close()

        stop_ev = threading.Event()
        confirmed: list[tuple[str, str]] = []
        errors: list[str] = []

        def writer_fn() -> None:
            wc = mc.cluster_client()
            seq = 0
            try:
                while not stop_ev.is_set() and seq < 50:
                    k, v = f"{tag}:conc:{seq}", f"cv_{seq}"
                    try:
                        assert wc.set(k, v) is True
                        confirmed.append((k, v))
                    except Exception as ex:
                        errors.append(f"seq={seq}: {ex}")
                    seq += 1
                    time.sleep(0.01)
            finally:
                wc.close()

        wt = threading.Thread(target=writer_fn)
        wt.start()
        try:
            time.sleep(0.05)
            assert adm.execute_command("CLUSTER", "MIGRATE", src_slot, dst_node_id) in ("OK", True)
            assert "migration_completed:1" in str(
                adm.execute_command("CLUSTER", "MIGRATION", "STATUS")
            )
        finally:
            stop_ev.set()
            wt.join()

        assert not errors, f"concurrent write errors: {errors}\n{mc.dump_diagnostics()}"
        assert len(confirmed) > 0

        _, new_port = mc.find_slot_leader(src_slot)
        assert new_port == dst_port
        adm.close()

        raw_rc2 = mc.cluster_client(decode_responses=False)
        assert raw_rc2.get(f"{tag}:str") == b"hello_mig"
        assert raw_rc2.get(f"{tag}:big") == big_val
        assert raw_rc2.getrange(f"{tag}:sparse", sparse_off, 1_572_864 - 1) == b"123456789012"
        assert raw_rc2.hget(f"{tag}:h", "f1") == b"hv1"
        assert float(raw_rc2.zscore(f"{tag}:z", "m1")) == 12.5
        assert raw_rc2.get(f"{tag}:lua") == b"luav"
        assert raw_rc2.get(f"{other_tag}:keep") == b"isolated"
        raw_rc2.close()

        rc2 = mc.cluster_client()
        for k, v in confirmed:
            assert rc2.get(k) == v
        rc2.close()
        mc.assert_nodes_healthy()
