# 集群执行后端与 `CLUSTER *` 协议规约

本规约定义 `ClusterBackend` 在 MultiRaft 集群模式下的请求路由, 线性一致读, 共识写入提交, Leader 自动同步与标准 `CLUSTER *` 协议响应契约.

## 1. `ClusterBackend` 路由, 线性读与共识写入

```mermaid
flowchart LR
    Cmd["Dispatcher 命令入口"] -->|"跨槽多键"| Cross["返回 CROSSSLOT"]
    Cmd -->|"单槽"| Auth["authorize_slot 路由裁决"]
    Auth -->|"非 Leader / 迁移 / 切主"| Redir["MOVED / ASK / TRYAGAIN + 记录重定向指标"]
    Auth -->|"本节点可读"| Read["线性一致读 (LeaseRead 回退 ReadIndex)"]
    Auth -->|"本节点可写"| Write["持写锁生成 StorageBatch -> DataGroup 共识提交"]
```

- **单一权威路由判定**:
  - 由 `ClusterNode::authorize_slot(slot, is_write, asking, readonly_conn)` 统一读取 `RouteSnapshot` 与实时 Leader 状态完成路由裁决; 若 `version == 0` 返回 `CLUSTERDOWN cluster is initializing`;
  - 跨槽多键请求在 `Dispatcher` 入口直接拦截并返回 `CROSSSLOT`;
  - 非 Leader 节点收到普通读写请求返回 `MOVED <slot> <leader_client_addr>`; 若当前正处于切主窗口尚无已知 Leader, 返回 `TRYAGAIN group leader election in progress`;
  - 连接执行 `READONLY` 后允许在目标 `DataGroup` 的存活副本节点读取本地 `DataDB` 一致快照; `READWRITE` 恢复仅 Leader 可读;
  - `SlotState::Migrating` / `CuttingOver` / `Importing` 结合连接 `ASKING` 标志遵循 `ASK` 重定向语义; 当目标 `DataGroup` Leader 在 `Migrating` 或 `CuttingOver` 期间收到带 `ASKING` 的请求时返回 `TRYAGAIN`, 防止自环 `ASK`; 脚本提交路径透传连接 `ASKING` 标志.
- **线性一致读与持锁写提交 (`ADR-0005`)**:
  - 由 `ClusterNode::prepare_slot_access(slot, is_write, asking, readonly_conn)` 统一收口路由裁决 (`authorize_slot`) 与一致性就绪校验: Leader 读请求执行基于 `LeaseRead` (租约失效自动回退 `ReadIndex`) 的线性一致读, 防止切主后读取陈旧本地快照; 写命令与写型脚本先执行本地当前任期已应用状态快速校验, 仅在刚切主尚未应用当前任期日志时回退线性读;
  - 常规写命令与 `ATOM.EXEC` 通过参数切片零拷贝入口接入每 `DataGroup` 512 条带通道写合批器 (`ClusterWriteCoalescer`): 异键请求直通 `OpenRaft`, 同条带撞锁请求排队合并为单条 Raft 共识日志 (`128` 请求与 `512 KiB` 上限), 既隔离跨组/跨条带锁队列避免伪串行, 又降低热点键共识日志数; 批次在全部目标 `KeyLock` 持有期间经带轻量键索引的直写覆盖层 (`TxOverlay::new_direct_indexed`) 按序执行并精确回滚单条错误 (`truncate_to`), 合并为单次跨槽门禁的 `StorageBatch` 提交单条 Raft 共识日志, 共识落盘返回后才释放锁 (严格保持零未提交脏读与线性一致性); 跨组混合流水线与纯只读流水线分别按 `DataGroup` 分桶保序并发执行与并发校验线性读后按原请求顺序拼装回复; 有键写型 `Lua` (`EVAL`/`EVALSHA`) 在获锁前完成单次 `authorize_slot`, 通过 `ClusterScriptCoalescer` 按 `DataGroup` 队列跨连接合批: 空闲首个请求零等待执行, 在途期间后续请求聚成下一批 (`64` 条/`512 KiB` 输入上限), 定批后按条带升序一次性持 `KeyLock`, 执行 `prepare_authorized_write` 与直读 `DataDB` 视图 (透传 `ASKING`; `asking`/`readonly_conn`/只读脚本保留单请求路径); 批内单工作线程共享 `TxOverlay` 与每脚本独立 savepoint, 报错/`fatal` 只回滚当前脚本, 成功写集合并为单条 `commit_group_batch` Raft 提案并在 apply 返回后释放锁; 连续 `EVAL*` 流水线按 `DataGroup` 分桶 (`64` 条分段) 并发执行, 组内单次持 `KeyLock` + 单次工作线程批执行 + 单条 Raft 共识批写;
  - 若 `openraft` 在极短切主瞬间返回 `ForwardToLeader`, 按 `ForwardReason` 映射: `LeadershipTransfer` 或 `LeaseExpired` 返回 `Error::TryAgain(...)` 防跨节点 `MOVED` 乒乓, 其余明确新主返回 `Error::Moved { slot, addr }` 供客户端刷新路由重试;
  - `Dispatcher` 每次返回 `Error::Moved` 或 `Error::Ask` 时自动递增 `ServerMetrics` 对应重定向计数器.
