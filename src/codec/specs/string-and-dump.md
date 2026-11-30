# codec: 自适应分块 String 与 DUMP / RESTORE 规约

定义 `InlineString` / `ChunkedString` 分块坐标换算以及基于 `Redis RDB` 子集 + `CRC64-Jones` 校验尾的 `DUMP` / `RESTORE` 编解码契约. 对应测试见 [string-and-dump-test.md](./string-and-dump-test.md).

## 1. 核心流程与边界

```mermaid
flowchart LR
    Str["String/Json 长度或写入偏移"] -->|"<= 32 KiB"| Inline["InlineString 单 KV"]
    Str -->|"> 32 KiB"| Chunk["ChunkedString 4 KiB 稀疏分块"]
    Chunk -->|"normalize_slice_bounds + chunk_range"| Seg["仅定位受影响分块下标"]
    Obj["DumpValue 逻辑对象"] -->|"encode_dump"| RDB["RDB版本 + 类型载荷 + 0x0B + CRC64"]
    RDB -->|"decode_dump 验版本号与 CRC64"| Obj
```

- **固定 `4 KiB` 稀疏分块**: `CHUNKED_STRING_SEGMENT_BYTES = 4096` 与底层存储引擎 `block_size` 对齐; `should_promote_chunked(len_after_write)` 当且仅当 `len_after_write > INLINE_STRING_THRESHOLD_BYTES` (`32 KiB`) 返回 `true`.
- **`DUMP`/`RESTORE` 完整性边界**: 尾部固定 `[rdb_version_le: u16 = 9][crc64_jones_le: u64]` 共 `10 B`, 任意长度不足, 未知类型字节, 不支持版本或 CRC64 不匹配一律返回 `Err(Error::Command("DUMP payload version or checksum error"))`.

## 2. 分块坐标换算与 `DUMP` 接口

```rust
pub fn should_promote_chunked(total_len: usize) -> bool;
pub fn chunk_index_and_offset(byte_offset: usize) -> (u64, usize);
pub fn chunk_range_for_slice(start: usize, end_exclusive: usize) -> std::ops::RangeInclusive<u64>;
pub fn normalize_slice_bounds(total_len: usize, start: isize, end: isize) -> Option<(usize, usize)>;

#[derive(Debug, Clone, PartialEq)]
pub enum DumpValue {
    String(Vec<u8>),
    List(Vec<Vec<u8>>),
    Set(Vec<Vec<u8>>),
    ZSet(Vec<(Vec<u8>, f64)>),
    Hash(Vec<(Vec<u8>, Vec<u8>)>),
    Json(Vec<u8>),
    Stream(Vec<(StreamId, Vec<(Vec<u8>, Vec<u8>)>)>),
}

pub fn crc64_jones(data: &[u8]) -> u64;
pub fn encode_dump(value: &DumpValue) -> Result<Vec<u8>>;
pub fn decode_dump(payload: &[u8]) -> Result<DumpValue>;
```

- **`normalize_slice_bounds`**: 遵循 Redis `GETRANGE` 闭区间语义: 负索引映射为 `total_len as isize + idx` (再下钳制至 `0`), `end` 上钳制至 `total_len - 1`; 若 `total_len == 0` 或 `start > end` 返回 `None`, 否则返回闭区间 `(start, end)`.
- **`encode_dump` / `decode_dump`**: 采用 Redis RDB `length` 变长编码 (`00` 6-bit / `01` 14-bit / `10` 32/64-bit) 与字符串编码, `decode_dump` 额外兼容标准 Redis `0xC0`/`0xC1`/`0xC2` 整数编码字符串以提升跨实例迁移兼容性.
