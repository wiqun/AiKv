# protocol 组件

零 `$O(N^2)$` 拷贝的 `RESP2` / `RESP3` 流式增量协议解析与编码组件, 负责在线字节帧与 `RespValue` 结构化请求/响应之间的高效双向转换.

## 1. 职责与边界

- **做什么**:
  - 定义 `RespValue` (`RESP2` 与 `RESP3` 全部 17 个变体), `ProtocolVersion` (`Resp2` 默认 / `Resp3`) 与 `ParseLimits`;
  - 提供基于游标推进与 `BytesMut` 零拷贝切片分离的增量 `RespParser`, 支持普通 `Array`, `Inline` 文本命令与分片到达大帧 (`1.5 MiB+`) 解析;
  - 提供基于 `itoa`/`ryu` 的零中间分配 `encode` / `encode_bytes` 编码器, 支持 `RESP3 -> RESP2` 语义降级与 `\r\n` 帧注入清洗.
- **不做什么**:
  - 不依赖 `tokio` 或任何异步网络 I/O 句柄, 不执行命令路由, 不访问存储引擎或集群状态.

## 2. 依赖关系

- **下游依赖**: `common` (错误类型 `Error`/`Result`).

## 3. 核心对外抽象

- `ProtocolVersion`: `Resp2` / `Resp3` 协议版本枚举
- `RespValue`: `RESP2` 与 `RESP3` 统一协议值枚举及 `into_command_args()` 提取器
- `ParseLimits`: 单帧 Bulk 长度, 读缓冲上限与嵌套深度 DoS 限制
- `RespParser`: 流式增量解析器 (`feed`, `parse_next`, `buffered_len`, `clear`)
- `encode` / `encode_bytes`: 按 `ProtocolVersion` 编码为 RESP 字节流

## 4. 关联决策与详细契约导航

- 关联决策: [ADR-0001](../../.agents/adr/0001-layered-dag-and-sync-command-engine.md).
- 流式解析与编码规约: [specs/resp-codec.md](./specs/resp-codec.md) | 对应组件白盒: [specs/resp-codec-test.md](./specs/resp-codec-test.md)
