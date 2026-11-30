# protocol: RESP2 / RESP3 流式增量编解码 测试说明

本文件对应 [resp-codec.md](./resp-codec.md), 说明 `RespParser` 分片粘包解析, DoS 边界拦截, `RESP2`/`RESP3` 双向编码与命令参数提取的白盒测试场景.

## 1. 测试代码位置与运行命令

- **代码位置**: `src/protocol/{types,parser,encoder}.rs` 底部 `#[cfg(test)] mod tests`.
- **按需执行命令**:

```sh
cargo test --lib protocol::
```

## 2. 测试场景清单

| 场景名称 | 测试输入与前置条件 | 预期结果 |
| :--- | :--- | :--- |
| `[W] 大帧分片与 Pipeline 粘包增量解析` | 1) 将 `1.5 MiB` `BulkString` 拆为 `24` 个 `64 KiB` 分片喂入 `RespParser`; 2) 单次喂入 `100` 条混合命令粘包帧 | 半包期间稳定返回 `Ok(None)`, 最后一片到达精确产出完整 `Bytes`; `100` 条 Pipeline 命令无遗漏无错位连续产出 |
| `[W] RESP2 与 RESP3 全变体编解码及版本降级` | 对全部 `17` 种 `RespValue` 分别以 `ProtocolVersion::Resp3` 和 `ProtocolVersion::Resp2` 编码并重新解析 | `Resp3` 往返完全保真; `Resp2` 按契约正确降级 `Null`/`Boolean`/`Double`/`Map`/`Set`/`Push`/`Attribute` |
| `[W] 内联文本命令与引号参数解析` | 喂入 `PING\r\n`, 空行 `\r\n`, 单双引号含空格内联命令与未闭合引号 | 空行安全跳过, 合法内联命令转为 `Array(Some(...))`, 未闭合引号返回 `Err(Error::Protocol(_))` |
| `[W] DoS 深度/长度/缓冲越界与帧注入清洗` | 构造超过 `max_bulk_len`, `max_buffer_size`, `max_parse_depth`, 负长度 `< -1`, 错误 CRLF 尾符与含 `\r\n` 的错误字符串 | 非法输入一律返回 `Err(Error::Protocol(_))`, 编码输出不含多余 `\r`/`\n` 行断裂 |
| `[W] 命令参数提取边界校验` | 调用 `into_command_args()` 解析合法请求, 空数组, 含 `Null` 或嵌套 `Array` 元素 | 合法请求返回 `(cmd, args)`, 非法格式返回 `Err(Error::Protocol(_))` |
