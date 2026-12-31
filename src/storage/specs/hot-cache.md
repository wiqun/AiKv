# storage: 语义层有界热键缓存规约

定义 `HotKeyCache` 在 `DataDB` 实时 `StoreView` 点查路径上的有界读穿透, 分片代际防旧值回填与提交后失效契约. 对应测试见 [hot-cache-test.md](./hot-cache-test.md).

## 1. 核心流程与边界

```mermaid
flowchart LR
    Read["DataDB 实时 StoreView 点查"] --> Lookup["HotKeyCache 查表"]
    Lookup -->|"命中"| Hit["返回共享 Bytes"]
    Lookup -->|"未命中"| Db["AiDb get/multi_get_pinned_cf"]
    Db --> Token["校验分片代际未变后回填"]
    Write["DataDB 提交成功"] --> Inv["Put 写穿更新 / Delete 精确失效 / 范围清空"]
    Inv --> Epoch["递增分片代际并更新或移除旧条目"]
    Snap["DataSnapshot / OwnedDataSnapshot"] --> Sharp["直接读取 AiDb 快照视图"]
```

- **作用范围**: 仅缓存 `MetaCF` 与 `SubkeyCF` 的点查结果; 不缓存 `RaftMetaCF`, 扫描路径与历史快照视图直接透传 `AiDb`; 缓存条目为编码后的原始 `Bytes`, 引擎继续按原协议语义解码并检查 TTL.
- **容量与条目边界**: `hot_cache_bytes` 为总字节上限 (`0` 禁用, 二进制默认关闭), `hot_cache_max_entry_bytes` 限制单条键值字节数; 超过上限的请求直接绕过或跳过回填并计入 `skipped_large`; 每分片按容量独立淘汰, 总占用不超过配置上限. 部署模板按 `64 MiB` 预算推荐开启 (`hot_cache_bytes = 67108864`, `hot_cache_max_entry_bytes = 4096`), 实测单机读阶段约 `+32%`, 集群读阶段约 `+16%`, 需按工作集适配与混合写压测结果调整.
- **读穿透/准入与回填竞态保护**: 分片维护原子代际与有界频率草图; 未命中时递增频率草图并记录代际令牌与预计算哈希, 仅当同一键至少二次未命中且缓存已满时新条目频率高于淘汰候选频率才允许插入 (二次命中准入与 TinyLFU 式准入比较, 拒绝计入 `skipped_admission`); 完成底层读取后在分片写保护下校验原子代际未变化才插入并复用令牌哈希避免二次 `FxHash`; 写提交后原子递增同分片代际并对已存在条目写穿更新或移除, 空分片或未命中键不获取写锁, 防止读请求在并发提交后回填旧值. 频率草图在累计未命中达到阈值时整体右移衰减以适配工作集变化. 缓存键在索引与淘汰队列间以 `Bytes` 引用计数共享避免重复拷贝; 命中路径已置位的 `referred` 位不重复写, 分片状态结构 64B 对齐, 各项统计按分片分散计数避免全局原子热点.
- **失效入口**: `DataDB::apply_batch`, `apply_batch_owned`, `write_raw_batch_with_invalidation` (集群状态机应用路径), `ingest_external_sst` 与 `install_slot_range_from_ssts` 均在底层写入成功后执行失效/更新; `Put` 使用 `UpdateIfPresent` 先递增分片代际再在写锁内原地替换已缓存值 (新值超条目/分片上限则淘汰, 未缓存键不新建), `Delete` 精确失效编码键, `DeleteRange`/外部 SST 导入清空对应列族; 未知原始批写回退为保守清空全列族缓存; 失效/更新键值复用 `Bytes` 引用计数共享避免重复拷贝; 写响应与等待者唤醒严格晚于缓存更新/失效完成点.
- **可观测性**: `DataDB::hot_cache_stats` 返回启用状态, 字节/条目占用, 命中, 未命中, 插入, 淘汰, 失效, 跳过超大条目, 代际冲突与准入拒绝计数; 通过 `INFO # AiDb` 与 HTTP `/metrics` 暴露.

## 2. 对外接口

```rust
pub struct HotCacheStats {
    pub enabled: bool,
    pub bytes: usize,
    pub entries: usize,
    pub hits: u64,
    pub misses: u64,
    pub insertions: u64,
    pub evictions: u64,
    pub invalidations: u64,
    pub skipped_large: u64,
    pub skipped_epoch: u64,
    pub skipped_admission: u64,
}

pub enum CacheInvalidation {
    ClearCf(CfKind),
    Key(CfKind, Bytes),
    UpdateIfPresent(CfKind, Bytes, Bytes),
}

impl DataDB {
    pub fn hot_cache_stats(&self) -> HotCacheStats;
    pub(crate) fn hot_cache_enabled(&self) -> bool;
}
```

- `HotCacheStats` 字段在缓存禁用时除 `enabled = false` 外均为零; `DataDB::hot_cache_stats` 读取一致快照不阻塞点查热路径.
- 缓存不改变 `StoreView` 返回语义与错误传播; 底层读取错误直接返回且不回填, 不吞掉 `AiDb` 损坏或 I/O 错误.
