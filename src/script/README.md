# script 组件

线程独占 `!Send` `Lua 5.1` 脚本运行时组件, 基于 `LuaSandbox` 与专用 OS 工作线程池隔离执行 `EVAL` / `EVALSHA` / `EVAL_RO` / `EVALSHA_RO` / `SCRIPT *`, 并通过 `CommandEngine` 100% 复用统一命令语义与内存 `TxOverlay`.

## 1. 职责与边界

- **做什么**:
  - 维护 `ScriptCache` (`4096` 上限 LRU, 按原始字节存储脚本与 `40` 位小写 `SHA1` 映射) 与全局 `cache_epoch`;
  - 维护专用 OS 工作线程池, 每线程独占 `1` 个 `!Send` `mlua::Lua` VM, 冻结只读 `_G` 与内置库并在每次调用复用且清空隔离 `env`;
  - 提供严格对齐 Redis 语义的 `cjson` (含 `cjson.safe`), `bit`, 二进制安全 `RespValue` <-> Lua 类型转换及 `redis.call`/`redis.pcall`;
  - 通过 `TxOverlay` 委托 `CommandEngine::execute_in_overlay` 执行命令, 强制 `EVAL_RO`/`EVALSHA_RO` 只读校验与 `ScriptConfig::key_validation` (`allow`/`warn`/`reject`) 声明式 `KEYS` 粘滞中止校验, 产出确定性 `StorageBatch`;
  - 维护 `ActiveRegistry` 每请求取消令牌 (`SCRIPT KILL`), 超时与内存限制防护.
- **不做什么**:
  - 不持有 `SlotLock`/`KeyLock` 或执行跨槽路由校验 (`server`), 不直接落盘或提交共识 (`storage`/`cluster`);
  - 不实现网络连接与异步帧编解码 (`protocol`/`server`).

## 2. 依赖关系

- **下游依赖**: `common`, `protocol`, `storage`, `engine`, 以及外部依赖 `mlua` (`lua51` + `vendored`, 关闭 `send`).

## 3. 核心对外抽象

- 运行时与请求输出: `ScriptRuntime`, `EvalRequest`, `ScriptOutput`, `parse_eval_args`

## 4. 关联决策与详细契约导航

- 关联决策: [ADR-0001](../../.agents/adr/0001-layered-dag-and-sync-command-engine.md), [ADR-0006](../../.agents/adr/0006-lua-sandbox-isolation-and-scope-boundaries.md), [ADR-0018](../../.agents/adr/0018-lua-zero-alloc-cjson-lockfree-cache-and-script-pipeline.md), [ADR-0025](../../.agents/adr/0025-lua-cluster-key-contract-and-script-coalescing.md).
- 沙箱隔离, 运行时与并发控制规约: [specs/sandbox-and-runtime.md](./specs/sandbox-and-runtime.md) | 对应组件白盒: [specs/sandbox-and-runtime-test.md](./specs/sandbox-and-runtime-test.md)
- 内置库, 类型转换与脚本缓存规约: [specs/builtins-and-cache.md](./specs/builtins-and-cache.md) | 对应组件白盒: [specs/builtins-and-cache-test.md](./specs/builtins-and-cache-test.md)
