# common: 槽位计算与命令元数据 测试说明

本文件对应 [slot-and-command.md](./slot-and-command.md), 说明 `crc16`, `hash_tag`, `single_slot` 与 `CommandMeta` 注册表的白盒测试场景.

## 1. 测试代码位置与运行命令

- **代码位置**: `src/common/{slot,command}.rs` 底部 `#[cfg(test)] mod tests`.
- **按需执行命令**:

```sh
cargo test --lib common::slot
cargo test --lib common::command
```

## 2. 测试场景清单

| 场景名称 | 测试输入与前置条件 | 预期结果 |
| :--- | :--- | :--- |
| `[W] CRC16 标准向量与 `Slot` 掩码` | 输入 `b"123456789"` 与多组常规键调用 `crc16()` 和 `key_slot()` | `crc16(b"123456789") == 0x31C3`, `key_slot` 恒落在 `0..16384` 内 |
| `[W] 二进制安全 `HashTag` 边界提取` | 输入 `{user1000}.following`, `foo{}{bar}`, `foo{{bar}}zap`, `foo{bar}{zap}`, `{}foo`, `foo{`, 空切片及含 `\x00`/`\x01`/`\xff` 二进制键 | 仅首个非空 `{...}` 生效, 空 `{}` 与未闭合 `{` 退化为全键, 二进制字节完整保留 |
| `[W] `single_slot` 同槽与跨槽拦截` | 分别传入空迭代器, 同 `HashTag` 多键及不同槽位多键 | 空集合返回 `Ok(None)`, 同槽返回 `Ok(Some(slot))`, 跨槽返回 `Err(Error::CrossSlot)` |
| `[W] 命令表不变量与裁剪红线校验` | 遍历 `all_commands()` 校验命令名全大写唯一, 并查验已裁剪僵尸命令列表 | 无重复名且全大写, `command_count() == all_commands().len()`, 阻塞/集合多键/原生事务/`SORT`/`MIGRATE`/`FT.*` 均不存在 |
| `[W] 大小写不敏感查表与超长安全回退` | 分别使用全大写, 混合大小写, 超 `32 B` 命令名与未知命令调用 `lookup` / `lookup_bytes` | 已知命令大小写不敏感命中相同静态元数据, `TIME`/`PING`/`ECHO` 含 `READONLY`, `ATOM.EXEC` 为 `Dynamic`, 超长未知命令安全返回 `None` |
| `[W] `check_arity` 与 `extract_keys` 边界校验` | 对定长命令, 变长命令, `Range`, `Counted` (`EVAL`/`EVALSHA`) 传入合法与越界/负值/非整数参数 | `arity` 不符返回 `Err(Error::WrongArity(_))`, `Range` 与 `Counted` 精确产出目标键切片, 非法 `numkeys` 显式报错 |
| `[W] 只读批量命令 `NO_READ_SNAPSHOT` 策略` | 查询 `MGET`/`ZMSCORE`/`SMISMEMBER`/`EXISTS`/`GET`/`TYPE`/`STRLEN`/`TTL`/`PTTL` 与 `GETRANGE` 的 `needs_read_snapshot()` | 多键批量直读与单键元信息命令不创建快照; `GETRANGE` 仍保留快照 |
