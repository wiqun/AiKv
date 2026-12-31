# 并发锁, 工作池与执行后端白盒测试

本测试契约验证 [concurrency-and-backend.md](./concurrency-and-backend.md) 中的 `LockManager` 全序加锁无死锁, 写型脚本同槽互斥以及 `StandaloneBackend` 单跳持久化提交.

## 运行命令

```sh
cargo test --lib server::
```

## 场景清单

| 场景名称 | 测试输入与前置条件 | 预期结果 |
| :--- | :--- | :--- |
| [W] 并发多键写与 AB-BA 零死锁 | `8` 并发任务高频 `INCR`/`HINCRBY`, 反向键序 `MSET`/`ATOM.EXEC`, 并发写型 `Lua` 与 `EVAL_RO` | 计数值零丢失, 反向多键无死锁, 写型 `Lua` 与同槽写严格串行且不阻塞只读 `EVAL_RO` |
| [W] `StorageWorkerPool` 任务调度与优雅退出 | 多任务并发派发至工作池后触发 `Drop` | 全部任务准确返回结果, `Drop` 时优雅排空待办任务并 `join` 全工作线程 |
| [W] 单机流水线合批, 同键写合并与无选项 `SET` | 单包混合读写与错包流水线, 16 并发同键写 + 写型 `Lua` 互斥, `SET` 覆写集合与保留 `EX`/`KEEPTTL` | 单条报错不影响同批其余命令, 并发同键写零丢更新且不阻塞/死锁, `SET` 选项语义完整 |
| [W] `DBSIZE`/`FLUSHDB`/`FLUSHALL` 阻塞线程池卸载 | 经 `StandaloneBackend` 依次执行 `SET`, `GET`, `DBSIZE`, `FLUSHDB`, `FLUSHALL`, 观测 `StorageWorkerPool` 派发计数 | `SET`/`GET` 留在 `WorkerRuntime` 原地直通 (`dispatched == 0`), `DBSIZE`/`FLUSH*` 均卸载至 `StorageWorkerPool` 并刷新 `Keyspace` 快照 |
| [W] `DBSIZE` Stale-While-Revalidate 与 `DBSIZE SCAN` | 注入 `ManualClock` 与 `dbsize_cache_ttl_ms = 10_000`, 并发冷启 `DBSIZE`, 窗口内复查, 过期刷新, `DBSIZE SCAN` 与 `FLUSHDB` 重置 | 并发仅派发 1 次后台扫描, 窗口内 `0` 派发, 过期先返回旧快照并单飞刷新, `DBSIZE SCAN` 返回 `OK`, `FLUSHDB` 立即清零 |
| [W] 单机写批直写索引覆盖层读己写与错误隔离 | 经 `StandaloneBackend::execute_pipeline_batch` 混合执行 `SET`/`INCR`/`GET`/错误选项 `SET`/`HSET`/`INCR` 错类型/`ZADD`/后续 `SET`, 携带重复与多键参数 | 成功命令写集在批内后续命令立即可见, 中途语法/错类型仅回滚当前命令且不影响前后健康命令, 最终落盘值与逐条响应顺序零污染, 键锁借用 `items` 中 `Bytes` 切片无深拷贝 |
| [W] 单机 `EVAL`/`EVALSHA` 流水线合批与单条回滚隔离 | 单帧流水线混合发送 `EVALSHA` 写, 写入后报错脚本, `NOSCRIPT`, `EVALSHA_RO` 与 `EVAL` | 返回精确 `6` 条顺序响应, 中途报错脚本的写操作被精确回滚, 同批 `EVALSHA_RO` 与最终落盘值严格一致 |

| [W] 单机严格 Lua 与普通写共享 KeyLock | 启动 `key_validation=reject` 单机服务, 16 并发交替执行声明 key 的 `EVAL` RMW 与 `INCR`, 再执行未声明 key 脚本 | 最终计数精确为 160 且无丢更新; 未声明 key 显式 fatal 报错且零部分提交 |
| [W] 单机同槽写型 Lua 跨连接合批零丢更新 | 兼容模式下 128 并发连接对同一 `{}` 槽内计数器执行 `EVALSHA` `INCR` 并走 `StandaloneScriptCoalescer` | 响应值去重排序精确覆盖 `1..=128` 且 0 丢更新, 保持槽级串行与单批 `apply_batch_owned` 语义 |
| [W] 只读 GET Pipeline 批量聚合与统计语义 | 单帧发送多键 `GET` 含命中, 缺失, 错类型与重复键, 在开启 `ServerMetrics` 下走 `execute_pipeline_batch` | 响应顺序与错误类型精确保持, `GET` 段单次 `multi_get_pinned` 聚合, `keyspace_hits/misses` 与原逐条一致 |
