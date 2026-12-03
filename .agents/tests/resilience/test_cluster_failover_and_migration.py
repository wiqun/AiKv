"""[RF] 集群主节点 SIGKILL 强杀切主恢复与并发写入期在线 SlotMigration 黑盒验证."""

from __future__ import annotations

import threading
import time

import pytest
import redis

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

        def _all_groups_ok() -> bool:
            adm = mc.client(new_nid)
            try:
                return "cluster_state:ok" in str(adm.execute_command("CLUSTER", "INFO"))
            finally:
                adm.close()

        wait_until(
            _all_groups_ok,
            timeout_s=10.0,
            desc="强杀节点后全部 DataGroup 完成重选主",
            on_timeout=mc.dump_diagnostics,
        )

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


@pytest.mark.resilience
@pytest.mark.fault
@pytest.mark.timeout(180)
def test_online_scale_out_3_to_4_and_scale_in_to_3() -> None:
    """Seam S6: 3 节点在线扩容至 4 节点并 REBALANCE, 随后 DRAIN 4 + DELNODE 4 缩容回 3 节点."""
    with ManagedCluster(mode="cluster", node_count=3, data_group_count=6) as mc:
        rc = mc.cluster_client(decode_responses=False)
        seeded_str = {f"{{scale_{i}}}:s": f"val_{i}".encode() for i in range(24)}
        for k, v in seeded_str.items():
            assert rc.set(k, v) is True
        big_val = b"S" * 65536
        assert rc.set("{scale_big}:k", big_val) is True
        assert rc.hset("{scale_h}:k", "f1", "hv1") >= 0
        assert rc.zadd("{scale_z}:k", {"m1": 9.5}) >= 0
        rc.close()

        node4 = mc.spawn_join_node(4)
        adm = mc.client(1)
        assert (
            adm.execute_command(
                "CLUSTER",
                "ADDNODE",
                4,
                f"127.0.0.1:{node4.client_port}",
                f"127.0.0.1:{node4.raft_port}",
            )
            == "OK"
        )

        wait_until(
            lambda: "cluster_known_nodes:4" in str(adm.execute_command("CLUSTER", "INFO")),
            timeout_s=10.0,
            desc="CLUSTER INFO 反映 4 个已知节点",
            on_timeout=mc.dump_diagnostics,
        )
        with pytest.raises(redis.ResponseError):
            adm.execute_command("CLUSTER", "DELNODE", 1)

        stop_ev = threading.Event()
        confirmed: list[tuple[str, str]] = []
        unexpected_errs: list[str] = []

        def writer_fn() -> None:
            wc = mc.cluster_client()
            seq = 0
            try:
                while not stop_ev.is_set() and seq < 120:
                    k, v = f"{{scale_w_{seq % 16}}}:k:{seq}", f"wv_{seq}"
                    try:
                        assert wc.set(k, v) is True
                        confirmed.append((k, v))
                    except (redis.exceptions.TryAgainError, redis.exceptions.ClusterError):
                        pass
                    except Exception as ex:
                        unexpected_errs.append(f"seq={seq}: {ex}")
                    seq += 1
                    time.sleep(0.02)
            finally:
                wc.close()

        wt = threading.Thread(target=writer_fn)
        wt.start()
        try:
            scheduled_out = adm.execute_command("CLUSTER", "REBALANCE")
            assert isinstance(scheduled_out, int) and scheduled_out > 0

            def _balanced_4() -> bool:
                slots = adm.execute_command("CLUSTER", "SLOTS")
                if not slots or sum(int(e[1]) - int(e[0]) + 1 for e in slots) != 16384:
                    return False
                counts: dict[int, int] = {}
                for entry in slots:
                    if len(entry) != 5:
                        return False
                    for ep in entry[2:]:
                        p = int(ep[1])
                        counts[p] = counts.get(p, 0) + 1
                return (
                    len(counts) == 4
                    and node4.client_port in counts
                    and max(counts.values()) - min(counts.values()) <= 1
                )

            wait_until(
                _balanced_4,
                timeout_s=45.0,
                desc="4 节点扩容后 6 个 DataGroup 均保持 RF=3 且副本均衡",
                on_timeout=mc.dump_diagnostics,
            )
        finally:
            stop_ev.set()
            wt.join()

        assert not unexpected_errs, f"unexpected write errors: {unexpected_errs}\n{mc.dump_diagnostics()}"
        assert len(confirmed) > 0

        def _verify_all_data() -> None:
            raw = mc.cluster_client(decode_responses=False)
            try:
                for k, v in seeded_str.items():
                    assert raw.get(k) == v
                assert raw.get("{scale_big}:k") == big_val
                assert raw.hget("{scale_h}:k", "f1") == b"hv1"
                assert float(raw.zscore("{scale_z}:k", "m1")) == 9.5
            finally:
                raw.close()
            rc_chk = mc.cluster_client()
            try:
                for k, v in confirmed:
                    assert rc_chk.get(k) == v
            finally:
                rc_chk.close()

        _verify_all_data()

        scheduled_drain = adm.execute_command("CLUSTER", "REBALANCE", "DRAIN", 4)
        assert isinstance(scheduled_drain, int) and scheduled_drain > 0

        def _drained_3() -> bool:
            slots = adm.execute_command("CLUSTER", "SLOTS")
            if not slots or sum(int(e[1]) - int(e[0]) + 1 for e in slots) != 16384:
                return False
            for entry in slots:
                if len(entry) != 5:
                    return False
                for ep in entry[2:]:
                    if int(ep[1]) == node4.client_port:
                        return False
            return True

        wait_until(
            _drained_3,
            timeout_s=45.0,
            desc="DRAIN 4 后全部槽段归属 1/2/3 且保持 RF=3",
            on_timeout=mc.dump_diagnostics,
        )

        assert adm.execute_command("CLUSTER", "DELNODE", 4) == "OK"
        wait_until(
            lambda: "cluster_known_nodes:3" in str(adm.execute_command("CLUSTER", "INFO")),
            timeout_s=10.0,
            desc="CLUSTER INFO 恢复为 3 个已知节点",
            on_timeout=mc.dump_diagnostics,
        )
        adm.close()

        _verify_all_data()
        mc.assert_nodes_healthy()
