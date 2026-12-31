# 核心执行, String, Bitmap 与 Key 白盒测试

对应契约: [core-and-strings.md](./core-and-strings.md)

## 运行命令

```sh
cargo test --lib engine::
cargo test --lib --all-features engine::
```

## 场景清单

| 场景名称 | 测试输入与前置条件 | 预期结果 |
| :--- | :--- | :--- |
| [W] `SET` 覆写清 TTL 与 `KEEPTTL` 保留 | 对带 TTL 的键分别执行裸 `SET`, `SET KEEPTTL`, `SETRANGE`, `APPEND` 与 `INCR` | 裸 `SET` 后 `TTL == -1`, `SET KEEPTTL` 与就地修改类命令保留剩余 TTL |
| [W] `InlineString` 到 `ChunkedString` 自适应晋升 | 写入 `16 KiB` 内联串与 `1.5 MiB` 分块串, 并在跨界偏移执行 `SETRANGE` 与 `GETRANGE` | 越过 `32 KiB` 阈值自动晋升分块存储, 局部写回仅产出命中脏分块 |
| [W] 二进制安全键 `0x01` 与 `MSETNX` 原子性 | 构造含 `0x01` 字节的 `String` 键读写, 以及部分键已存在的 `MSETNX` 批次 | 含 `0x01` 的 `String` 键正常往返; `MSETNX` 任一键已存在则整批拒绝写入 |
| [W] `MGET` 批量点查混合行态与异常过滤 | 单次 `MGET` 同时读取 `InlineString`, `ChunkedString`, 惰性过期键, 缺失键与 `Hash` 错型键 | 通过单次批量底层点查返回准确值与 Nil 占位, 过期键与错型键按 Redis 语义返回 Nil |
| [W] `INCR*` 边界, TTL 与错误语义 | 顺序执行 `INCR`/`INCRBY`/`DECR`/`DECRBY`, 覆盖新建, 保留 TTL, 过期重置, 非整数, 溢出, 错类型与大 String 分块路径 | 返回整数精确, 过期键视同 0 新建, 非整数/溢出返回 `NotInteger`, 错类型返回 `WrongType`, 原有有效 TTL 保留 |
| [W] `MGET` 未提交 overlay 覆盖与重复键顺序 | 在共享 `TxOverlay` 中写入两个键后执行含缺失/重复键的 `MGET` | 未提交覆盖写入立即可见, 重复键逐项返回且响应顺序精确 |
| [W] 元信息命令零拷贝 Header 语义与 overlay | 对 28 KiB Inline / 40 KiB Chunked String, 过期键, Hash 错型, 缺失键与 overlay 未提交写执行 `EXISTS`/`TYPE`/`TTL`/`PTTL`/`STRLEN`/`GETRANGE` | 长度与切片精确, 过期优先返回空/0/`-2`/`none`, 错类型按原命令返回 `WrongType` 或 `-1`/类型标签, 重复 `EXISTS` 逐次计数, overlay 写入与删除一致可见 |
| [W] `SETBIT`/`BITFIELD`/`BITPOS` 位序开关等价 | 在默认 `MSB-first` 与 `--features bitfield-lsb` 下执行 `SETBIT`, `BITFIELD` 与 `BITPOS` | 默认 `MSB` 断言 `0x04`, `bitfield-lsb` 断言 `0x20` 翻转等价, `BITPOS ... BIT` 精确定位 |
| [W] `BITFIELD` 溢出策略与 `BITFIELD_RO` 只读约束 | 构造 `WRAP`, `SAT`, `FAIL` 溢出边界以及含写子命令的 `BITFIELD_RO` | 溢出语义对齐 Redis, `BITFIELD_RO` 拒绝写子命令, 写操作保留既有 TTL |
| [W] `ManualClock` 惰性过期与 `EXPIRE` 条件标志 | 写入带 TTL 键后推进 `ManualClock`, 并组合测试 `NX`/`XX`/`GT`/`LT` | 到期后读返空且不写入脏墓碑, 条件标志按目标状态准确生效 |
| [W] `DUMP`/`RESTORE` 全类型往返与守卫拦截 | 导出并恢复 `7` 种数据类型, 并注入无 `REPLACE` 冲突, 超长元素与含 `0x01` 集合键 | 全类型往返一致, 冲突返回 `BUSYKEY`, 越界或含 `0x01` 的集合恢复被拒绝 |
| [W] `DBSIZE`/`KEYS`/`SCAN`/`FLUSHDB` 全库扫描绕过缓存填充 | 冷 SST 刷盘预热后执行 `DBSIZE`, `KEYS`, `SCAN`, `FLUSHDB`, 并以 `GET`/`HGETALL` 作正对照 | 全库扫描返回准确结果且 `BlockCache` 插入增量为 `0`, `GET`/`HGETALL` 正常填充缓存 |
| [W] `SCAN`/`KEYS` 有界步进与 `{hash_tag}` 前缀直跳 | 在 1,000 噪声键 + 15 目标标签键下执行 `{tag}:*` 精确匹配, 全通配符空命中分页及 `{}` 空标签回退 | `{tag}` 精确直跳扫描 `< 30` 次, 空命中单轮受步进上限约束返回中间游标, `{}` 安全回退全槽不漏键 |
