# 轻量 RPC, 跨组单帧合批与单源路由规约

本规约定义 `RouteSnapshot` 单一权威路由视图, 多路复用二进制 TCP `RpcTransport`, 跨组单帧 `MultiRaftBatch` 异步合批派发器 (`ReadyNetDispatcher`) 以及集群 `Pub/Sub` 广播.

## 1. 单一事实源路由 (`RouteSnapshot` + `RouteStore`)

```mermaid
flowchart LR
    Meta["MetaRaft 状态机"] -->|"无锁原子发布"| Store["RouteStore (RouteSnapshot)"]
    Auth["authorize_slot"] -->|"读取路由与实时 Leader"| Store
    Auth -->|"稳定归属"| Local["本地 DataGroup"]
    Auth -->|"切主 / 租约过期"| Try["返回 Error::TryAgain"]
    Auth -->|"非本节点 / 迁出中"| Redir["返回 MOVED 或 ASK"]
    Raft["MultiRaft RPC / 心跳合批"] -->|"三通道 TCP"| Rpc["RpcTransport"]
```

- `RouteSnapshot` 覆盖全部 `16384` `Slot` 与 `SlotState` (`Stable`, `Migrating`, `Importing`, `CuttingOver`) 以及各组 `GroupTopology` (`members`, `witnesses`, `leader`, `pending_change`). 初始引导通过纯函数 `plan_initial_group_members` 按 `ClusterConfig::replication_factor` 为每个 `DataGroup` 均衡分配精确 `min(N, rf)` 个成员, 若 `ClusterConfig::witness_replicas > 0` 则按负载最小原则均衡指派 `Witness` 并严格保障每组至少 `2` 个完整数据副本; `MetaRaft` 受 `meta_voter_cap` 约束.
- `RouteStore` 以无锁原子方式发布仅由 `MetaRaft` 状态机更新的 `RouteSnapshot`, 读路径零锁读取; `RpcClientPool` 以 `RouteStore` 作为唯一节点地址源, 在节点摘除后通过 `evict_peer` 自动清理失效连接.
- `ClusterNode::authorize_slot(slot, is_write, asking, readonly_conn)` 统一结合 `RouteSnapshot` 与实时 `DataGroup` 活跃 Leader 状态裁决槽位归属: 若目标归属组正处于切主窗口 (`ForwardReason::LeadershipTransfer` 或 `LeaseExpired`), 返回 `Error::TryAgain` 避免跨节点 `MOVED` 乒乓; `Witness` 副本拒绝 `READONLY` 读与客户端主流量; 其余场景按 `SlotState` 与 `READONLY`/`ASKING` 精确返回 `Ok(group_id)`, `Error::Moved`, `Error::Ask`, `Error::TryAgain` 或 `Error::ClusterDown`.

## 2. 通道隔离 `RpcTransport` 与 `MultiRaftBatch`

- **全双工缓冲批写二进制帧**: `[len:4B BE][req_id:8B BE][postcard_body]` 运行在原生 `tokio` TCP 全双工分离读写连接之上, 上限 `64 MiB`; 读端使用可取消安全的连续预读缓冲 (`FrameReader`) 零碎片解析帧; 客户端与服务端写路径每轮合并最多 `64` 帧 (`256 KiB`) 为单次 `write_all` 系统调用.
- **三通道防队头阻塞与跨组单帧合批 (`ReadyNetDispatcher`)**: 按 `(NodeId, ChannelKind)` 隔离 `Replication` 与 `Snapshot` 连接; `ReadyDriver` 将全部活跃组出站共识消息 (`AppendEntries` / `AppendResp` / `Vote` / `TimeoutNow`) 按目标节点合为单帧 `RpcRequest::MultiRaftBatch` (最多 `512` 条/帧), 经 `send_oneway_async` (`req_id = 0`) 零 `Ack` 往返非阻塞发送, 消除逐组心跳风暴与 TCP 写反压阻塞.
- **集群 `Pub/Sub` 广播**: `ClusterNode::publish_cluster_pubsub` 先本地投递 `PubSubHub`, 并通过 `RpcTransport` 并发广播 `RpcRequest::PubSubBroadcast` 至集群其余节点.

对应组件白盒测试见 [rpc-and-routing-test.md](./rpc-and-routing-test.md).
