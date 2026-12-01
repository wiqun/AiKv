# engine 组件

唯一同步命令引擎组件, 统一承接普通客户端命令, `Lua 5.1` 脚本回调与 `ATOM.EXEC` 原子批执行, 基于 `StoreView` 与内存 `TxOverlay` 同步读写并产出可提交批量变更.

## 1. 职责与边界

- **做什么**:
  - 暴露唯一同步执行入口 `CommandEngine` (`execute_in_overlay` 与 `execute`), 按 `common` 命令表校验元信息与参数个数;
  - 通过可注入 `Clock` 抽象执行惰性过期检查, `EXPIRE`/`TTL`/`TIME` 与确定性单测;
  - 实现 `String`/`Bitmap` (`32 KiB` `InlineString`/`ChunkedString` 自适应晋升与 `SegmentCache` 局部读写), `Hash`/`Set`/`List`/`ZSet`/`Streams` (`MetaKey + CollectionVersion + Subkey` 模型), `Key`/`OBJECT`/`DUMP`/`RESTORE`/`SCAN`, `JSON.*` (`DataType::Json` 与 `JSONPath`) 以及 `ATOM.EXEC` 嵌套 `TxOverlay` 零拷贝回滚;
  - 提供 `extract_atom_exec_keys` 供编排层提取 `ATOM.EXEC` 动态目标键以执行路由与并发加锁.
- **不做什么**:
  - 不管理网络连接, 异步运行时调度, `SlotLock`/`KeyLock` 或 `ExecutionBackend` 落盘/共识提交;
  - 不执行 `Lua 5.1` VM 沙箱 (`script`), `PUBLISH`/`SUBSCRIBE` 连接状态 (`server`) 或 `CLUSTER *` 拓扑变更 (`cluster`).

## 2. 依赖关系

- **下游依赖**: `common`, `protocol`, `codec`, `pubsub`, `storage`.

## 3. 核心对外抽象

- 引擎与时钟: `CommandEngine`, `Clock`, `SystemClock`, `ManualClock`
- 动态批键提取: `extract_atom_exec_keys`

## 4. 关联决策与详细契约导航

- 关联决策: [ADR-0001](../../.agents/adr/0001-layered-dag-and-sync-command-engine.md), [ADR-0003](../../.agents/adr/0003-slot-prefixed-encoding-and-adaptive-string.md), [ADR-0006](../../.agents/adr/0006-lua-sandbox-isolation-and-scope-boundaries.md).
- 核心执行, String, Bitmap 与 Key 规约: [specs/core-and-strings.md](./specs/core-and-strings.md) | 对应组件白盒: [specs/core-and-strings-test.md](./specs/core-and-strings-test.md)
- 集合与 Streams 规约: [specs/collections.md](./specs/collections.md) | 对应组件白盒: [specs/collections-test.md](./specs/collections-test.md)
- JSON 与 ATOM.EXEC 规约: [specs/json-and-atom.md](./specs/json-and-atom.md) | 对应组件白盒: [specs/json-and-atom-test.md](./specs/json-and-atom-test.md)
