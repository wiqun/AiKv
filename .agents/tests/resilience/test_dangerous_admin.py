"""[RF] 危险全局运维命令 (`FLUSHDB`, `SAVE`, `SHUTDOWN`) 独占隔离验证."""

from __future__ import annotations

import time

import pytest

from common.harness import ManagedCluster


@pytest.mark.resilience
@pytest.mark.fault
def test_flushdb_save_shutdown_and_restart_isolation() -> None:
    """在独占单机 ManagedCluster 上验证 FLUSHDB, SAVE, SHUTDOWN 与原目录重启持久化."""
    with ManagedCluster(mode="standalone") as mc:
        c = mc.client(1)
        c.set("rf:keep", "v1")
        c.set("rf:temp", "v2")
        assert c.flushdb() is True
        assert c.dbsize() == 0

        c.set("rf:persist", "alive")
        c.hset("rf:hash", mapping={"f": "hv"})
        assert c.save() is True
        c.close()

        # SHUTDOWN 优雅关机并从原目录重启恢复
        sc = mc.client(1)
        try:
            sc.execute_command("SHUTDOWN")
        except Exception:
            pass
        sc.close()

        deadline = time.monotonic() + 5.0
        while mc.procs[1].poll() is None and time.monotonic() < deadline:
            time.sleep(0.05)
        assert mc.procs[1].poll() is not None, "SHUTDOWN 后进程应正常退出"

        mc.restart_node(1)
        rc = mc.client(1)
        assert rc.get("rf:persist") == "alive"
        assert rc.hget("rf:hash", "f") == "hv"
        rc.close()
