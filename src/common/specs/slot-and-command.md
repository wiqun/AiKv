# common: 槽位计算与命令元数据规约

定义 `Slot` CRC16-XMODEM 计算, 二进制安全 `HashTag` 解析, 同槽校验与 v1 精简 `CommandMeta` 注册表. 对应测试见 [slot-and-command-test.md](./slot-and-command-test.md).

## 1. 核心流程与边界

```mermaid
flowchart LR
    Cmd["命令名与参数列表"] --> Look["lookup_bytes 查表 (<=32B 零分配)"]
    Look -->|"未知命令"| Unk["Error::UnknownCommand"]
    Look -->|"命中 CommandMeta"| Arity["check_arity 校验参数个数"]
    Arity --> Keys["extract_keys 提取目标键"]
    Keys --> Tag["hash_tag -> crc16 & 0x3FFF"]
    Tag -->|"跨槽"| Cross["Error::CrossSlot"]
    Tag -->|"同槽或无键"| Ready["进入并发锁与命令执行"]
```

- **二进制安全 `HashTag`**: 允许任意字节序列 (`\x00`, `\x01`, `\xff`) 作为键名, 仅按首个 `{` 与其后首个 `}` 解析分片标签; 空 `{}` 或无闭合 `}` 一律退化为整键计算 `Slot`.
- **v1 精简命令边界**: 注册表仅收录生产必需命令与已拍板补齐的能力 (`Streams`, `PubSubHub`, `JSON.*`, `ATOM.EXEC`, `DUMP`/`RESTORE`), 显式裁剪阻塞命令, 多键集合运算, 原生 `MULTI`/`EXEC`/`WATCH`, `SORT`, `SWAPDB`/`MOVE`, `MIGRATE` 与 `FT.*`.

## 2. 槽位与标签接口

```rust
pub const SLOT_COUNT: u16 = 16_384;
pub const SLOT_MASK: u16 = 16_383;

pub fn crc16(data: &[u8]) -> u16;
pub fn hash_tag(key: &[u8]) -> &[u8];
pub fn key_slot(key: &[u8]) -> u16;
pub fn single_slot<'a, I>(keys: I) -> Result<Option<u16>>
where
    I: IntoIterator<Item = &'a [u8]>;
```

- **`crc16`**: 采用 Redis Cluster 标准 CRC16-XMODEM (多项式 `0x1021`, 初值 `0`), `crc16(b"123456789") == 0x31C3`.
- **`hash_tag`**: 扫描首个 `{` (下标 `start`); 若其后存在首个 `}` (下标 `end`) 且 `end > start + 1`, 返回 `&key[start + 1..end]`, 否则返回原 `key`.
- **`single_slot`**: 空迭代器返回 `Ok(None)`; 全部键映射到相同槽号 `s` 返回 `Ok(Some(s))`; 遇到不同槽号立即返回 `Err(Error::CrossSlot)`.

## 3. 命令元数据与键提取接口

```rust
pub enum CommandCategory {
    String,
    Bitmap,
    Hash,
    List,
    Set,
    ZSet,
    Stream,
    Json,
    Key,
    Script,
    PubSub,
    Transaction,
    Server,
    Cluster,
}

pub struct CommandFlags(u16); // READONLY, WRITE, FAST, ADMIN, DENYOOM, NOSCRIPT, PUBSUB, MOVABLEKEYS, ALLOW_STALE, NO_READ_SNAPSHOT, OFFLOAD_BLOCKING, ENGINE_SERVER

pub enum DirectWritePolicy {
    Never,
    Always,
    ExactArgs(usize),
    MaxArgs(usize),
}

pub enum KeySpec {
    None,
    Range { first: usize, last: isize, step: usize },
    Counted { count_arg: usize, first_key: usize },
    Dynamic,
}

pub struct CommandMeta {
    pub name: &'static str,
    pub category: CommandCategory,
    pub arity: isize,
    pub flags: CommandFlags,
    pub key_spec: KeySpec,
    pub direct_write: DirectWritePolicy,
}

pub fn lookup(name: &str) -> Option<&'static CommandMeta>;
pub fn lookup_bytes(name: &[u8]) -> Option<&'static CommandMeta>;
pub fn all_commands() -> &'static [CommandMeta];
pub fn command_count() -> usize;
pub fn check_arity(meta: &CommandMeta, argc: usize) -> Result<()>;
pub fn extract_keys<'a>(meta: &CommandMeta, args: &'a [&'a [u8]]) -> Result<Vec<&'a [u8]>>;
pub fn is_readonly_command(name: &str) -> bool;
```

- **查表与零堆分配**: `lookup_bytes` 对长度 `<= 32` 字节的命令名在栈上完成 ASCII 大写折叠并查询索引, 零堆分配; 超长或非 ASCII 字节安全回退 `None` / 常规查找.
- **`arity` 语义**: `argc` 包含命令名本身; `meta.arity > 0` 要求 `argc == meta.arity as usize`, `meta.arity < 0` 要求 `argc >= (-meta.arity) as usize`; 不满足返回 `Err(Error::WrongArity(_))`.
- **`KeySpec` 提取规则**: `args` 为去掉命令名后的参数切片 (`args.len() + 1 == argc`):
  - `Range { first, last, step }`: 按 `1`-based 位置转换 (`arg_idx = pos - 1`), `last < 0` 表示 `argc as isize + last`, 若 `step == 0` 仅取 `first`;
  - `Counted { count_arg, first_key }`: 将 `args[count_arg - 1]` 解析为非负 `usize` 作为键数 `n`, 若解析失败, 为负或可用参数不足 `n` 个, 返回 `Err(Error::Syntax(_))` / `Err(Error::NotInteger)` / `Err(Error::WrongArity(_))`;
  - `None` 与 `Dynamic` (如 `ATOM.EXEC`): 返回空列表, 由执行层按 JSON 批内子命令解析目标键;
  - `TIME`, `PING`, `ECHO` 必须携带 `CommandFlags::READONLY`, 以支持在 `EVAL_RO` 或只读脚本上下文中调用.
- **`NO_READ_SNAPSHOT` 直读契约**: `MGET`/`ZMSCORE`/`SMISMEMBER`/`EXISTS` 及单键直读命令 (`GET`/`TYPE`/`STRLEN`/`TTL`/`PTTL`) 不创建 `DataSnapshot`; 多键命令必须在单次 `StoreView::multi_get_pinned` 调用内完成读取, 借助底层单次 `committed_seq`/`SuperVersion` 保证命令内一致快照与覆盖层未提交写入可见性; `GETRANGE` 因跨 `ChunkedString` 多分块仍需 `DataSnapshot`.
