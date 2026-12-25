---
status: Accepted
date: 2026-12-24
components: [script, server, cluster, engine]
related:
  - 0005-slot-key-concurrency-and-linearizability
  - 0006-lua-sandbox-isolation-and-scope-boundaries
  - 0018-lua-zero-alloc-cjson-lockfree-cache-and-script-pipeline
  - 0019-cluster-wal-free-apply-with-flush-barrier
supersedes:
superseded_by:
reason:
---

# ADR-0025: Lua 集群声明式 KEYS 校验与跨连接脚本合批

## 1. 问题与背景

集群模式与单机模式的写型 Lua 锁语义不一致, 且集群写型 Lua 吞吐受单脚本 Raft 提交限制.

- 单机写型 Lua 在 `StandaloneBackend::execute_script_eval` 中获取整个 `SlotLock::write`, 覆盖脚本内部派生的同槽 key; 集群写型 Lua 在 `ClusterBackend::execute_script_eval` 中仅按声明 `KEYS` 获取 `KeyLock`, 不获取 `SlotLock`.
- 2026-12-24 116 最新代码复现 (32 线程 x 500 次 RMW, 共 16000 次, 3 节点 RF3 临时集群 + 单机, `raft_sync_log=true`):
  - 同 `{t}` 但声明不同 dummy key, 脚本访问共享派生 key `{t}:counter`: 单机最终 16000 (0 丢失), 集群最终 1409 (14591 丢失).
  - 声明并访问同一个 key: 单机 0 丢失约 4969 ops/s, 集群 0 丢失约 598 ops/s (`0.12x`).
- 集群慢的根因不是 Lua VM: 写型 Lua 每脚本持锁经过 Lua worker, 执行一次 `raft.client_write` 多数派 WAL fsync 与应用后才释放锁; `ClusterWriteCoalescer` 只合批普通写与 `ATOM.EXEC`, 跨连接的写型 Lua 没有合批, 热点 key 被串行为单提案延迟.
- 当前实现约束: `LockManager` 的 key 锁是 `key_lock_buckets` 个 hash 条带 (默认 4096), 按条带下标升序加锁而非 key 字节序; 集群 `LockManager::new_cluster` 不分配 `SlotLock`; 单机普通写使用 `sync_key_locks` 而异步 `key_locks` 为空.
- 当前 Lua 沙箱 `resolve_script_cmd` 只拒绝 `NOSCRIPT`/`ADMIN`, `KEYS`/`SCAN`/`DBSIZE`/`FLUSHDB` 等无 key 全局命令缺少显式分类; `extract_keys` 对 `KeySpec::Dynamic` 返回空 (当前仅 `ATOM.EXEC` 使用); 命令表实际只有 146 个命令, `SORT`/`ZUNIONSTORE`/`XREAD`/`GEORADIUS` 等已裁剪, `BITOP` 已有 Range key spec; `PUBLISH` 在 overlay 路径当前返回 UnknownCommand.
- 当前 `LuaSandbox::execute_batch` 以单一 `req_id` 运行整批, `SCRIPT KILL`/取消作用于整批; 跨连接合批需要 per-script 取消与 deadline.
- OpenRaft 0.10.2 `client_write` 等待状态机 apply 完成后返回; 现有 `ClusterWriteCoalescer` 与脚本路径均在提交 await 返回后才释放锁.

## 2. 最终决策

采用 P0 -> P1 -> P2 三阶段, 所有改动保持默认 `raft_sync_log=true` 与强一致语义.

### 2.1 四条统一不变量 (修订版)

1. **声明即访问边界**: 读写脚本在集群模式只能访问声明在 `KEYS` 中的 key, 且所有 key 同槽; 未声明/跨槽访问或禁用命令使用 sticky fatal flag 中止当前脚本 (不可被 `redis.pcall` 或 Lua 原生 `pcall` 吞掉), 回滚当前脚本 savepoint 并返回明确错误. `ATOM.EXEC` 等动态 key 命令禁止在脚本内调用.
2. **统一锁序**: 所有普通写, 多 key 命令, `ClusterWriteCoalescer`, `ClusterScriptCoalescer` 使用同一锁域与同一 acquisition 顺序; 现有 hash 条带实现必须按 **stripe index 升序去重** 加锁, 不得按 key 字节序乱序锁条带; 若引入精确 per-key 锁则另行评审. 严禁持锁攒批, 必须先定批再一次性按序拿锁.
3. **锁释放卡在 apply 之后**: 保持 `client_write` apply 完成返回后才释放锁, 不以 committed 提前释放; 通过切主, 失败与批内隔离测试固化.
4. **拿锁后二次鉴权与迁槽门禁**: 拿锁后复核 Leader/term/路由/迁槽状态, 复用 `SlotWriteGate`, `SlotOwnerFence`, `RouteSnapshot` 与 `migration_version`; 不为重复 OpenRaft term 直接修改 `RaftPayload::DataBatch` 格式, 若需 slot epoch 先补并发交错测试再单独评审.

