# 内置库, 类型转换与脚本缓存规约

本规约定义 `sha1_hex` 与 `ScriptCache`, `cjson` (含 `cjson.safe`), `bit` 32 位位运算库以及二进制安全的 `RespValue` <-> Lua 类型双向转换规则.

## 1. `sha1_hex` 与 `ScriptCache`

```mermaid
flowchart LR
    Req["EVAL / EVALSHA / SCRIPT LOAD"] -->|"EVALSHA"| Lookup["大小写不敏感 SHA1 查表"]
    Lookup -->|"命中"| Hit["更新访问序号并投递运行"]
    Lookup -->|"未命中"| NoScript["返回 NOSCRIPT"]
    Req -->|"EVAL / SCRIPT LOAD"| Compile["工作线程语法校验与缓存"]
    Compile -->|"满容"| Evict["精确 LRU 淘汰最久未用"]
```

- **摘要算法**: 内置纯 Rust FIPS 180-4 `SHA-1` 计算, 输出 `40` 字符小写十六进制字符串, 支持任意含 `\0` 的原始脚本字节切片.
- **LRU 脚本缓存**:
  - 上限默认 `4096` (由 `ScriptConfig::cache_max_scripts` 注入), 按原始 `Bytes` 保存源码;
  - `get` 支持大小写不敏感 `SHA1` 查询, 读路径仅原子更新访问序号;
  - `insert_bytes` 满容时淘汰最久未用条目实现精确 LRU;
  - `flush` 清空全量缓存并原子递增全局 `cache_epoch`;
  - `SCRIPT LOAD` 先交由工作线程校验 Lua 语法合法性, 校验通过后再写入 `ScriptCache`.

## 2. `cjson` 与 `cjson.safe` 契约

- **UTF-8 直出与控制字符转义**: 编码合法 UTF-8 字符串时原样输出中文与 Emoji, 严禁转为 `\uXXXX`; 仅转义 `"`, `\`, `\b`, `\f`, `\n`, `\r`, `\t`, `< 0x20` 控制字符与 `0x7f`; 非法 UTF-8 字节序列按 `\u00XX` 兜底转义.
- **数字字符串键保对象**:
  - 编码阶段仅将 Lua 数值正整数键 (`Integer >= 1` 或整数 `Number >= 1`) 视作数组候选, 任何 Lua `String` 键 (如 `"1"`, `"2"`) 严格编码为 JSON 对象;
  - 解码 JSON 对象时始终使用 `lua.create_string(key.as_bytes())` 写入表键 (无转义字符串走零拷贝切片路径), 严禁将 `"1"` 隐式转换为整数索引 `1`.
- **稀疏数组与嵌套保护**:
  - 编码纯正整数键数组时若 `max_index > 10 && max_index > count * 2`, 拒绝并返回稀疏数组错误;
  - 编解码递归深度上限 `128`, 超限立即报错防止栈溢出;
  - 编码非有限浮点数 (`NaN`/`Inf`) 拒绝报错.
- **`UTF-16` 代理对与 `cjson.null`**:
  - 解码 `\uD800..=\uDBFF` 高代理时必须配对读取后续 `\uDC00..=\uDFFF` 低代理合成合法 Unicode 标量值, 孤立代理立即报错;
  - `cjson.null` 为全局唯一不可变空值标识, 与 `nil` 严格区分并编码为 `null`.
- **`cjson.safe`**: 提供相同 `encode` / `decode` / `null`, 出错时返回 `(nil, err_msg)` 而非抛出异常.

## 3. `bit` 32 位位运算库

- 提供完整 `12` 个函数: `tobit`, `bnot`, `band`, `bor`, `bxor`, `lshift`, `rshift`, `arshift`, `rol`, `ror`, `bswap`, `tohex`.
- 所有输入经 `rem_euclid(2^32)` 规范化为 `u32`, 数值返回值按有符号 `i32` 扩展为 Lua 整数.
- `lshift`, `rshift`, `arshift`, `rol`, `ror` 位移量严格按 `shift & 31` 掩码截断.
- `tohex(x, [n])` 支持默认 `8` 位小写, 负宽度输出大写, `n = 0` 返回空串, 宽度绝对值上限 `8`.

## 4. `RespValue` <-> Lua 双向转换

- **二进制安全**: 所有 Lua 字符串经 `as_bytes()` 原样转为 `Bytes`, 完整保留 `\0` 字节; `53-bit` 整数按精确十进制格式化, 避免科学计数法失真.
- **RESP -> Lua**:
  - `SimpleString(s)` -> `{ ok = s }`, `Error(e)` -> `{ err = e }`;
  - `Integer(i)` -> Lua `Integer(i)`, `BulkString(Some(b))` -> Lua `String(b)`;
  - `BulkString(None)` / `Null` / `Array(None)` -> RESP2 映射为 `false`, RESP3 映射为 `nil`;
  - `Array(Some(items))` -> `1..=N` 连续表.
- **Lua -> RESP**:
  - `nil` / `false` -> `BulkString(None)`, `true` -> `Integer(1)`;
  - `Integer(i)` -> `Integer(i)`, 有限 `Number(n)` 在 `i64` 范围内截断为 `Integer(n.trunc() as i64)`;
  - `Table`: 优先识别 `err` 字符串键为 `RespValue::Error`, 其次 `ok` 字符串键为 `RespValue::SimpleString`, 否则从索引 `1` 顺序读取至首个 `nil` 构造 `RespValue::Array`;
  - 表递归深度上限 `128`, 拦截自引用循环表.

对应组件白盒测试见 [builtins-and-cache-test.md](./builtins-and-cache-test.md).
