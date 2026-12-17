---
status: Accepted
date: 2026-12-17
components: [script, server, storage]
related:
  - 0005-slot-key-concurrency-and-linearizability
  - 0006-lua-sandbox-isolation-and-scope-boundaries
  - 0017-cluster-hotpath-buffered-rpc-and-group-coalescing
supersedes:
superseded_by:
reason:
---

# ADR-0018: Lua 沙箱零分配热路径, 无锁脚本缓存, 快速 cjson 与服务端流水线脚本合批

## 1. 问题与背景

在单机与集群场景的高频 `EVAL` / `EVALSHA` (含轻量计数器与重度 `cjson` 结构变更脚本) 评测中, 存在 5 类叠加瓶颈限制了吞吐与扩展性:
1. **`ScriptCache` 读路径锁竞争与分配**: 每次 `EVALSHA` 均需获取 `RwLock::read()`, 对大写十六进制 SHA-1 执行堆分配转小写, 并在全局原子 `access_clock` 上发生跨核缓存行抖动; `LuaSandbox` 本地字节码表以 40 字节 `String` 为键重复哈希查找.
2. **`ActiveRegistry` 与工作池调度开销**: 每条脚本请求分配 `Arc<ActiveFlags>` 并两次加锁扫描全局 `Mutex<Vec<ActiveEntry>>`; 工作线程唤醒每次 `submit` 无条件调用 `Condvar::notify_one()`, 且每次脚本完成均查询 `lua.used_memory()`.
3. **`LuaSandbox` 与 `redis.call` 单次调用冗余**: 每次调用对 `exec_env` 执行全表清空与 `"KEYS"`/`"ARGV"` 重复插表; 每次 `redis.call` 堆分配参数 `Vec<Bytes>` 与命令名 `Bytes`, `resp_to_lua`/`lua_to_resp` 重复创建 `"ok"`/`"err"`/`"OK"` Lua 字符串, 且无锁/只读期间未区分本地脏状态短路.
4. **`cjson` 编码与解码分配过重**: 非 `safe` 模式每条调用仍构造 `MultiValue::from_vec(vec![...])`, `encode` 每次新建 `String` 缓冲, 逐字符扫描转义并调用 `format!`, 混合整型/字符串键表先全遍遍历再 `1..=max_index` 二次 `raw_get` (大整型键存在 `O(max_index)` 退化), 解码空容量表多次触发 Lua 重哈希并重复调用 `str::parse::<i64>()`.
5. **服务端脚本流水线未能合批与单机未零拷贝提交**: `Dispatcher::exec_script_cmd` 在启用慢日志时无条件克隆完整 `args` 向量, 流水线遇到 `EVAL*` 退化为逐帧串行线程跳转与逐帧 Raft 共识提交, `StandaloneBackend` 单次提交未走 `apply_batch_owned`, 且 `ClusterBackend` 在获锁前与就绪校验期重复调用 `authorize_slot`.

## 2. 最终决策

1. **无锁 `ScriptCache` 与单调整数脚本句柄**:
   - `ScriptCache` 改用 `ArcSwap<FxHashMap<[u8; 20], Arc<CachedScript>>>` 实现完全无锁读路径, 写操作由独立写锁写时复制发布; 栈上完成 40 字符十六进制 `SHA1` 大小写无关解码 (零堆分配), 仅在缓存水位达到容量 `50%` 时推进 LRU 时钟, 并为每条缓存脚本分配全局单调 `u64` ID 供各 `LuaSandbox` 以整数键索引已编译字节码.
2. **每线程固定 `WorkerActiveSlot` 与低抖动工作池**:
   - 用 64B 对齐的每工作线程 `WorkerActiveSlot` (`active_id` / `cancel_id` / `dirty_id`, 通过 `req_id` 比对天然防 ABA) 替代全局 `Mutex<Vec<ActiveEntry>>` 与每请求 `Arc` 分配, 保持 `SCRIPT KILL` 的 `NOTBUSY`/`UNKILLABLE`/最老只读脚本取消语义完整; 工作池记录 `waiting_workers` 与 `pending_tasks`, 连续活跃期先短自旋再休眠并仅在存在睡眠线程时 `notify_one()`, 每 16 次或异常后采样刷新 `used_memory_bytes`.
