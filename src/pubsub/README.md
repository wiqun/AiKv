# pubsub 组件

轻量非持久化内存订阅枢纽 `PubSubHub` 与线性可控通配符匹配器, 为单机与集群广播实时缓存失效及消息订阅提供运行时无关的内存路由能力.

## 1. 职责与边界

- **做什么**:
  - 定义 `SubscriberId`, `PubSubMessage` (`Message` / `PMessage`), `DeliverStatus` 与运行时无关的 `PubSubSink` 投递 Trait;
  - 提供 Redis `stringmatchlen` 语义的非递归线性/有界回溯 `glob_match` 通配符匹配 (`*`, `?`, `[...]`, `\`);
  - 提供实例级 `PubSubHub`, 管理精确频道与模式订阅索引, 锁外投递消息并自动回收 `Closed` 订阅者.
- **不做什么**:
  - 不依赖 `tokio` 或具体网络连接对象, 不做持久化落盘或历史消息回溯, 不直接发起跨节点网络 RPC.

## 2. 依赖关系

- **下游依赖**: 无 (仅依赖外部 crate `bytes` 与 `parking_lot`).

## 3. 核心对外抽象

- `SubscriberId`: 强类型订阅者标识
- `PubSubMessage`: 精确频道消息 (`Message`) 与模式匹配消息 (`PMessage`)
- `DeliverStatus` / `PubSubSink`: 解耦异步通道与测试 Mock 的非阻塞投递契约
- `glob_match`: 二进制安全通配符匹配函数
- `PubSubHub`: 线程安全内存订阅路由枢纽 (`register_subscriber`, `unregister_subscriber`, `subscribe`, `unsubscribe`, `psubscribe`, `punsubscribe`, `publish`, `subscription_count`, `active_channels`, `num_sub`, `num_pat`)

## 4. 关联决策与详细契约导航

- 关联决策: [ADR-0004](../../.agents/adr/0004-multiraft-pipeline-and-lightweight-rpc.md), [ADR-0006](../../.agents/adr/0006-lua-sandbox-isolation-and-scope-boundaries.md).
- 内存订阅枢纽规约: [specs/pubsub-hub.md](./specs/pubsub-hub.md) | 对应组件白盒: [specs/pubsub-hub-test.md](./specs/pubsub-hub-test.md)
