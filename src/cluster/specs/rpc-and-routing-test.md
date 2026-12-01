# 轻量 RPC, 心跳合批与单源路由白盒测试

本测试契约验证 [rpc-and-routing.md](./rpc-and-routing.md) 中的 `RouteSnapshot` 路由判定, `AppendBatcher` 心跳合批与集群 `Pub/Sub` 广播.

## 运行命令

```sh
cargo test --lib cluster::
```

## 场景清单

| 用例编号 | 覆盖目标 | 核心断言 |
| :--- | :--- | :--- |
| `CLU-ROUTE-01` | `RouteSnapshot` 分槽与状态重定向 | `16384` 槽均匀划分无遗漏无重叠, 连续槽段正确合并, `Migrating`/`CuttingOver`/`Importing` 准确返回 `MOVED`/`ASK`/`CLUSTERDOWN` |
| `CLU-BATCH-01` | `AppendBatcher` 多组心跳合批 | 多组并发提交空 `AppendEntries`, 统计满足 `requests > batches` 且每条调用收到对应结果 |
| `CLU-PUBSUB-01` | 集群 `PubSub` 跨节点广播 | 节点 1 发布消息后, 节点 2 本地 `PubSubHub` 订阅者通过 `RpcTransport` 实时收到载荷 |
| `CLU-RPC-01` | `[Regression]` `RpcTransport` 并发大小帧混合多路复用 | 并发发送大帧与小帧请求无帧错位, 无 `RPC frame exceeds max size` 或超时错误 |
