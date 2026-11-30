# codec: 物理键与元数据头布局 测试说明

本文件对应 [key-and-meta.md](./key-and-meta.md), 说明 `MetaKey`, `Subkey`, ZSet 保序浮点, `StreamId`, `MetaValue` 零拷贝头操作与 `VersionGenerator` 的白盒测试场景.

## 1. 测试代码位置与运行命令

- **代码位置**: `src/codec/{key,meta}.rs` 底部 `#[cfg(test)] mod tests`.
- **按需执行命令**:

```sh
cargo test --lib codec::key
cargo test --lib codec::meta
```

## 2. 测试场景清单

| 场景名称 | 测试输入与前置条件 | 预期结果 |
| :--- | :--- | :--- |
| `[W] 二进制安全 `MetaKey` 与 `Subkey` 往返` | 构造含 `\x00`/`\x01`/`\xff` 的主名与子载荷编解码 `MetaKey`, `Subkey`, 以及全部 `7` 种 `SubkeyTag` | 解码精准还原 `(slot, user_key, version, tag, payload)`, 长度前缀绝不截断错位 |
| `[W] `Slot` 区间边界与集合协议守卫` | 测试 `slot = 0`/`16383`, 全 `0xFF` 的 `prefix_upper_bound`, 含 `0x01` 集合键与 `65535`/`65536` 字节元素 | 区间上界准确且全 `0xFF` 返回 `None`; `0x01` 键与 `65536 B` 元素被拒绝, `65535 B` 放行 |
| `[W] 保序 `f64` 编码与 `StreamId` 解析` | 依次编码 `-inf`, `-10.5`, `-0.0`, `+0.0`, `0.5`, `(1u64<<53)-1`, `+inf`, `NaN` 及多组 `StreamId` 字符串 | 字节序与数值全序严格一致, `-0.0` 归一 `+0.0`, `NaN` 报错, `StreamId` 合法解析并拦截非法格式 |
| `[W] `MetaValue` 全类型往返与零拷贝改写` | 编解码全部 `9` 种 `MetaValue` 布局, 在不反序列化载荷下调用 `decode_meta_header`, `patch_expire_ms`, `decode_meta_version` | 全部类型双向完全一致, 原地改写 `expire_ms` 仅修改 `1..9` 字节且版本号读取无误 |
| `[W] `VersionGenerator` 单调性与防碰撞` | 校验 `node_id > 1023` 报错, 模拟时钟回拨 `100 ms` 与同毫秒连续生成 `5000` 个版本, 对比不同 `node_id` | 时钟回拨与毫秒溢出下严格单调递增, 不同 `node_id` 永不碰撞 |
