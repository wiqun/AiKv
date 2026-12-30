# 沙箱隔离, 运行时与并发控制白盒测试

本测试契约验证 [sandbox-and-runtime.md](./sandbox-and-runtime.md) 中定义的沙箱隔离, `CommandEngine` 复用, 并发 `SCRIPT KILL` 与 `DataDB` 端到端持久化语义.

## 运行命令

```sh
cargo test --lib script::
```

## 场景清单

| 场景名称 | 测试输入与前置条件 | 预期结果 |
| :--- | :--- | :--- |
| [W] 危险全局禁用与只读基表冻结 | 在沙箱内访问 `os`/`io`/`require`/`dofile`/`string.dump`, 并尝试改写 `_G`/`cjson`/`bit`/`string`/`redis` | 访问危险符号报错; 修改只读基表字段被拒绝 |
| [W] 跨请求独立环境零污染 | 使用同一 `SHA1` 连续两次调用脚本, 首次写入裸全局变量 `g_tmp` 后再次读取 | 第二次调用读取 `g_tmp` 仍为 `nil`, 无跨调用状态残留 |
| [W] `EVAL_RO` 只读限制与 `NOSCRIPT` 防护 | 在 `EVAL_RO` 内调用 `TIME`/`PING`/`GET`/`SET`, 并在普通脚本内调用 `EVAL`/`SCRIPT`/`SUBSCRIBE` | `EVAL_RO` 允许只读命令并拒绝 `SET` (`READONLY`); 禁用命令均被拦截拒绝 |
| [W] Lua 声明式 KEYS 严格校验与 fatal pcall 回滚 | `key_validation=reject`/`warn` 下执行未声明 key 读写, `redis.pcall`/Lua `pcall` 包裹, 无 key 全局命令, `ATOM.EXEC` 及批内异常同伴 | `reject` 100% fatal 报错且当前脚本 savepoint 零部分提交, `warn` 放行并记录指标; 全局/动态命令拒绝; 批内异常不污染后续合法脚本 |
| [W] `warn` 周期聚合限流与指标计数 | 本地限流器注入跨 `1000ms` 时间窗告警序列, 并校验 `warn` 指标与 `reject` fatal 计数 | 首次告警立即输出, 窗口内仅累计抑制不逐条打印, 下个窗口输出一条并携带被抑制计数; `warn` 每次累计指标, `reject` 保持 fatal 拒绝 |
| [W] 未捕获 Lua 与命令异常原子回滚 | 脚本先写入 `SET` 再触发未捕获 Lua 异常或 `redis.call` 错误 | 覆盖层被整批丢弃, 底层存储状态保持不变 |
| [W] `SCRIPT FLUSH` 触发 `cache_epoch` 失效 | 预热编译缓存后执行 `SCRIPT FLUSH`, 再次执行相同 `SHA1` 或 `EVAL` | `cache_epoch` 递增, 工作线程惰性清空本地字节码缓存并重新编译 |
| [W] 超时, 内存上限与并发 `SCRIPT KILL` | 触发死循环超时, 并发只读/写脏脚本执行 `SCRIPT KILL`, 以及触发内存上限后继续复用 VM | 仅取消最早只读脚本而不误杀并发请求; 写脏返回 `UNKILLABLE`; 空闲返回 `NOTBUSY`; 超内存后 GC 恢复可用 |
| [W] 高保真业务 Lua 剧本与事务状态机 | 执行 `BIZ-LUA-01..06`, `BIZ-TS-03`, `BIZ-CHAT-01/02`, `BIZ-BIT-02/03`, `BIZ-EXT-03` 剧本 | 全部业务脚本执行结果与生成 `StorageBatch` 符合预期 |
| [W] `DataDB` 与 `OwnedDataSnapshot` 端到端持久化 | 多工作线程并发执行 Lua 状态机并通过 `DataDB::apply_batch` 持久化后重读 | 重读数据与原子指标计数准确一致 |
| [W] 批执行保存点隔离, 写脏拦截与 `exec_env` 按需清理 | 单批混合读写, 中途异常回滚, `EVAL_RO` 读穿透, 覆写全局/遮蔽 `KEYS` 后继脚本及写脏死循环 `SCRIPT KILL` | 报错脚本写操作精准回滚而不污染同批同伴, 裸全局变量与 `KEYS` 遮蔽零泄漏, 写脏死循环返回 `UNKILLABLE` 且超时退出后恢复 `NOTBUSY` |
