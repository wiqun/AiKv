# 核心执行, String, Bitmap 与 Key 白盒测试

对应契约: [core-and-strings.md](./core-and-strings.md)

## 运行命令

```sh
rtk bypass cargo test --lib engine::
rtk bypass cargo test --lib --all-features engine::
```

## 场景清单

| 用例编号 | 覆盖目标 | 预期断言 |
| :--- | :--- | :--- |
| `ENG-STR-01` | `SET` 覆写清 TTL 与 `KEEPTTL` 保留 | 裸 `SET` 后 `TTL == -1`, `SET KEEPTTL` 与 `SETRANGE`/`APPEND`/`INCR` 保留剩余 TTL |
| `ENG-STR-02` | `16 KiB` Inline 与 `1.5 MiB` `ChunkedString` | 大偏移 `SETRANGE`/`GETRANGE` 触发自适应晋升, 局部写回仅产出脏分块 |
| `ENG-STR-03` | 二进制键 `0x01` 与 `MSETNX` 原子性 | 含 `0x01` 的 String 键正常读写; `MSETNX` 任意键存在则整批不写入 |
| `ENG-BIT-01` | `SETBIT`/`BITFIELD`/`BITPOS` 与 MSB/LSB | 默认 MSB 断言 `0x04`, `--features bitfield-lsb` 断言 `0x20` 翻转等价, `BITPOS ... BIT` 定位与归零 |
| `ENG-BIT-02` | `BITFIELD` 溢出模式与 `BITFIELD_RO` | `WRAP`/`SAT`/`FAIL` 对齐 Redis 语义; `BITFIELD_RO` 拒绝写子命令; 写后保留 TTL |
| `ENG-KEY-01` | `ManualClock` 惰性过期与 `EXPIRE` 标志 | 到期后读返空, `NX`/`XX`/`GT`/`LT` 按条件生效 |
| `ENG-KEY-02` | `DUMP`/`RESTORE` 全类型与守卫 | 7 种类型往返一致, 无 `REPLACE` 返回 `BUSYKEY`, 集合超长/含 `0x01` 被拒绝 |
