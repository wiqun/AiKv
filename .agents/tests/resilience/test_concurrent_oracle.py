"""[RS] 多线程共享热键竞争与分区 GoldenOracle 重启一致性校验."""

from __future__ import annotations

import os
import random
from concurrent.futures import ThreadPoolExecutor
from typing import Any

import pytest

from common.adapters import ManagedCluster
from common.target import as_dict, wait_until

_HOT_LUA = """
redis.call('INCR', KEYS[1])
redis.call('HINCRBY', KEYS[2], 'lua_cnt', 1)
return 1
"""


def _run_partition_oracle(
    client_fn: Any,
    seed: int,
    ops_per_thread: int,
    threads: int,
    keys_per_thread: int,
    prefix: str,
) -> tuple[dict[str, str], dict[str, dict[str, str]], dict[str, dict[str, float]], dict[str, set[str]]]:
    expected_str: dict[str, str] = {}
    expected_hash: dict[str, dict[str, str]] = {}
    expected_zset: dict[str, dict[str, float]] = {}
    expected_set: dict[str, set[str]] = {}

    def worker(tid: int) -> None:
        rng = random.Random(seed + tid * 997)
        c = client_fn()
        try:
            for step in range(ops_per_thread):
                idx = rng.randrange(keys_per_thread)
                tag = f"{{{prefix}_{tid}_{idx}}}"
                sk, hk, zk, stk = f"{tag}:s", f"{tag}:h", f"{tag}:z", f"{tag}:set"
                kind = rng.randrange(8)
                if kind == 0:
                    val = f"v_{step}_{rng.randrange(1000)}"
                    c.set(sk, val)
                    expected_str[sk] = val
                elif kind == 1:
                    c.delete(sk)
                    expected_str.pop(sk, None)
                elif kind == 2:
                    f, v = f"f{rng.randrange(4)}", f"hv_{step}"
                    c.hset(hk, f, v)
                    expected_hash.setdefault(hk, {})[f] = v
                elif kind == 3:
                    f = f"f{rng.randrange(4)}"
                    c.hdel(hk, f)
                    if hk in expected_hash:
                        expected_hash[hk].pop(f, None)
                        if not expected_hash[hk]:
                            expected_hash.pop(hk, None)
                elif kind == 4:
                    m, score = f"m{rng.randrange(4)}", float(rng.randrange(-50, 200))
                    c.zadd(zk, {m: score})
                    expected_zset.setdefault(zk, {})[m] = score
                elif kind == 5:
                    m = f"m{rng.randrange(4)}"
                    c.zrem(zk, m)
                    if zk in expected_zset:
                        expected_zset[zk].pop(m, None)
                        if not expected_zset[zk]:
                            expected_zset.pop(zk, None)
                elif kind == 6:
                    m = f"sm{rng.randrange(5)}"
                    c.sadd(stk, m)
                    expected_set.setdefault(stk, set()).add(m)
                else:
                    m = f"sm{rng.randrange(5)}"
                    c.srem(stk, m)
                    if stk in expected_set:
                        expected_set[stk].discard(m)
                        if not expected_set[stk]:
                            expected_set.pop(stk, None)
        finally:
            c.close()

    with ThreadPoolExecutor(max_workers=threads) as pool:
        list(pool.map(worker, range(threads)))
    return expected_str, expected_hash, expected_zset, expected_set


def _verify_partition_oracle(
    rc: Any,
    threads: int,
    keys_per_thread: int,
    prefix: str,
    expected_str: dict[str, str],
    expected_hash: dict[str, dict[str, str]],
    expected_zset: dict[str, dict[str, float]],
    expected_set: dict[str, set[str]],
) -> None:
    for tid in range(threads):
        for idx in range(keys_per_thread):
            tag = f"{{{prefix}_{tid}_{idx}}}"
            sk, hk, zk, stk = f"{tag}:s", f"{tag}:h", f"{tag}:z", f"{tag}:set"
            assert rc.get(sk) == expected_str.get(sk)
            assert as_dict(rc.hgetall(hk)) == expected_hash.get(hk, {})
            got_z = {m: float(rc.zscore(zk, m)) for m in rc.zrange(zk, 0, -1)}
            assert got_z == expected_zset.get(zk, {})
            assert set(rc.smembers(stk)) == expected_set.get(stk, set())


