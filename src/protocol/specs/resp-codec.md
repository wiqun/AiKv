# protocol: RESP2 / RESP3 流式增量编解码规约

定义 `ProtocolVersion`, `RespValue`, `ParseLimits`, 零 `$O(N^2)$` 拷贝增量解析器 `RespParser` 与编码函数. 对应测试见 [resp-codec-test.md](./resp-codec-test.md).

## 1. 核心流程与边界

```mermaid
flowchart LR
    Net["分片网络字节"] -->|"feed / 复用 BytesMut"| Buf["读缓冲"]
    Buf -->|"游标推进 + memchr"| Check{"帧完整?"}
    Check -->|"半包"| Wait["返回 Ok(None) 等待续传"]
    Check -->|"完整"| Split["split_to().freeze() 零拷贝切片"]
    Check -->|"超限/非法"| Err["Error::Protocol"]
    Split --> Val["RespValue"]
    Val -->|"encode 按版本降级"| Out["RESP2 / RESP3 输出帧"]
```

- **零 `$O(N^2)$` 拷贝**: `RespParser` 直接在内部单个 `BytesMut` 缓冲上推进读取, 仅当帧边界完整时消费已读前缀, 并将 `BulkString` / `VerbatimString` 直接 `split_to().freeze()` 为零拷贝 `Bytes` 切片; 遇到半包时保留完整缓冲直接返回 `Ok(None)`, 绝不反复整包拷贝.
- **DoS 安全上限**: `ParseLimits` 默认限制 `max_bulk_len = 512 MiB`, `max_buffer_size = 64 MiB` (允许单帧大 `BulkString` 在不超过 `max_bulk_len` 前暂存), `max_parse_depth = 64`; 嵌套聚合深度, 负长度 (`< -1`), 非法长度或缺失 `\r\n` 结尾一律返回 `Error::Protocol`.
- **帧注入防护**: 编码 `SimpleString` 与 `Error` 时清洗 `\r` 与 `\n` 为空格, 防止协议行注入.

## 2. 数据结构与接口定义

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ProtocolVersion {
    #[default]
    Resp2,
    Resp3,
}

#[derive(Debug, Clone, PartialEq)]
pub enum RespValue {
    SimpleString(String),
    Error(String),
    Integer(i64),
    BulkString(Option<Bytes>),
    Array(Option<Vec<RespValue>>),
    Null,
    Boolean(bool),
    Double(f64),
    BigNumber(String),
    BulkError(String),
    VerbatimString { format: String, data: Bytes },
    Map(Vec<(RespValue, RespValue)>),
    Set(Vec<RespValue>),
    Push(Vec<RespValue>),
    Attribute { attributes: Vec<(RespValue, RespValue)>, data: Box<RespValue> },
    StreamedString(Vec<Bytes>),
}

pub struct ParseLimits {
    pub max_bulk_len: usize,
    pub max_buffer_size: usize,
    pub max_parse_depth: usize,
}
```

- **`RespParser` 接口**:
  - `RespParser::new(limits: ParseLimits) -> Self` / `Default`;
  - `feed(&mut self, chunk: &[u8]) -> Result<()>`: 追加分片字节, 校验缓冲上限;
  - `parse_next(&mut self) -> Result<Option<RespValue>>`: 尝试解析下一条完整帧 (`Ok(None)` 表示半包需要更多字节);
  - `buffered_len(&self) -> usize` 与 `clear(&mut self)`.
- **`RespValue::into_command_args(self) -> Result<(Bytes, Vec<Bytes>)>`**: 将客户端请求 (`Array` 或 `Inline` 转换结果) 拆解为 `(cmd_name, args)`, 空请求或非文本/Bulk 元素返回 `Error::Protocol`.
- **`RESP3 -> RESP2` 编码降级**: `Null` -> `$-1\r\n`, `Boolean` -> `:1\r\n`/`:0\r\n`, `Double`/`BigNumber` -> `BulkString`, `Map` -> 扁平交替键值的 `Array`, `Set`/`Push` -> `Array`, `BulkError` -> `-ERR ...\r\n`, `Attribute` -> 忽略属性直接编码内层 `data`.
