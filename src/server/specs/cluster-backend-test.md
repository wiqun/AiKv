# 集群执行后端白盒测试用例映射

对应规约: [cluster-backend.md](./cluster-backend.md).

## 测试用例清单

| 场景名称 | 测试输入与前置条件 | 预期结果 |
| :--- | :--- | :--- |
| [W] 三节点集群命令与路由重定向 | 3 节点启动并自动选主, 依次执行 `CLUSTER INFO`/`SLOTS`/`NODES`/`SHARDS`/`KEYSLOT`/`MYID`/`COUNTKEYSINSLOT`/`GETKEYSINSLOT`, 非 Leader 读写, `READONLY` 副本读, 跨槽批与同槽写入 | 拓扑与槽位格式完整准确, 非 Leader 返回 `MOVED`, `READONLY` 允许副本读, 跨槽返回 `CROSSSLOT`, 同槽 `SET`/`MSET`/`EVAL`/`ATOM.EXEC` 多副本一致 |
| [W] 重定向指标 `MOVED` 与 `ASK` 计数准确递增 [Regression] | 向非归属节点发请求触发 `MOVED`, 迁槽 `CuttingOver` 期间发写请求触发 `ASK` 后校验 `ServerMetrics` | `redirect_moved` 与 `redirect_ask` 计数按真实重定向次数准确递增 |
| [W] 跨节点 `PubSub`, 故障切主与重启追平 | 节点间 `PUBLISH`/`SUBSCRIBE`, 强停 Leader 后写入新数据再重启原节点 | 跨节点订阅实时投递, 剩余 2 节点自动重选主并刷新 `CLUSTER SLOTS`, 切主/选主窗口防乒乓返回 `TRYAGAIN`, 原节点重启追平全部增量 |
| [W] 并发写入期在线迁槽与状态持久化 | 并发写入下执行 `CLUSTER MIGRATE` 迁移含 `ChunkedString`/`Hash`/`ZSet`/`EVAL` 的槽区间并重启节点 | 全程零丢写, 迁移期间准确返回 `ASK`/`MOVED`, `CLUSTER SETSLOT`/`MIGRATION STATUS` 符合预期且重启后归属保持 |
| [W] 在线扩缩容管理命令契约 | 执行 `CLUSTER ADDNODE`, `CLUSTER REBALANCE [DRAIN]` 与 `CLUSTER DELNODE` 参数与状态校验 | 非法参数与非空节点摘除明确报错, 合法流程依次返回 `OK` 或调度任务数 |
| [W] 集群流水线合批与热键组级写合批线性一致性 | `P=16` 混合读写流水线含报错隔离, 写后读与跨槽命令, 以及 `32` 并发热键 `HINCRBY`/`ATOM.EXEC` 压测 | 每条命令返回准确结果且批内读己写与错误回滚互不污染, 并发热键计数器零丢失严格线性一致 |
| [W] 同主节点跨 `DataGroup` 交错流水线并发执行与保序返回 | 在共享同一主节点的两个不同 `DataGroup` 上交错发送 `SET`/`GET`/`MGET` 混合流水线 | 两组并发提交且每条响应严格按原请求顺序返回, 组内读写因果一致 |
| [W] 集群 `EVAL*` 流水线跨组分桶合批与错误隔离 | 单帧流水线混合发送多 `DataGroup` `EVALSHA` 写, 写入后报错脚本, `CROSSSLOT` 脚本与 `EVALSHA_RO` | 按原始顺序精确返回响应, 报错与跨槽不污染同伴, 两组写入分别通过单批 Raft 共识追平至副本 |
| [W] 集群严格 Lua 声明 key 校验与 fatal 回滚 | `key_validation=reject` 3 节点集群执行未声明派生 key, `redis.pcall` 未声明 key, 只读未声明 key, 无 key 全局命令与合法声明 key 脚本 | 非法脚本 100% 显式报错且覆盖层/底层零部分提交; 合法声明 key 正常提交 |
| [W] 集群写型 Lua 跨连接合批热点 RMW 与错误隔离 | 12 并发连接对同一热点 key 各执行 20 次声明 key 的 RMW `EVAL`, 再混入 8 个报错脚本连接各执行 10 次 | 热点 RMW 最终计数精确 240 无丢更新; 混合批内报错脚本只回滚自身, 成功脚本最终计数精确 80 |

## 运行命令

```sh
cargo test --lib server::tests_cluster::
```