### 2.2 P0: Lua 集群声明式 KEYS 严格校验

- 在 `LuaSandbox` 增加命令分类: 纯无状态命令 (如 `TIME`/`PING`/`ECHO`) 放行; 无 key 但访问全局数据的命令 (`KEYS`/`SCAN`/`DBSIZE`/`FLUSHDB`/`FLUSHALL` 等) 禁止; 动态 key 命令 (`ATOM.EXEC`) 禁止; 静态 key 命令通过 `extract_keys` 校验全部 key 属于声明 `KEYS` 且同槽.
- `redis.call` 与 `redis.pcall` 共用校验; 违规设置 sticky fatal, 即使脚本用 `pcall` 捕获也必须回滚并返回错误.
- 集群提供 `allow -> warn -> reject` 三态校验配置; `warn` 阶段按脚本 hash + 命令聚合计数并采样日志 (避免未声明 key 明文泄漏与高基数), 业务清理后切 `reject`. 校验热开关需要显式配置热更新或滚动重启方案.
- 同步治理业务脚本: 补齐所有访问 key 的 `KEYS` 声明; 跨设备协调状态使用统一细粒度 `{device:<id>}` 协调 key; 评审禁止低基数 `{chat}`/`{online}` 等强制单槽热点; 简单单字段 RMW 优先 `INCR`/`HINCRBY`/`ZINCRBY` 并统一 `EVALSHA` + pipeline.
- 增加覆盖 `COMMAND_TABLE` 的命令分类白盒测试, 读写脚本均校验.

### 2.3 P1: `ClusterScriptCoalescer`

- `EVAL_RO`/只读脚本直接走读路径, 不进入写合批, 但仍执行 P0 声明 key 校验与线性一致读.
- 按 DataGroup 分队列, 空闲时首个请求零等待立即执行; 在途提案期间自动聚下一批, 不引入固定攒批窗口.
- 切批上限: 条数 (如 128), 写入集字节上限 (按实际 `StorageBatch`/overlay 产出计算, 512 KiB-1 MiB), 批内软执行时间预算 (如 1-2 ms). 单脚本写集超限必须回滚该脚本, 不能卡死或回滚后续合法脚本; 时间预算在脚本之间检查, 需要 per-script deadline, 不能假设可抢占正在运行的 Lua.
- 定批后按统一锁序拿锁, 二次鉴权与迁槽门禁; 同组个别槽迁出时仅剔除该槽脚本返回 `MOVED`/`ASK`, 不影响其他槽脚本.
- 单 `TxOverlay` 顺序执行, 每脚本独立 savepoint 与 per-script `req_id`/deadline/取消; 脚本错误, 超时, `SCRIPT KILL` 只回滚当前脚本; fatal/timeout 后销毁或重置 Lua VM 防止同批污染.
- `PUBLISH` 等外部副作用当前在 overlay 不支持; 若未来支持, 先缓存并在 Raft apply 成功后统一发射.
- 与 `ClusterWriteCoalescer` 保持统一锁条带次序与迁移门禁; 后续若混合热点发现双合批器抢锁/双 fsync 乒乓, 再合并到同 DataGroup 提交通道.
- 与普通写共享同一冲突锁域, 保证混合热点无丢更新且不因等批持锁.

### 2.4 P2: 单机与集群锁语义统一

- P0 稳定且业务不再依赖未声明派生 key 后, 单机写型 Lua 从 `SlotLock::write` 降级为 `SlotLock::read` + 去重升序 `KeyLock`.
- 先统一单机锁表: 当前同步普通写走 `sync_key_locks`, 异步 `key_locks` 为空; 必须让普通写与 Lua 使用同一互斥域并保持 `SlotLock::read`/`KeyLock` 顺序, 不得仅替换 Lua 调用点.
- 单机是否强制与集群一致的单槽约束按产品定位选择: 严格本地仿真则强制单槽; 兼容跨槽存量脚本则只要求访问 key 全在 `KEYS` 并按 `(slot, key)` 全局顺序加锁.
- 保留与整槽排他操作的安全互斥及完整锁泄漏/死锁测试.

## 3. 否决的备选方案

