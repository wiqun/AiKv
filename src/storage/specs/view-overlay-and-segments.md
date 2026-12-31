# storage: 同步读写视图, 事务覆盖层与稀疏脏段缓存规约

定义 `CfKind`, `StorageOp`, `StorageBatch`, `StoreView`, `TxOverlay` 与 `SegmentCache` 的契约边界与归并语义. 对应测试见 [view-overlay-and-segments-test.md](./view-overlay-and-segments-test.md).

## 1. 核心流程与边界

```mermaid
flowchart LR
    Engine["CommandEngine"] -->|"get_pinned / scan_range"| Overlay["TxOverlay (写前隔离)"]
    Overlay -->|"未命中则透传"| View["StoreView (DataDB / DataSnapshot)"]
    Engine -->|"局部读写 ChunkedString"| Seg["SegmentCache (4 KiB 脏段)"]
    Seg -->|"flush_into"| Overlay
    Overlay -->|"成功 -> into_batch"| Batch["StorageBatch -> ExecutionBackend"]
    Overlay -->|"失败 -> drop"| Rollback["零拷贝丢弃回滚"]
```

- **极简 `StoreView` 接口**: 仅暴露 `get_pinned(cf, key)`, `multi_get_pinned(cf, keys)`, `scan_range(cf, start, end, reverse, visitor)` 与 `scan_range_uncached(...)` (绕过 `BlockCache` 填充的全库/批量扫描通道), 对外隐藏底层 `AiDb` 迭代器生命周期与前缀边界细节.
- **零拷贝原子回滚**: `TxOverlay` 在内存暂存本事务写删操作, 命令或 `ATOM.EXEC` 失败时直接 `drop(overlay)` 即可无副作用回滚, 不污染底层存储.
- **稀疏零块不落盘**: `SegmentCache` 仅按需读取并缓存触及的 `4 KiB` 分块; 刷回 `TxOverlay` 时若整块全为 `0x00`, 主动发射 `Delete` 维持底层稀疏性.

## 2. 接口定义

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum CfKind {
    Meta = 0,
    Subkey = 1,
    RaftMeta = 2,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StorageOp {
    Put { cf: CfKind, key: Vec<u8>, value: Vec<u8> },
    Delete { cf: CfKind, key: Vec<u8> },
    DeleteRange { cf: CfKind, start: Vec<u8>, end: Vec<u8> },
}

pub struct StorageBatch { /* 有序 StorageOp 集合, 支持 encode / decode */ }

pub trait StoreView: Send + Sync {
    fn get_pinned(&self, cf: CfKind, key: &[u8]) -> Result<Option<Bytes>>;
    fn multi_get_pinned(&self, cf: CfKind, keys: &[&[u8]]) -> Result<Vec<Option<Bytes>>>;
    fn scan_range(
        &self,
        cf: CfKind,
        start: &[u8],
        end: Option<&[u8]>,
        reverse: bool,
        visitor: &mut dyn FnMut(&[u8], &[u8]) -> Result<bool>,
    ) -> Result<()>;
    fn scan_range_uncached(
        &self,
        cf: CfKind,
        start: &[u8],
        end: Option<&[u8]>,
        reverse: bool,
        visitor: &mut dyn FnMut(&[u8], &[u8]) -> Result<bool>,
    ) -> Result<()>;
}
```

- **`TxOverlay<'a>`**: 实现 `StoreView`, 提供 `new`, `new_direct`, `new_direct_tracked`, `from_arc`, `new_direct_indexed`, `put`, `delete`, `is_empty`, `op_len`, `truncate_to`, `begin_savepoint`, `commit_savepoint`, `rollback_savepoint`, `into_batch() -> StorageBatch`; `new_direct_tracked` 在单层直写覆盖层内记录只读 MetaCF 的 keyspace 命中/未命中, 消除只读路径双层 `StoreView` 包装. 正反向 `scan_range` 与 `scan_range_uncached` 在内存变更非空时与基底 `StoreView` 流式双路归并并透传 `fill_cache`, 精确处理覆盖写, 删除抑制, `[start, end)` 半开边界与 `visitor` 返回 `Ok(false)` 提前中止; `DirectIndexed` 模式将写操作零中转直接追加 `StorageBatch` 并以每列族键到最新操作下标索引支持批内读己写与扫描归并, `truncate_to` 对 `DirectIndexed`/`Direct` 截断操作并重建索引/校正 `approx_write_bytes` 用于单条命令报错精确回滚 (`Map` 去重覆盖层使用保存点机制); 保存点机制记录操作前镜像并在 `rollback_savepoint` 时逆序精确恢复, 支撑同批流水线多脚本共享覆盖层时单条报错零污染隔离.
- **`SegmentCache`**: 围绕单个 `ChunkedString`/`ChunkedJson` 逻辑键提供 `read_range(view, offset, len)`, `write_range(view, offset, data)`, `get_byte(view, offset)`, `set_byte(view, offset, bit_or_byte)`, `byte_len()`, `flush_into(overlay)`.
