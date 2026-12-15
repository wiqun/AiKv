# 沙箱隔离, 运行时与并发控制规约

本规约定义 `LuaSandbox` 强隔离策略, 线程独占 `!Send` 工作线程池, `CommandEngine` 委托契约以及超时, 内存与每请求取消令牌控制.

## 1. 线程独占 `!Send` 线程池

```mermaid
flowchart LR
    Req["submit_eval / submit_evalsha"] --> Pool["专用 OS 工作线程池"]
    Pool --> VM["线程独占 !Send LuaSandbox"]
    VM -->|"redis.call"| Engine["CommandEngine::execute_in_overlay"]
    Engine -->|"TxOverlay"| Out["成功输出 StorageBatch / 异常整批丢弃"]
```

- **关闭 `send` feature**: `mlua` 仅启用 `lua51` 与 `vendored`, 确保单个 VM 内采用无锁 `Rc`, 严禁跨线程发送 `Lua` 实例.
- **专用工作线程**: `ScriptRuntime` 按 `ServerConfig::script_worker_threads` 启动固定数量 OS 线程 (`aikv-lua-{idx}`), 每线程在启动阶段独立初始化 `1` 个 `LuaSandbox` 并通过并发安全队列接收任务.
- **优雅退出**: `ScriptRuntime` 析构时置位关闭标志, 唤醒全部工作线程并 `join` 回收资源.
- **非阻塞提交入口**: 提供非阻塞回调接口 `submit_eval` / `submit_evalsha` 与 `dispatch_script_command`, 便于编排层对接异步运行时而不阻塞网络事件循环.

## 2. `LuaSandbox` 强隔离模型

- **禁用危险全局符号**: 初始化时移除 `os`, `io`, `package`, `debug`, `require`, `module`, `dofile`, `loadfile`, `load`, `loadstring`, `getfenv`, `setfenv`, `collectgarbage`, `newproxy`, `gcinfo`, `rawget`, `rawset`, `getmetatable`, `setmetatable`, `print` 及 `string.dump`.
- **冻结只读全局基表**: 为 `_G`, `string`, `table`, `math`, `cjson`, `cjson.safe`, `bit` 统一挂接只读元表 (`__metatable = false`, `__newindex` 抛出只读错误).
- **单次调用独立环境**:
  - 每 `LuaSandbox` 预建可复用的执行环境表 `exec_env` 与 `KEYS`/`ARGV` 表, 编译脚本时一次性通过 `func.set_environment` 绑定 `exec_env`;
  - `exec_env` 元表继承预建只读全局基表 (含只读冻结 `_G` 与 `redis` 表), `__metatable = false` 禁止读取或篡改元表;
  - 每次执行前写入本次 `KEYS` 与 `ARGV`, 调用结束无论成功或失败均立即清空 `exec_env`, `KEYS`, `ARGV` 与线程本地执行上下文 (释放覆写层引用并防止全局变量或参数跨调用泄漏).
- **线程本地字节码复用与 `cache_epoch`**:
  - 每线程维护以 `sha1` 为键的已编译函数本地缓存 (按 FIFO 上限 `ScriptConfig::cache_max_scripts` 淘汰);
  - 每次执行前检查共享 `cache_epoch`, 若落后于最新值则立即清理全部线程本地缓存, 释放已编译字节码并触发 `gc_collect`.

## 3. `CommandEngine` 委托与事务边界

- **零拷贝覆盖层**: 在单次执行作用域内持有针对 `req.view` 创建的 `TxOverlay`, `redis.call` / `redis.pcall` 将参数转换为 `Bytes` 后 100% 委托 `CommandEngine::execute_in_overlay`.
- **命令权限护栏**:
  - 查表未命中返回未知命令错误;
  - 禁止在脚本内调用含 `CommandFlags::NOSCRIPT` 或 `CommandFlags::ADMIN` 的命令 (`EVAL`, `EVALSHA`, `SCRIPT`, `SUBSCRIBE`, `CONFIG` 等);
  - `EVAL_RO` / `EVALSHA_RO` 强制校验 `CommandFlags::READONLY`: 允许 `TIME`, `PING`, `ECHO`, `GET`, `ZRANGEBYSCORE` 等只读命令, 拒绝任何写命令并返回 `READONLY` 错误;
  - 非只读模式下允许 `TIME` 后继写操作 (基于 Effect-based Replication, 仅输出确定性 `StorageBatch`).
- **原子提交与回滚**: 脚本正常返回时提取 `TxOverlay::into_batch()` 随 `ScriptOutput` 返回; 脚本抛出未捕获 Lua 错误, 超时, 超内存或被取消时直接丢弃 `TxOverlay`, 不产生任何变更.

## 4. 资源防护与 `SCRIPT KILL`

- **指令钩子**: 初始化时安装常驻指令钩子 (`HookTriggers::new().every_nth_instruction(10_000)`), 在活动请求期间检查执行耗时 (`ScriptConfig::timeout_ms`) 与本请求专属取消标志.
- **内存上限**: 通过 `lua.set_memory_limit` 应用 `ScriptConfig::memory_limit_bytes`; 触发内存错误后自动调用 `gc_collect` 恢复 VM 可用性.
- **每请求精确取消**: `ActiveRegistry` 记录在途请求 `id`, `cancel` 与 `dirty` 标志; `SCRIPT KILL` 无在途请求返回 `NOTBUSY`, 所有在途请求均已执行写命令 (`dirty == true`) 返回 `UNKILLABLE`, 否则仅取消最早的只读脚本, 绝不误杀并发请求.

对应组件白盒测试见 [sandbox-and-runtime-test.md](./sandbox-and-runtime-test.md).
