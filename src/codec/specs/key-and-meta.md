# codec: 物理键与元数据头布局规约

定义 `MetaKey`, `Subkey`, ZSet 保序浮点编码, `StreamId`, `9 B` 定长 `MetaValue` 头与 `CollectionVersion` 单调生成器. 对应测试见 [key-and-meta-test.md](./key-and-meta-test.md).

## 1. 核心流程与边界

```mermaid
flowchart LR
    UserKey["逻辑键与 Slot"] --> MetaK["MetaKey: slot:2B + user_key"]
    UserKey --> SubK["Subkey: slot:2B + key_len:4B + user_key + ver:8B + tag + payload"]
    MetaK --> Val["MetaValue: 9B头 + 集合元字段或内联载荷"]
    Val -->|"TTL 判定/更新"| Zero["decode_meta_header / patch_expire_ms 零反序列化"]
```

- **彻底二进制安全**: `MetaKey` 与 `Subkey` 允许 `user_key` 与 `payload` 含 `\x00`/`\x01`/`\xff` 任意字节, `Subkey` 通过 `key_len: 4B BE` 精确界定主名长度; 对集合协议入口另提供显式 `validate_collection_key` (拒 `0x01`) 与 `validate_collection_element` (`<= 65_535 B`) 守卫.
- **零拷贝 TTL 操作**: 所有类型在 `MetaCF` 统一前置 `9 B` 定长头 `[type_flags: 1B][expire_ms: 8B BE]` (`0` 表示永不过期), `TTL` 检查与 `EXPIRE` 改写不接触后置大载荷.

## 2. `MetaKey` 与 `Subkey` 物理编码

| 布局 | 字节格式 (全部整数均为大端序 BE) | 说明 |
| :--- | :--- | :--- |
| `MetaKey` | `[slot_id: 2B][user_key]` | `MetaCF` 主物理键, 同 `Slot` 物理连续 |
| `Subkey` 前缀 | `[slot_id: 2B][key_len: 4B][user_key][version: 8B][sub_tag: 1B]` | 供集合遍历, 计数与范围扫描 |
| `Subkey` 全键 | `[Subkey 前缀][sub_payload]` | `H`=field, `S`=member, `Z`=member, `Y`=score+member, `L`=idx:8B, `X`=StreamId:16B, `C`=chunk_idx:8B |

- **`slot_range_bounds(slot: u16) -> ([u8; 2], Option<[u8; 2]>)`**: 返回 `[slot.to_be_bytes(), (slot + 1).to_be_bytes())` 供 `Slot` 快照与迁移扫描 (`slot = 16383` 仍可上界 `[0x40, 0x00]`; `prefix_upper_bound` 在全 `0xFF` 时返回 `None`).
- **`encode_sortable_score` / `decode_sortable_score`**: 拒绝 `f64::NAN` (`Err(Error::NotFloat)`), 将 `-0.0` 归一化为 `+0.0`, 翻转符号位 (正数翻转最高位, 负数按位全取反) 输出大端 `8 B`, 保证字节序与数学序严格一致.
- **`StreamId { ms: u64, seq: u64 }`**: 按 `[ms: 8B BE][seq: 8B BE]` 编码 (`"-"`, `"+"`, `"<ms>"`, `"<ms>-<seq>"` 双向解析).

## 3. `MetaValue` 9B 定长头与 `VersionGenerator`

- `type_flags: u8`: 低 `4` 位编码 `DataType` (`1=String`, `2=Hash`, `3=Set`, `4=ZSet`, `5=List`, `6=Stream`, `7=Json`), 第 `4` 位 `0x10` 为 `Chunked` 标记 (`InlineString`/`InlineJson` 清除该位, `ChunkedString`/`ChunkedJson` 置位).
- 载荷分布:
  - `InlineString` / `InlineJson`: `9B` 头后紧跟原始字节载荷;
  - `ChunkedString` / `ChunkedJson`: `9B` 头 + `[version: 8B BE][byte_len: 8B BE]`;
  - `Hash` / `Set` / `ZSet`: `9B` 头 + `[version: 8B BE][size: 8B BE]`;
  - `List`: `9B` 头 + `[version: 8B BE][size: 8B BE][head: 8B BE][tail: 8B BE]`;
  - `Stream`: `9B` 头 + `[version: 8B BE][length: 8B BE][last_id: 16B][entries_added: 8B BE][max_deleted_id: 16B]`.
- **`VersionGenerator`**: 生成 `[ts_ms: 42b][node_id: 10b][seq: 12b]` 共 64-bit `CollectionVersion` (构造校验 `node_id <= 1023`), 内部单调时钟状态保障时钟回拨与单毫秒超出 `4096` 次仍严格递增不碰撞.
