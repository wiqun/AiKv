# 轻量 RPC, 心跳合批与单源路由白盒测试

本测试契约验证 [rpc-and-routing.md](./rpc-and-routing.md) 中的 `RouteSnapshot` 路由判定, `AppendBatcher` 心跳合批与集群 `Pub/Sub` 广播.

## 运行命令

```sh
cargo test --lib cluster::
```

## 场景清单

| 场景名称 | 测试输入与前置条件 | 预期结果 |
| :--- | :--- | :--- |
| [W] `RouteSnapshot` 分槽与状态重定向 | 校验 `16384` 槽划分, 连续槽段合并以及 `Migrating`/`CuttingOver`/`Importing` 状态裁决 | 全槽无遗漏无重叠, 状态切换准确返回 `MOVED`, `ASK` 或 `CLUSTERDOWN` |
| [W] `LeadershipTransfer` 与托管组选主防 `MOVED` 乒乓 [Regression] | 模拟 `DataGroup` 切主瞬间旧路由与 `ForwardReason::LeadershipTransfer` 并发请求 | 路由层返回 `TRYAGAIN` 退避而不将客户端来回重定向至非 Leader 节点 |
| [W] `AppendBatcher` 多组心跳合批 | 多组并发提交空 `AppendEntries` 心跳请求 | 统计满足 `requests > batches`, 且每条调用均准确收到对应响应结果 |
| [W] 集群 `PubSub` 跨节点广播 | 节点 1 调用 `publish_cluster_pubsub` 发布频道消息 | 节点 2 本地 `PubSubHub` 订阅者通过 `RpcTransport` 实时收到完整载荷 |
| [W] `RpcTransport` 并发大小帧混合多路复用 [Regression] | 同一连接通道并发发送大帧与小帧请求 | 无帧错位, 无 `RPC frame exceeds max size` 或超时错误 |
| [W] `RpcClientPool` 单源路由解析与节点摘除淘汰 | `RouteStore` 发布新节点地址并随后执行 `RemoveNode` | 热更新后请求直连新地址, 节点摘除后连接池立即淘汰残留端点 |
| [W] `plan_initial_group_members` 初始 `RF` 均衡放置 | 测试 `6 节点 / 16 组 / RF=3`, `3 节点 / 16 组 / RF=3` 与单节点边界 | 6 节点下每组严格 `3` 成员且每节点严格承载 `8` 组 |
