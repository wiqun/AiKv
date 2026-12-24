# storage: 语义层有界热键缓存 测试说明

本文件对应 [hot-cache.md](./hot-cache.md), 说明 `HotKeyCache` 命中/未命中, 容量淘汰, 代际防回填, 大值跳过与失效批处理的组件白盒测试场景.

## 1. 测试代码位置与运行命令

- **代码位置**: `src/storage/hot_cache.rs` 通过 `#[path = "hot_cache_tests.rs"]` 引入白盒测试, 及 `src/storage/data_db_tests.rs`.
- **按需执行命令**:

```sh
cargo test --lib storage::hot_cache
cargo test --lib storage::data_db
```

## 2. 测试场景清单

| 场景名称 | 测试输入与前置条件 | 预期结果 |
| :--- | :--- | :--- |
| `[W] 命中未命中与代际拒绝` | 对同一键先二次未命中回填并命中, 随后显式失效并使用旧令牌回填 | 二次回填后可命中; 失效后旧令牌回填被拒绝并计入 `skipped_epoch`, 重新查询返回未命中 |
| `[W] 二次命中准入与频率淘汰边界` | 首次未命中回填与不同频率条目竞争受限分片容量 | 首次回填被拒绝并计入 `skipped_admission`; 二次回填生效; 高频率条目可淘汰低频率候选且字节严格不超预算 |
| `[W] 大条目与 RaftMetaCF 跳过` | 以 `RaftMetaCF` 键, 超大键与超大值请求缓存查询与回填 | `RaftMetaCF` 与超大键直接绕过; 超大值不插入且 `skipped_large` 递增 |
| `[W] 容量上限与淘汰` | 以 64B 分片预算连续写入大量键值条目 | 插入与淘汰计数增长, 当前字节严格不超过配置总预算 |
| `[W] 并发读写代际保护` | 多线程持续回填同时并发失效键与清空列族 | 所有线程正常结束, 缓存字节有界且不 panic; 分片共享计数汇总准确 |
| `[W] 共享 Bytes 键与分片计数` | 连续写入/淘汰/失效条目并读取统计快照 | 索引与淘汰队列共享 `Bytes` 键, 分片计数汇总与命中/插入/淘汰事件一致 |
| `[W] 失效批处理` | 对 `MetaCF` 精确失效与对 `SubkeyCF` 清空列族 | 条目按范围清除且 `invalidations` 计数准确 |
| `[W] DataDB 读穿透与多入口失效` | 启用热缓存后分别经 `apply_batch`, `apply_batch_owned`, 原始批写与 `DeleteRange` 修改数据, 并执行 `multi_get_pinned` 与快照读 | 点查与批量查询命中缓存且更新后绝不返回旧值; 删除范围清空条目; 快照读保持历史版本隔离; 原始批写保守清空缓存 |
| `[W] 集群状态机应用失效热缓存` | 启用热缓存的 `DataDB` 经 `DataStateMachine::apply` 连续应用两个同键不同值 `DataBatch` | 预热命中后应用新批次可读到新值, `invalidations` 递增 |
