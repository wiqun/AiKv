# pubsub: 内存订阅枢纽与通配符匹配 测试说明

本文件对应 [pubsub-hub.md](./pubsub-hub.md), 说明 `glob_match` 语法与防回溯边界, `PubSubHub` 订阅退订, 慢/关闭订阅者处理及多线程并发压测的白盒测试场景.

## 1. 测试代码位置与运行命令

- **代码位置**: `src/pubsub/{pattern,hub}.rs` 底部 `#[cfg(test)] mod tests`.
- **按需执行命令**:

```sh
cargo test --lib pubsub::
```

## 2. 测试场景清单

| 场景名称 | 测试输入与前置条件 | 预期结果 |
| :--- | :--- | :--- |
| `[W] `glob_match` 语法覆盖与防指数回溯` | 测试 `*`, `?`, `[abc]`, `[^a]`, `[a-z]`, `\x` 转义, 二进制字节以及 `a*a*...*a*b` 对长 `aaaa...c` 病态输入 | 语义完全匹配 Redis `glob` 规则, 病态输入毫秒内返回 `false` 且无栈溢出 |
| `[W] 精确与模式订阅, 重复幂等与全量退订` | 注册订阅者后执行重复 `subscribe`/`psubscribe`, 发布消息, 空参数 `unsubscribe`/`punsubscribe` 与 `unregister_subscriber` | 重复订阅不增加计数, 空参数精确清空对应集合, 同时命中频道与模式按契约分别投递 `Message` 与 `PMessage`, 注销后无残留索引 |
| `[W] 慢订阅者与失效订阅者自动回收` | 构造返回 `DeliverStatus::Full` 与 `DeliverStatus::Closed` 的模拟 `PubSubSink` 并发布消息 | `Full` 丢弃消息不计入送达且保留订阅; `Closed` 不计入送达并在发布后自动从 `active_channels`/`num_pat` 摘除 |
| `[W] 运维内省与多线程并发发布/订阅压测` | 4 个线程并发循环执行 `subscribe`/`unsubscribe`/`psubscribe`/`publish` 后校验 `active_channels`, `num_sub`, `num_pat` | 无死锁无 panic, 注销所有工作订阅者后频道与模式计数准确归零 |
