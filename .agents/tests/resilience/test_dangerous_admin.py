"""[RF] 危险全局运维命令 (`FLUSHDB`, `SAVE`, `SHUTDOWN`) 独占隔离验证."""

from __future__ import annotations

import pytest

from common.adapters import ManagedCluster
from common.target import wait_until


@pytest.mark.resilience
@pytest.mark.fault
@pytest.mark.timeout(120)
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

        sc = mc.client(1)
        try:
            sc.execute_command("SHUTDOWN")
        except Exception:
            pass
        sc.close()

        wait_until(
            lambda: not mc.is_alive(1),
            timeout_s=5.0,
            interval_s=0.05,
            desc="SHUTDOWN 进程优雅退出",
            on_timeout=mc.dump_diagnostics,
        )
        assert mc.exit_code(1) == 0, f"SHUTDOWN 退出码异常\n{mc.dump_diagnostics()}"

        mc.restart_node(1)
        mc.assert_nodes_healthy()
        rc = mc.client(1)
        assert rc.get("rf:persist") == "alive"
        assert rc.hget("rf:hash", "f") == "hv"
        rc.close()