- **集群写型 Lua 一律使用整槽 `SlotLock::write`**:
  - **放弃原因**: 会把同一 `{}` 内本来可并发的不同业务 key 全部串行, 集群热点吞吐进一步恶化; 且掩盖脚本未声明派生 key 的契约问题.
- **固定 100-500 us 攒批窗口**:
  - **放弃原因**: 低并发 P1 会白等固定窗口, 退化延迟; 采用空闲零等待 + 在途自适应合批.
- **关闭 `raft_sync_log` 或异步复制以追求 Kvrocks 吞吐**:
  - **放弃原因**: 违背强一致持久化默认语义; 性能对比必须对齐一致性与提交口径.
- **在 `RaftPayload::DataBatch` 直接加入 term/slot epoch 字段**:
  - **放弃原因**: term 已由 OpenRaft 管理, 直接改日志载荷格式影响重放/快照兼容; 现有 `SlotWriteGate`/`SlotOwnerFence`/路由复核先补并发测试, 确认确有竞态再用独立元数据方案.
- **照搬 Redis 全量动态 key 命令清单**:
  - **放弃原因**: 当前 AiKv 命令表仅 146 个命令且已裁剪 `SORT`/`ZUNIONSTORE`/`XREAD`/`GEORADIUS` 等; 应按 `COMMAND_TABLE` 真实集合做分类与白盒门禁.

## 4. 影响与妥协代价

- 已落点: `ScriptConfig::key_validation` (`allow`/`warn`/`reject`, 默认 `warn`) 与 sticky fatal key 校验, `ClusterScriptCoalescer` 跨连接按 DataGroup 合批, 单机/集群 `KeyLock` 统一锁域与 `reject` 模式单机 key 级写型 Lua 锁; 详见 T18/T19/T20 与组件 specs.
- 116 复测 (3 节点 RF3, 2C, 热点声明 key RMW `EVAL`, `raft_sync_log=true`): redis-benchmark c=1 `501.9 -> 486.6 ops/s` (P99 `3.007 -> 2.687ms`), c=32 `589.2 -> 6775.1 ops/s` (P99 `60.671 -> 7.871ms`), c=128 `640.1 -> 17123.3 ops/s` (`26.8x`, P99 `236.543 -> 17.919ms`), 0 协议错误; `reject` 下 16000 次未声明派生 key 全部显式报错且 0 写入.
- 116 `raft_sync_log=false` 复测 (2 轮均值, 其余配置不变): 旧版 c=1 `704.8`, c=32 `940.1`, c=128 `964.9 ops/s`; 新版 c=1 `706.7`, c=32 `10050.3`, c=128 `23134.7 ops/s` (相对旧版 c=128 约 `24x`, P99 `160.8 -> 20.0ms`), 0 协议错误; 相对 `sync=true` 新版 c=1/c=32/c=128 约提升 `45%/48%/35%`. `raft_sync_log=false` 仅移除 RaftLogDB WAL 每批 fdatasync 停顿, 仍保留 Raft 多数派顺序/任期/leader 栅栏, slot 归属 fence, 迁移门禁, 严格 key 校验与写锁串行, 但其掉电持久性弱于默认 `sync=true`; 默认配置仍保持 `raft_sync_log=true`, 弱持久化仅作显式场景 opt-in. 即使该弱化模式, AiKv 的共识顺序/声明 key 锁/迁移安全仍强于 Kvrocks 2 主 4 从异步复制的无锁竞态语义, 但不能将其当作同等掉电持久性.
- 遗留边界: 批内 per-script 取消/独立 deadline/实际写集动态字节上限与极慢单脚本抢占仍受当前共享批 `req_id`/统一 `timeout_ms` 约束, 后续按压测与生产故障注入再细分; 当前批上限为 `64` 条与 `512 KiB` 输入估计, 不修改 Raft payload 格式与 `raft_sync_log` 强一致默认.


- **正面收益**: 集群 Lua 未声明 key 从静默丢更新变为显式失败; 声明契约统一后跨连接合批安全可行; 热点写型 Lua 从单脚本 fsync 串行提升为单批多数派 fsync, 单机热点 `{}` 也可在 P2 后恢复不同 key 并发.
- **妥协与限制**: P0 会增加每 `redis.call` key 提取/集合校验开销 (需热路径测试); 业务需清理并补齐 `KEYS`; P1 增加批管理, per-script deadline/写集上限/取消复杂度与延迟权衡; per-script 写集过大将显式失败; P2 需要锁表重构. 落地前默认行为不变, 按 T18 -> T19 -> T20 分阶段实施与 116 回归.