3. **追踪写脏 `exec_env`, 预驻留字符串与 `redis.call` 缓冲复用**:
   - 将 `KEYS`/`ARGV` 固定挂在只读 `env_base` 上, `exec_env` 通过 `__newindex` 追踪是否发生裸全局变量写入并在退出时按需 `clear()`; 在 VM 初始化期预驻留 `InternedStrings` (`KEYS`, `ARGV`, `ok`, `err`, `OK`); `LuaSandbox` 跨调用复用 `scratch_args: Vec<Bytes>`, 命令名由 Lua 字符串切片零分配直查, 首个写命令置位本地 `dirty` 短路标志.
4. **零分配快速 `cjson` 编解码**:
   - 分离非 `safe` 入口直接返回 `LuaString` / `Value` 并复用带高水位收缩 (`> 64 KiB` 缩回 `4 KiB`) 的 VM 级编码缓冲; 字符串按块 `push_str` 并用栈数组输出 `\u00xx`; 表编码单遍收集整数与对象键, 数组有序直出, 混合对象零 `raw_get` 直写; 解码预分配数组 `(4, 0)` 与对象 `(0, 4)` 表容量, 按字节块复制转义后缀并在数字解析阶段内联累加 64 位整数.
5. **服务端流水线脚本合批与 `TxOverlay` 保存点回滚**:
   - 为 `TxOverlay` 增加 `begin_savepoint` / `commit_savepoint` / `rollback_savepoint`; 在 `LuaSandbox` 实现 `execute_batch`, 令同组/同视图内多条流水线脚本在单一工作线程唤醒内共用同一个 `TxOverlay` 保序执行 (报错仅回滚本条保存点, 其余条目与后继只读脚本读穿透感知先前提交增量); `Dispatcher` 移除 `exec_script_cmd` 参数克隆并支持 `EVAL*` 流水线跑段聚合; `StandaloneBackend` 单次与批写切至 `apply_batch_owned`; `ClusterBackend` 消除重复 `authorize_slot` 并按 `DataGroup` 并发合批为单次工作线程运行 + 单条 Raft 共识批写.

## 3. 否决的备选方案

- **备选方案 A: 每工作线程改为无锁 MPMC 独立队列 + 窃取调度**:
  - **放弃原因**: 固定全局共享队列仅在入队/出队各持极短互斥锁, 结合空闲计数唤醒与连续任务短自旋已足以消除 `futex` 抖动, 且天然避免"热点慢脚本独占单队列饥饿并发快速脚本"的尾延迟风险.
- **备选方案 B: 在 `ClusterBackend` 让写型 `EVALSHA` 复用 `ClusterWriteCoalescer` 跨连接合批**:
  - **放弃原因**: 客户端可能向未带 `KEYS[]` 或自定义脚本并发发出读写操作, 在连接级 `EVAL*` 流水线内部按 `DataGroup` 聚合合批可精确控制在已持全部 `KeyLock` 内共享同一工作线程与单个 `TxOverlay`, 无跨连接超时/取消相互牵连问题.

## 4. 影响与妥协代价

- **正面收益**: 全链路消除了高频 `EVAL` / `EVALSHA` (尤其是 `cjson` 重度变更与流水线场景) 的热路径互斥锁, 参数/字符串/结果容器堆分配与冗余系统调用, 显著提升单核指令效率并线性释放 `P > 1` 流水线吞吐.
- **妥协与限制**: 缓存水位低于 `max_scripts / 2` 时读命中跳过全局 `access_clock` 递增, 进入淘汰阈值 (`>= 50%` 容量) 后恢复精确时钟比较; 单批同组/同视图流水线脚本在工作线程上按请求顺序共用单次 `req_id` 执行, `SCRIPT KILL` 触发后该批后续尚未执行的条目标记为取消错误返回.