- **后台 Leader 同步与全节点 `Pub/Sub`**:
  - `ClusterNode` 后台同步循环周期性检查各 `DataGroup` 真实 Leader, 并通过本地 `MetaRaft` 或 `RpcRequest::ProposeMeta` 转发自动更新 `RouteSnapshot` 内的 Leader 归属;
  - `publish_message` 委托 `ClusterNode::publish_cluster_pubsub`, 完成本机 `PubSubHub` 投递与 `RpcTransport` 集群广播.

## 2. `CLUSTER *` 协议命令与集群生命周期

- **`CLUSTER INFO`**: 基于各 `DataGroup` 实时活跃 Leader 统计 `cluster_slots_ok` 与 `cluster_slots_fail`, 仅当全部分片存在活跃 Leader 时输出 `cluster_state:ok`, 并附带 `cluster_slots_assigned`, `cluster_slots_pfail`, `cluster_known_nodes`, `cluster_size`, `cluster_current_epoch`, `cluster_my_epoch`.
- **`CLUSTER SLOTS`**: 按连续闭区间 `[start_slot, end_slot_inclusive]` 输出 `[start, end, [leader_host, leader_port, leader_id40], [replica_host, replica_port, replica_id40], ...]`, 优先结合本地实时活跃 Leader 并保留路由快照兜底, 保证全 `16384` 槽完整覆盖.
- **`CLUSTER NODES` / `SHARDS` / `KEYSLOT` / `MYID` / `COUNTKEYSINSLOT` / `GETKEYSINSLOT` / `HELP`**: 输出标准 Redis Cluster 格式, 其中 `COUNTKEYSINSLOT` 与 `GETKEYSINSLOT` 在 `StorageWorkerPool` 上委托 `storage::scan_live_slot_keys` 扫描 `MetaCF` `[slot, slot+1)` 并过滤过期键.
- **`CLUSTER MIGRATE` / `MIGRATION` / `SETSLOT`**:
  - `CLUSTER MIGRATE <slot> <target>` 与 `CLUSTER MIGRATE <start> <end> <target>` 触发 `SlotMigration` 在线迁移单槽或闭区间槽位 (目标支持 `DataGroup` 编号或 40 位十六进制 `NodeId`);
  - `CLUSTER MIGRATION [STATUS]` 返回当前与历史迁槽状态摘要;
  - `CLUSTER SETSLOT <slot> <MIGRATING|IMPORTING|STABLE|NODE> [<target>]` 通过 `MetaRaft` 原子推进或切换单槽迁移状态.
- **`CLUSTER ADDNODE` / `DELNODE` / `REBALANCE` 与 `--join`**:
  - `CLUSTER ADDNODE <node_id> <client_addr> <raft_addr>` 将 `--join` (`cluster.join = true`) 启动的空节点登记至 `RouteSnapshot` 并加入 `MetaRaft`;
  - `CLUSTER DELNODE <node_id>` 仅在目标节点无任何 `DataGroup` 成员与在途 `MembershipChange` 时允许将其从集群摘除;
  - `CLUSTER REBALANCE [DRAIN <node_id>]` 调度 `MembershipReconciler` 执行副本均衡或排空指定节点全部副本并返回调度的任务数.
- **集群启停**: `AiKvServer::start` 在 `cluster.enabled = true` 时先绑定客户端端口并启动 `ClusterNode`, `bootstrap = true` 节点调用 `bootstrap_members` 发起成员初始化; `shutdown()` 在排空 TCP 连接后依次停止 `ClusterNode` 与刷盘 `DataDB`.

对应组件白盒测试见 [cluster-backend-test.md](./cluster-backend-test.md).
