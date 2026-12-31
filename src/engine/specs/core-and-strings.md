# 核心执行, String, Bitmap 与 Key 契约

定义 `CommandEngine` 同步执行模型, 可注入 `Clock`, `String`/`Bitmap` 自适应存储形态与 `Key` 生命周期语义.

对应白盒测试清单: [core-and-strings-test.md](./core-and-strings-test.md)

## 1. 同步引擎与时钟契约

```mermaid
flowchart LR
    Call["execute / execute_in_overlay"] --> Meta["校验命令元信息与参数"]
    Meta --> View["StoreView + TxOverlay 读写"]
    View -->|"expire_ms <= now_ms"| Expired["惰性过期视同不存在"]
    View -->|"<= 32 KiB"| Inline["InlineString 写 MetaCF"]
    View -->|"> 32 KiB"| Chunk["ChunkedString 经 SegmentCache 写 SubkeyCF"]
    Inline --> Out["输出 RespValue 与 StorageBatch"]
    Chunk --> Out
```

- `CommandEngine::execute_in_overlay(overlay, cmd, args)` 直接在调用方持有的 `TxOverlay` 上读写, 供 `LuaSandbox` 与 `ATOM.EXEC` 复用;
- `CommandEngine::execute(view, cmd, args)` 创建临时 `TxOverlay`, 执行后返回 `(RespValue, StorageBatch)`;
- `Clock` 提供 `now_ms()` 与 `now_sec_usec()`, 生产默认使用 `SystemClock`, 单测注入 `ManualClock` 控制时间推进与惰性过期; 批处理入口使用 `execute_meta_in_overlay_at`/`execute_readonly_meta_at`/`execute_meta_at` 复用调用方单次 `now_ms`, 保持单命令时钟语义;
- 只读命令的 keyspace 命中/未命中统计由 `TxOverlay::new_direct_tracked` 在单层直写覆盖层内记录, 消除 `ReadLookupView` 二次动态分发并保持 MetaHeader 解码与过期判定一致;
- 惰性过期判断 (`expire_ms > 0 && expire_ms <= now_ms`) 视同键不存在; 纯读命令不向 `TxOverlay` 写入墓碑.

## 2. String 与 Bitmap 契约

- `String` 值未超过 `INLINE_STRING_THRESHOLD_BYTES` (`32 KiB`) 时存为 `MetaValue::InlineString`, 否则晋升为 `MetaValue::ChunkedString` 并按 `4 KiB` 分块写入 `SubkeyCF` (`SubkeyTag::Chunk`), 全零空洞分块不落盘;
- `SETRANGE`, `SETBIT`, `BITFIELD` 在 `ChunkedString` 上仅加载和写回命中偏移的脏段 (`SegmentCache`), 且在 `InlineString` 越过 `32 KiB` 时自动晋升;
- TTL 规则: `SET` 未带 `KEEPTTL` 且未指定新过期参数时清除原 `expire_ms`; `SETRANGE`, `SETBIT`, `BITFIELD`, `APPEND`, `INCR*`, `DECR*` 严格保留未过期的原 `expire_ms`;
- `BITFIELD` / `BITFIELD_RO` 位序受 `common::is_bitfield_lsb_first()` 编译期开关控制 (`MSB-first` 默认, `--features bitfield-lsb` 切换 `LSB-first`); `SETBIT`/`GETBIT` 恒为字节内 MSB-first (`7 - (offset % 8)`);
- `String` 键允许任意二进制字节 (含 `0x01`), 不受集合键字符限制.
- `INCR`/`DECR`/`INCRBY`/`DECRBY` 对 Inline String 直接切片 `decode_meta_header` 零拷贝解析并用栈上 `itoa::Buffer` 格式化; `SET` 选项解析使用大小写不敏感字节比较避免逐选项堆分配.
- `MGET` 携带 `NO_READ_SNAPSHOT` 并通过单次 `multi_get_pinned` 直读 MetaCF, 保持缺失/过期/错类型返回 Nil 与参数顺序; `STRLEN`/`GETRANGE` 先经 `decode_meta_header` 检查类型与过期, InlineString 直接基于原始字节计算长度/切片, 避免 32 KiB 载荷的无谓复制, ChunkedString 按版本读取分块; `TTL`/`PTTL` 仅读取 Meta 头 `expire_ms`.

## 3. Key, DUMP/RESTORE 与通用指令

- `DEL`/`UNLINK` 恒为 O(1) 仅删除 `MetaCF` 中的 `MetaKey`;
- `EXISTS` 携带 `NO_READ_SNAPSHOT` 并通过单次 `multi_get_pinned` 读取所有 MetaKey 后按 `decode_meta_header` 判断过期计数 (重复键逐次计数); `TYPE` 直接解码 Meta 头输出类型标签, 缺失或过期返回 `none`;
- `EXPIRE`/`PEXPIRE`/`EXPIREAT`/`PEXPIREAT` 支持 `NX`/`XX`/`GT`/`LT`, 原地修改 `9 B` 定长头 `expire_ms`; 非正或已过期时间立即删除键;
- `DUMP` 导出 `RDB` 子集 + `CRC64-Jones` 校验尾; `RESTORE` 遇已存在键且无 `REPLACE` 返回 `Error::BusyKey`, 支持 `ABSTTL` 并对集合恢复强制执行 `0x01`/`65535 B` 守卫;
- `KEYS` 与 `SCAN` 复用 `pubsub::glob_match`, 跳过已过期键; `MATCH` 字面前缀含完整非空 `{hash_tag}` 时精准直跳目标槽前缀区间, `SCAN` 单次受有界原始步进预算 (`[256, 4096]`) 约束并维护 `MetaKey` 断点游标防边扫边删漏键; `TIME` 返回 `[sec_str, usec_str]`, `DBSIZE` 支持零参缓存/全扫及 `DBSIZE SCAN` 刷新, `FLUSHDB`/`FLUSHALL` 清理 `MetaCF` 并归零键空间缓存.
