# pubsub: 内存订阅枢纽与通配符匹配规约

定义运行时无关的 `PubSubSink`, 非递归 `glob_match` 与线程安全 `PubSubHub` 订阅/发布路由契约. 对应测试见 [pubsub-hub-test.md](./pubsub-hub-test.md).

## 1. 核心流程与边界

```mermaid
flowchart LR
    Pub["publish(channel, payload)"] --> Lock["短持读锁收集匹配目标快照"]
    Lock --> DropLock["释放锁"]
    DropLock --> Deliver["锁外逐个调用 sink.try_send"]
    Deliver -->|"Closed"| Prune["短持写锁惰性摘除失效订阅者"]
    Deliver -->|"Delivered / Full"| Count["返回命中投递数"]
```

- **锁外投递防阻塞**: `publish` 仅在内存中拷贝目标 `Arc<dyn PubSubSink>` 快照后立即释放锁, 随后在锁外执行投递, 严禁持锁调用外部投递回调; 遇到 `DeliverStatus::Full` 仅丢弃该慢订阅者本次消息而不注销, 遇到 `DeliverStatus::Closed` 计数不计入送达并异步惰性摘除该订阅者.
- **线性可控通配符**: `glob_match` 采用单 `*` 锚点迭代回溯算法 (无递归调用), 对 `*` 密集病态模式绝不触发指数回溯或栈溢出.

## 2. 接口定义

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SubscriberId(pub u64);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PubSubMessage {
    Message { channel: Bytes, payload: Bytes },
    PMessage { pattern: Bytes, channel: Bytes, payload: Bytes },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeliverStatus {
    Delivered,
    Full,
    Closed,
}

pub trait PubSubSink: Send + Sync {
    fn try_send(&self, msg: PubSubMessage) -> DeliverStatus;
}

pub fn glob_match(pattern: &[u8], text: &[u8]) -> bool;
```

- **`PubSubHub` 核心方法**:
  - `register_subscriber(&self, sink: Arc<dyn PubSubSink>) -> SubscriberId` 与 `unregister_subscriber(&self, id: SubscriberId)`: 注册并分配唯一 ID, 注销时从全部精确频道与模式索引中彻底清理;
  - `subscribe(&self, id: SubscriberId, channels: &[Bytes]) -> usize` / `unsubscribe(&self, id: SubscriberId, channels: &[Bytes]) -> usize`: 重复订阅幂等, `channels` 为空时退订该订阅者全部精确频道, 返回变更后总订阅数 (`精确 + 模式`);
  - `psubscribe(&self, id: SubscriberId, patterns: &[Bytes]) -> usize` / `punsubscribe(&self, id: SubscriberId, patterns: &[Bytes]) -> usize`: 对称的模式订阅与空列表全退订;
  - `publish(&self, channel: &[u8], payload: &[u8]) -> usize`: 向精确频道与匹配模式投递消息 (`Delivered` 计入返回总数);
  - `active_channels(&self, pattern: Option<&[u8]>) -> Vec<Bytes>`, `num_sub(&self, channels: &[Bytes]) -> Vec<(Bytes, usize)>`, `num_pat(&self) -> usize`, `subscription_count(&self, id: SubscriberId) -> usize`.
