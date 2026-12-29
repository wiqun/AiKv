# common 组件

基础公共组件, 为 `AiKv` 全仓提供类型化错误, 分层配置模型, 共享编码常量, `Slot`/`HashTag` 路由计算, 精简命令元数据表, 编译期位序开关与实例级无锁原子指标.

## 1. 职责与边界

- **做什么**:
  - 定义 `Error` 与 `Result`, 统一映射 RESP 错误前缀与换行清洗, 透传 `std::io::Error` 与 `aidb::Error`;
  - 定义 `AiKvConfig` (`ServerConfig`, `StorageConfig`, `ScriptConfig`, `ClusterConfig`), 共享阈值常量与编译期 `BITFIELD` 位序开关 (`BitfieldBitOrder`);
  - 定义 `Slot` (`0..16384`) CRC16-XMODEM 计算, 二进制安全 `HashTag` 提取与同槽一致性校验;
  - 定义 v1 精简 `CommandMeta` 注册表, 零堆分配字节查表, 参数个数校验与键位置提取;
  - 定义实例级无锁原子 `ServerMetrics` 与 `MetricsSnapshot`.
- **不做什么**:
  - 不依赖任何上层组件 (`protocol`, `codec`, `pubsub`, `storage`, `engine`, `script`, `cluster`, `server`), 不维护全局可变静态状态, 不包含 `unsafe` 代码, 不绑定异步运行时或 OTel SDK.

## 2. 依赖关系

- **下游依赖**: 无 (仓内最底层基础组件, 仅复用上游 `AiDb` 的 `Error`, `CompressionType` 与 `AtomicHistogram`).

## 3. 核心对外抽象

- 错误与开关: `Error`, `Result`, `is_bitfield_lsb_first`
- 配置与常量: `AiKvConfig`, `ServerConfig`, `StorageConfig`, `ScriptConfig`, `ClusterConfig`, `DEFAULT_DB_INDEX`, `INLINE_STRING_THRESHOLD_BYTES`, `CHUNKED_STRING_SEGMENT_BYTES`, `MAX_COLLECTION_ELEMENT_BYTES`, `COLLECTION_KEY_FORBIDDEN_BYTE`
- 路由与命令: `SLOT_COUNT`, `key_slot`, `single_slot`, `CommandCategory`, `CommandFlags`, `KeySpec`, `CommandMeta`, `lookup_bytes`, `all_commands`, `command_count`, `check_arity`, `extract_keys`
- 原子指标: `CommandStatSnapshot`, `ErrorStatKind`, `ServerMetrics`, `MetricsSnapshot`

## 4. 关联决策与详细契约导航

- 关联决策: [ADR-0001](../../.agents/adr/0001-layered-dag-and-sync-command-engine.md), [ADR-0003](../../.agents/adr/0003-slot-prefixed-encoding-and-adaptive-string.md), [ADR-0006](../../.agents/adr/0006-lua-sandbox-isolation-and-scope-boundaries.md), [ADR-0019](../../.agents/adr/0019-cluster-wal-free-apply-with-flush-barrier.md), [ADR-0023](../../.agents/adr/0023-data-db-layered-bottommost-compression.md), [ADR-0025](../../.agents/adr/0025-lua-cluster-key-contract-and-script-coalescing.md), [ADR-0026](../../.agents/adr/0026-memory-quorum-multiraft-fast-log-and-witness.md).
- 错误, 配置与编译期开关规约: [specs/error-and-config.md](./specs/error-and-config.md) | 对应组件白盒: [specs/error-and-config-test.md](./specs/error-and-config-test.md)
- 槽位计算与命令元数据规约: [specs/slot-and-command.md](./specs/slot-and-command.md) | 对应组件白盒: [specs/slot-and-command-test.md](./specs/slot-and-command-test.md)
- 命令支持矩阵与三引擎对比规约: [specs/command-matrix.md](./specs/command-matrix.md) | 对应组件白盒: [specs/command-matrix-test.md](./specs/command-matrix-test.md)
- 实例级原子指标规约: [specs/metrics.md](./specs/metrics.md) | 对应组件白盒: [specs/metrics-test.md](./specs/metrics-test.md)
