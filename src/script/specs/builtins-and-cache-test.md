# 内置库, 类型转换与脚本缓存白盒测试

本测试契约验证 [builtins-and-cache.md](./builtins-and-cache.md) 中定义的 `SHA-1`, `ScriptCache` LRU, `cjson`, `bit` 与二进制安全双向类型转换.

## 运行命令

```sh
cargo test --lib script::
```

## 场景清单

| 用例编号 | 覆盖目标 | 核心断言 |
| :--- | :--- | :--- |
| `SCR-CACHE-01` | `sha1_hex` FIPS 180-4 向量 | 空串, `"abc"`, 56B 标准向量与含 `\0` 字节输入摘要匹配 |
| `SCR-CACHE-02` | `ScriptCache` 精确 LRU 与大小写 | 满容访问旧项后优先淘汰最久未用项; 大小写 `SHA1` 均可命中; `flush` 清空并递增 `cache_epoch` |
| `SCR-JSON-01` | `cjson` 原生 UTF-8 与控制字符 | 中文与 Emoji 原样输出不转 `\uXXXX`, 控制字符与引号正确转义, 非法 UTF-8 按字节转义 |
| `SCR-JSON-02` | 数字字符串键保对象与稀疏拒绝 | `{"1":"a","2":"b"}` 往返保持 JSON 对象; 稀疏数组被拒绝; 嵌套 `128` 层合法而 `129` 层拒绝 |
| `SCR-JSON-03` | UTF-16 代理对, `cjson.null` 与 `safe` | `\uD83D\uDE00` 正确解码为 `😀`; 孤立代理报错; `cjson.null` 不可变; `cjson.safe` 返回 `(nil, err)` |
| `SCR-BIT-01` | `bit` 32 位运算与 `shift & 31` | `bor`/`band`/`bxor`/`bnot`/`bswap`/`tohex` 与 `32`/`33`/`-1` 位移掩码行为严格一致 |
| `SCR-CVT-01` | 二进制安全与 `53-bit` 转换 | 含 `\0` 字符串, `53-bit` 整数, `{ok}`/`{err}`, RESP2 `false`/RESP3 `nil` 与循环表深度拦截全通过 |
