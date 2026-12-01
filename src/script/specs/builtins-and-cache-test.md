# 内置库, 类型转换与脚本缓存白盒测试

本测试契约验证 [builtins-and-cache.md](./builtins-and-cache.md) 中定义的 `SHA-1`, `ScriptCache` LRU, `cjson`, `bit` 与二进制安全双向类型转换.

## 运行命令

```sh
cargo test --lib script::
```

## 场景清单

| 场景名称 | 测试输入与前置条件 | 预期结果 |
| :--- | :--- | :--- |
| [W] `sha1_hex` FIPS 180-4 标准向量 | 输入空串, `"abc"`, `56 B` 标准向量与含 `\0` 字节切片 | 输出 `40` 位小写十六进制摘要严格匹配 FIPS 180-4 向量 |
| [W] `ScriptCache` 精确 LRU 淘汰与大小写命中 | 写满容量后访问早期条目再写入新脚本, 测试大小写 `SHA1` 与 `flush` | 淘汰最久未用条目而非最早写入条目; 大小写 `SHA1` 均可命中; `flush` 清空并递增 `cache_epoch` |
| [W] `cjson` 原生 UTF-8 直出与控制字符转义 | 编解码中文, Emoji, 引号, 控制字符与非法 UTF-8 字节序列 | 中文与 Emoji 原样输出不转 `\uXXXX`, 控制字符准确转义, 非法 UTF-8 按字节兜底转义 |
| [W] `cjson` 数字字符串键保对象与稀疏数组拒绝 | 编解码 `{"1":"a","2":"b"}`, 稀疏整型表与 `128`/`129` 层嵌套表 | 数字字符串键保持 JSON 对象不退化为数组; 稀疏数组与 `129` 层嵌套拒绝报错 |
| [W] `UTF-16` 代理对, `cjson.null` 与 `cjson.safe` | 解码 `\uD83D\uDE00`, 孤立高代理, 比较 `cjson.null` 与调用 `cjson.safe` | 合法代理对解码为 `😀`, 孤立代理报错, `cjson.null` 全局唯一相等, `cjson.safe` 返回 `(nil, err)` |
| [W] `bit` 32 位运算与掩码截断 | 对 `bor`/`band`/`bxor`/`bnot`/`bswap`/`tohex` 传入正负值及 `32`/`33`/`-1` 位移量 | 位运算结果按有符号 32 位扩展且位移量严格按 `shift & 31` 截断 |
| [W] `RespValue` 与 Lua 二进制安全及 `53-bit` 转换 | 双向转换含 `\0` 字符串, `53-bit` 整数, `{ok}`/`{err}`, `RESP2`/`RESP3` 空值与循环表 | 零字节不截断, `53-bit` 整数不失真, 循环表在深度 `128` 拦截报错 |
