"""[RS] 多线程并发随机状态机与重启一致性校验 (GoldenOracle)."""

from __future__ import annotations

import os
import random
from concurrent.futures import ThreadPoolExecutor

import pytest

from common.client import as_dict
from common.harness import ManagedCluster


@pytest.mark.resilience
@pytest.mark.sim
def test_concurrent_random_oracle_and_restart() -> None:
    """按固定随机种子并发执行多类型写删操作并对照参考模型, 重启后校验 100% 状态一致."""
    seed = int(os.getenv("AIKV_ORACLE_SEED", "0xA1002026"), 0)
    ops_per_thread = int(os.getenv("AIKV_ORACLE_OPS", "120"))
    threads = 4
    keys_per_thread = 6

    with ManagedCluster(mode="standalone", sync_wal=True) as mc:
        expected_str: dict[str, str] = {}
        expected_hash: dict[str, dict[str, str]] = {}
        expected_zset: dict[str, dict[str, float]] = {}

        def worker(tid: int) -> None:
            rng = random.Random(seed + tid * 997)
            c = mc.client(1)
            for step in range(ops_per_thread):
                idx = rng.randrange(keys_per_thread)
                sk = f"ora:s:{tid}:{idx}"
                hk = f"ora:h:{tid}:{idx}"
                zk = f"ora:z:{tid}:{idx}"
                kind = rng.randrange(6)
                if kind == 0:
                    val = f"v_{step}_{rng.randrange(1000)}"
                    c.set(sk, val)
                    expected_str[sk] = val
                elif kind == 1:
                    c.delete(sk)
                    expected_str.pop(sk, None)
                elif kind == 2:
                    f = f"f{rng.randrange(4)}"
                    v = f"hv_{step}"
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
                    m = f"m{rng.randrange(4)}"
                    score = float(rng.randrange(-50, 200))
                    c.zadd(zk, {m: score})
                    expected_zset.setdefault(zk, {})[m] = score
                else:
                    m = f"m{rng.randrange(4)}"
                    c.zrem(zk, m)
                    if zk in expected_zset:
                        expected_zset[zk].pop(m, None)
                        if not expected_zset[zk]:
                            expected_zset.pop(zk, None)
            c.close()

        with ThreadPoolExecutor(max_workers=threads) as pool:
            list(pool.map(worker, range(threads)))

        # 重启单机实例并全量核对持久化一致性
        mc.restart_node(1)
        rc = mc.client(1)
        for tid in range(threads):
            for idx in range(keys_per_thread):
                sk = f"ora:s:{tid}:{idx}"
                hk = f"ora:h:{tid}:{idx}"
                zk = f"ora:z:{tid}:{idx}"
                assert rc.get(sk) == expected_str.get(sk)
                assert as_dict(rc.hgetall(hk)) == expected_hash.get(hk, {})
                got_z = {m: float(rc.zscore(zk, m)) for m in rc.zrange(zk, 0, -1)}
                assert got_z == expected_zset.get(zk, {})
        rc.close()
