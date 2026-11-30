# codec 组件

统一键值二进制安全编解码组件, 负责 `MetaKey`/`Subkey` 字节布局, `9 B` 定长 `MetaValue` 头, `CollectionVersion` 单调生成, `ChunkedString` 分块换算与 `DUMP`/`RESTORE` RDB+CRC64 序列化.

## 1. 职责与边界

- **做什么**:
  - 编码与解码 `MetaCF` 的 `[slot_id: 2B BE][user_key]` (`MetaKey`) 与 `SubkeyCF` 的 `4B` 显式长度定界 `Subkey`, 提供 `Slot` 区间边界, ZSet 保序 `f64` 编码, `StreamId` 编解码以及 `0x01`/`65535 B` 协议守卫;
  - 编码, 解码与零拷贝修改 `9 B` 定长 `MetaValue` 头及各类元数据布局, 并提供 Snowflake 风格 `VersionGenerator`;
  - 提供 `InlineString` / `ChunkedString` 自适应分块坐标换算与 `Redis RDB` 子集 + `CRC64-Jones` `DUMP`/`RESTORE` 编解码.
- **不做什么**:
  - 不持有 `AiDb` 实例, 不执行磁盘 I/O, 不执行命令语义或并发锁.

## 2. 依赖关系

- **下游依赖**: `common` (`Error`/`Result`, `key_slot`, 共享阈值常量).

## 3. 核心对外抽象

- 物理键与辅助编码: `SubkeyTag`, `DecodedSubkey`, `StreamId`, `encode_meta_key`, `decode_meta_key`, `encode_subkey_prefix`, `encode_subkey`, `decode_subkey`, `slot_range_bounds`, `prefix_upper_bound`, `encode_sortable_score`, `decode_sortable_score`, `validate_collection_key`, `validate_collection_element`
- 元数据头与版本: `DataType`, `MetaHeader`, `MetaValue`, `VersionGenerator`, `decode_meta_header`, `patch_expire_ms`, `decode_meta_version`
- 分块与快照: `should_promote_chunked`, `chunk_index_and_offset`, `chunk_range_for_slice`, `normalize_slice_bounds`, `DumpValue`, `crc64_jones`, `encode_dump`, `decode_dump`

## 4. 关联决策与详细契约导航

- 关联决策: [ADR-0003](../../.agents/adr/0003-slot-prefixed-encoding-and-adaptive-string.md), [ADR-0006](../../.agents/adr/0006-lua-sandbox-isolation-and-scope-boundaries.md).
- 物理键与元数据布局规约: [specs/key-and-meta.md](./specs/key-and-meta.md) | 对应组件白盒: [specs/key-and-meta-test.md](./specs/key-and-meta-test.md)
- 自适应分块与 DUMP/RESTORE 规约: [specs/string-and-dump.md](./specs/string-and-dump.md) | 对应组件白盒: [specs/string-and-dump-test.md](./specs/string-and-dump-test.md)
