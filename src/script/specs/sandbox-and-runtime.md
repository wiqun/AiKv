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
- **专用工作线程与低抖动调度**: `ScriptRuntime` 按 `ServerConfig::script_worker_threads` 启动固定数量 OS 线程 (`aikv-lua-{idx}`), 每线程在启动阶段独立初始化 `1` 个 `LuaSandbox`; 工作池追踪等待休眠线程数, 在连续高负载下先短自旋等待新任务并跳过无谓唤醒, 仅当存在休眠线程时才发唤醒信号; 每执行 `16` 次或出现异常后采样同步 VM 内存占用.
- **非阻塞提交与批量执行入口**: 提供非阻塞回调接口 `submit_eval` / `submit_evalsha` (含零拷贝字节源码/摘要提交), `submit_eval_batch` (单次线程调度运行同组多条流水线脚本) 与 `dispatch_script_command`, 便于编排层对接异步运行时而不阻塞网络事件循环.

## 2. `LuaSandbox` 强隔离模型

- **禁用危险全局符号**: 初始化时移除 `os`, `io`, `package`, `debug`, `require`, `module`, `dofile`, `loadfile`, `load`, `loadstring`, `getfenv`, `setfenv`, `collectgarbage`, `newproxy`, `gcinfo`, `rawget`, `rawset`, `getmetatable`, `setmetatable`, `print` 及 `string.dump`.
- **冻结只读全局基表**: 为 `_G`, `string`, `table`, `math`, `cjson`, `cjson.safe`, `bit` 统一挂接只读元表 (`__metatable = false`, `__newindex` 抛出只读错误).
- **优雅退出与零污染隔离环境**:
  - `ScriptRuntime` 析构时置位关闭标志, 唤醒全部工作线程并 `join` 回收资源;
  - 每 `LuaSandbox` 在初始化期预驻留 `KEYS`/`ARGV`/`ok`/`err`/`OK` 等高频 Lua 字符串常量, 将 `KEYS`/`ARGV` 固定挂载于只读中间基表 `env_base`, 编译脚本时一次性绑定 `exec_env` (并通过 `__newindex` 追踪是否写入裸全局变量);
  - 每次执行前仅填充本次 `KEYS`/`ARGV`; 调用结束无论成功或失败均重置 `KEYS`/`ARGV` 与内部可复用命令参数缓冲, 仅当脚本确实写入了裸全局变量时才清理 `exec_env`, 彻底杜绝全局变量与参数跨调用泄漏.
- **线程本地字节码复用与 `cache_epoch`**:
  - 每线程按全局单调脚本编号 `id` 索引已编译函数本地缓存 (按 FIFO 上限 `ScriptConfig::cache_max_scripts` 淘汰);
  - 每次执行前检查共享 `cache_epoch`, 若落后于最新值则立即清理全部线程本地缓存, 释放已编译字节码并触发 `gc_collect`.

## 3. `CommandEngine` 委托与事务边界

- **零拷贝覆盖层与参数缓冲复用**: 在单次或批执行作用域内持有针对 `req.view` 创建的 `TxOverlay`, `redis.call` / `redis.pcall` 通过 Lua 字符串原始字节切片零拷贝查找命令元数据并复用 VM 级参数切片缓冲, 委托 `CommandEngine::execute_in_overlay`.
- **命令权限与声明式 key 护栏**:
  - 查表未命中返回未知命令错误;
  - 禁止在脚本内调用含 `CommandFlags::NOSCRIPT` 或 `CommandFlags::ADMIN` 的命令 (`EVAL`, `EVALSHA`, `SCRIPT`, `SUBSCRIBE`, `CONFIG` 等);
  - `EVAL_RO` / `EVALSHA_RO` 强制校验 `CommandFlags::READONLY`: 允许 `TIME`, `PING`, `GET`, `ZRANGEBYSCORE` 等只读命令, 拒绝任何写命令并返回 `READONLY` 错误;
  - 无 key 命令只允许纯无状态 `TIME`/`PING`/`ECHO`; `KEYS`/`SCAN`/`DBSIZE`/`FLUSHDB`/`FLUSHALL` 等全局命令与 `KeySpec::Dynamic` 的 `ATOM.EXEC` 在脚本内一律拒绝;
  - 读写脚本每次 `redis.call`/`redis.pcall` 的命令 key (按 `KeySpec::Range`/`Counted` 抽取) 必须属于声明 `KEYS`; `ScriptConfig::key_validation` 支持 `allow`/`warn`/`reject` (默认 `warn` 灰度), `warn` 逐次累计 `script_key_warnings` 指标并按 `1000ms` 窗口聚合限流日志 (首次立即输出, 后续窗口最多一条并携带 `suppressed_warnings` 抑制计数) 后放行, `reject` 置位 sticky fatal 并回滚当前脚本 savepoint;
  - fatal 不可被 `redis.pcall` 或 Lua `pcall` 吞掉: 即使脚本捕获错误, 后续 `redis.call`/返回时仍按 fatal 中止并丢弃覆盖层;
  - 非只读模式下允许 `TIME` 后继写操作 (基于 Effect-based Replication, 仅输出确定性 `StorageBatch`).
- **原子提交与批内保存点隔离**: 单条脚本正常返回时提取 `TxOverlay::into_batch()` 随 `ScriptOutput` 返回, 未捕获错误或超限取消时直接丢弃覆盖层; 批量执行 (`execute_batch`, 独立子模块 `sandbox_batch.rs`) 下各脚本依次运行在共享覆盖层的独立保存点内 (`begin_savepoint`/`commit_savepoint`/`rollback_savepoint`), 支持每脚本独立 `deadline`/`cancel` 标记, 并通过 `TxOverlay::approx_write_bytes()` 实施单脚本 `4 MiB` (`ERR` 仅回滚本条) 与整批 `8 MiB` (`TRYAGAIN` 仅回滚溢出条) 写集字节上限以严防触发 Raft `EntryTooLarge`; `ClusterScriptCoalescer` 获锁就绪与提交遇到瞬态迁槽错误时逐槽剔除受影响脚本并重试剩余健康同伴.

## 4. 资源防护与 `SCRIPT KILL`

- **指令钩子**: 初始化时安装常驻指令钩子 (`HookTriggers::new().every_nth_instruction(10_000)`), 在活动请求期间检查执行耗时 (`ScriptConfig::timeout_ms`) 与所属工作槽取消标志.
- **内存上限**: 通过 `lua.set_memory_limit` 应用 `ScriptConfig::memory_limit_bytes`; 触发内存错误后自动调用 `gc_collect` 恢复 VM 可用性.
- **无锁每工作线程状态槽 (`ActiveRegistry`)**: 按工作线程数预分配固定防 ABA 状态槽 (`active_id`/`cancel_id`/`dirty_id`), 消除每请求堆分配与全局锁; 首次写命令同步标记当前请求写脏 (`dirty_id = req_id`) 并短路后续重复检查; `SCRIPT KILL` 空闲返回 `NOTBUSY`, 在途脚本全写脏返回 `UNKILLABLE`, 否则精确置位最早只读请求所在槽的取消标志.

对应组件白盒测试见 [sandbox-and-runtime-test.md](./sandbox-and-runtime-test.md).
