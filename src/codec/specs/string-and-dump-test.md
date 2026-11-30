# codec: 自适应分块 String 与 DUMP / RESTORE 测试说明

本文件对应 [string-and-dump.md](./string-and-dump.md), 说明分块坐标换算, `GETRANGE` 负索引归一化与 `DUMP` / `RESTORE` RDB+CRC64 编解码的白盒测试场景.

## 1. 测试代码位置与运行命令

- **代码位置**: `src/codec/{string,dump}.rs` 底部 `#[cfg(test)] mod tests`.
- **按需执行命令**:

```sh
cargo test --lib codec::string
cargo test --lib codec::dump
```

## 2. 测试场景清单

| 场景名称 | 测试输入与前置条件 | 预期结果 |
| :--- | :--- | :--- |
| `[W] 分块阈值判定与坐标换算` | 输入 `32 KiB`, `32 KiB + 1`, `1.5 MiB` 跨块偏移以及多组正负越界 `GETRANGE` 索引 | 严格在 `> 32 KiB` 触发晋升; 分块下标与块内偏移精确对应 `4 KiB` 对齐; 负索引与空串边界符合 Redis 语义 |
| `[W] `CRC64-Jones` 标准向量校验` | 输入 `b"123456789"` 调用 `crc64_jones()` | 返回 `0xe9c6d914c4b8d9ca` |
| `[W] `DumpValue` 全类型 RDB 往返` | 构造含二进制字节的 `String`, `List`, `Set`, `ZSet`, `Hash`, `Json`, `Stream` 七类对象并执行 `encode_dump` -> `decode_dump` | 全部类型双向完整还原, 包含 `ZSet` 负分与高精度分值 |
| `[W] `DUMP` 篡改拦截与整数编码兼容` | 对合法 payload 翻转任意字节, 截断尾部或修改 RDB 版本; 另构造标准 Redis `0xC0`/`0xC1`/`0xC2` 整数编码 `String` payload | 损坏或篡改载荷一律返回 `Err(Error::Command(_))`; 标准整数编码载荷正常解码为十进制字符串 |