def _run_hot_key_contention(client_fn: Any, tag: str, threads: int, iters: int) -> None:
    def worker(tid: int) -> None:
        c = client_fn()
        try:
            for i in range(iters):
                c.incr(f"{tag}:cnt")
                c.hincrby(f"{tag}:h", "sum", 2)
                c.zincrby(f"{tag}:z", 1.5, "hot_m")
                c.sadd(f"{tag}:s", f"t{tid}_{i}")
                c.rpush(f"{tag}:l", f"t{tid}_{i}")
                c.eval(_HOT_LUA, 2, f"{tag}:lua_cnt", f"{tag}:h")
        finally:
            c.close()

    with ThreadPoolExecutor(max_workers=threads) as pool:
        list(pool.map(worker, range(threads)))


def _assert_hot_key_invariants(rc: Any, tag: str, threads: int, iters: int) -> None:
    total = threads * iters
    assert int(rc.get(f"{tag}:cnt")) == total
    assert int(rc.get(f"{tag}:lua_cnt")) == total
    assert int(rc.hget(f"{tag}:h", "sum")) == total * 2
    assert int(rc.hget(f"{tag}:h", "lua_cnt")) == total
    assert float(rc.zscore(f"{tag}:z", "hot_m")) == pytest.approx(total * 1.5)
    assert rc.scard(f"{tag}:s") == total
    assert rc.llen(f"{tag}:l") == total


@pytest.mark.resilience
@pytest.mark.sim
@pytest.mark.timeout(120)
def test_concurrent_hot_key_and_oracle_standalone_sigkill() -> None:
    """单机 sync_wal=true 下多线程共享热键竞争 + 分区 GoldenOracle + SIGKILL 重启校验."""
    seed = int(os.getenv("AIKV_ORACLE_SEED", "0xA1002026"), 0)
    ops = int(os.getenv("AIKV_ORACLE_OPS", "120"))
    threads = 4
    keys_per_thread = 6
    hot_iters = 25
    hot_tag = "{rs_hot_sa}"

    with ManagedCluster(mode="standalone", sync_wal=True) as mc:
        c = mc.client(1)
        c.set(f"{hot_tag}:chunked", "C" * 40960)
        c.close()

        _run_hot_key_contention(lambda: mc.client(1), hot_tag, threads, hot_iters)
        exp_s, exp_h, exp_z, exp_set = _run_partition_oracle(
            lambda: mc.client(1), seed, ops, threads, keys_per_thread, "ora_sa"
        )

        mc.kill_node(1)
        mc.restart_node(1)
        mc.assert_nodes_healthy()

        rc = mc.client(1)
        assert rc.get(f"{hot_tag}:chunked") == "C" * 40960
        _assert_hot_key_invariants(rc, hot_tag, threads, hot_iters)
        _verify_partition_oracle(rc, threads, keys_per_thread, "ora_sa", exp_s, exp_h, exp_z, exp_set)
        rc.close()


@pytest.mark.resilience
@pytest.mark.sim
@pytest.mark.timeout(120)
def test_concurrent_hot_key_and_oracle_cluster() -> None:
    """3 节点集群下多线程共享热键竞争 + 分区 GoldenOracle + 节点重启恢复校验."""
    seed = int(os.getenv("AIKV_ORACLE_SEED", "0xA1002026"), 0)
    ops = int(os.getenv("AIKV_ORACLE_OPS", "80"))
    threads = 4
    keys_per_thread = 4
    hot_iters = 20
    hot_tag = "{rs_hot_clu}"

    with ManagedCluster(mode="cluster", node_count=3) as mc:
        probe = mc.cluster_client()
        wait_until(
            lambda: bool(probe.set(f"{hot_tag}:probe", "ok") and probe.delete(f"{hot_tag}:probe") == 1),
            timeout_s=10.0,
            desc="集群多数派写入就绪",
            on_timeout=mc.dump_diagnostics,
        )
        probe.close()
        _run_hot_key_contention(lambda: mc.cluster_client(), hot_tag, threads, hot_iters)
        exp_s, exp_h, exp_z, exp_set = _run_partition_oracle(
            lambda: mc.cluster_client(), seed, ops, threads, keys_per_thread, "ora_clu"
        )

        mc.restart_node(2)
        mc.assert_nodes_healthy()

        def _verify_cluster_after_restart() -> bool:
            rc = mc.cluster_client()
            try:
                _assert_hot_key_invariants(rc, hot_tag, threads, hot_iters)
                _verify_partition_oracle(
                    rc, threads, keys_per_thread, "ora_clu", exp_s, exp_h, exp_z, exp_set
                )
                return True
            finally:
                rc.close()

        wait_until(
            _verify_cluster_after_restart,
            timeout_s=12.0,
            desc="集群节点重启后全量校验",
            on_timeout=mc.dump_diagnostics,
        )
