# 集群执行后端白盒测试用例映射

对应规约: [cluster-backend.md](./cluster-backend.md).

## 测试用例清单

| 用例编号 | 覆盖场景与校验点 | 所在测试函数 |
| :--- | :--- | :--- |
| `SRV-CLU-01` | 3 节点完整 `AiKvServer` 集群启动与自动选主建路由; `CLUSTER INFO`/`SLOTS`/`NODES`/`SHARDS`/`KEYSLOT`/`MYID`/`COUNTKEYSINSLOT`/`GETKEYSINSLOT` 格式; 非 Leader 返回 `MOVED`, `READONLY` 允许副本读, 跨槽返回 `CROSSSLOT`, 同槽 `SET`/`MSET`/`EVAL`/`ATOM.EXEC` 复制一致 | `server::tests_cluster::srv_clu_01_three_node_cluster_commands_and_redirects` |
| `SRV-CLU-02` | 跨节点 `PUBLISH`/`SUBSCRIBE` 实时推送; 强停 Leader 后剩余 2 节点自动重选并刷新 `CLUSTER SLOTS` 持续写入; 原节点重启后追平故障期间新数据 | `server::tests_cluster::srv_clu_02_failover_restart_and_cross_node_pubsub` |
| `SRV-CLU-03` | 并发写入期通过 `CLUSTER MIGRATE` 在线迁移全类型数据 (含 `ChunkedString`, `Hash`, `ZSet`, `EVAL`), 验证 `ASK`/`MOVED` 重定向, 零丢写, `CLUSTER SETSLOT`/`MIGRATION STATUS` 与重启后状态保留 | `server::tests_cluster::srv_clu_03_online_slot_migration_under_concurrent_writes_and_restart` |

## 运行命令

```sh
cargo test --lib server::tests_cluster::
```
