# 沙箱隔离, 运行时与并发控制白盒测试

本测试契约验证 [sandbox-and-runtime.md](./sandbox-and-runtime.md) 中定义的沙箱隔离, `CommandEngine` 复用, 并发 `SCRIPT KILL` 与 `DataDB` 端到端持久化语义.

## 运行命令

```sh
cargo test --lib script::
```

## 场景清单

| 用例编号 | 覆盖目标 | 核心断言 |
| :--- | :--- | :--- |
| `SCR-SBX-01` | 危险全局禁用与只读表冻结 | 访问 `os`/`io`/`require`/`dofile`/`string.dump` 报错; 修改 `_G`/`cjson`/`bit`/`string`/`redis` 字段被拒绝 |
| `SCR-SBX-02` | 跨请求环境零污染 | 同一 `SHA1` 连续两次调用在 `env` 中写入裸全局变量 `g_tmp`, 下次调用读取为 `nil` |
| `SCR-SBX-03` | `EVAL_RO` 与 `NOSCRIPT` 防护 | `EVAL_RO` 允许 `TIME`/`PING`/`GET`, 拒绝 `SET` 返回 `READONLY`; 脚本内调用 `EVAL`/`SCRIPT`/`SUBSCRIBE` 被拒绝 |
| `SCR-SBX-04` | 未捕获异常原子回滚 | 脚本先写入 `SET` 再触发 Lua 错误或 `redis.call` 错误, `TxOverlay` 被丢弃, 存储保持不变 |
| `SCR-SBX-05` | `SCRIPT FLUSH` `cache_epoch` 清理 | `SCRIPT FLUSH` 后 `cache_epoch` 递增, 工作线程惰性清空已编译函数并重新编译 |
| `SCR-SBX-06` | 超时, 内存限制与并发 `SCRIPT KILL` | 死循环触发超时或被 `SCRIPT KILL` 精确取消且并发正常脚本不受影响; 写脏脚本返回 `UNKILLABLE`; 空闲返回 `NOTBUSY`; 超内存后 VM GC 恢复可用 |
| `SCR-BIZ-01` | 6 条 `BIZ-LUA` 与业务 Lua 剧本 | `BIZ-LUA-01..06`, `BIZ-TS-03`, `BIZ-CHAT-01/02`, `BIZ-BIT-02/03`, `BIZ-EXT-03` 全部通过 |
| `SCR-E2E-01` | `DataDB` + `OwnedDataSnapshot` 端到端 | 多工作线程执行 Lua 状态机并通过 `DataDB::apply_batch` 持久化, 重读一致且指标计数准确 |
