# 网络流水线, 运维命令与生命周期白盒测试

本测试契约验证 [network-and-lifecycle.md](./network-and-lifecycle.md) 中的真实 TCP 流水线, `AUTH`/`HELLO`/`INFO`/`CLIENT`, `PubSub` 推送以及停服重启持久化.

## 运行命令

```sh
cargo test --lib server::
```

## 场景清单

| 场景名称 | 测试输入与前置条件 | 预期结果 |
| :--- | :--- | :--- |
| [W] `RESP2`/`RESP3` 协议协商与大帧流水线 | 执行 `HELLO 2`/`HELLO 3`, 单包粘连多命令流水线, `1.5 MiB` 分片包以及畸形协议帧 | 协议版本切换准确, 流水线批量按序返回, 大帧无损往返, 畸形帧先回错再断连 |
| [W] 连接鉴权, 单库 `SELECT 0` 与运维命令 | 配置 `requirepass` 测试未鉴权拦截与 `AUTH`, 执行 `SELECT 0`/`1`, `CLIENT`, `INFO`, `CONFIG GET` 与 `CLUSTER INFO` | 鉴权与 `SELECT 1` 越界拒绝准确, 运维命令输出符合规范, 单机 `CLUSTER *` 返回禁用提示 |
| [W] `INFO` 全段指标, 延迟分位, 存储统计与按段过滤 | 写入并 `SAVE` 后多次 `GET`, 依次执行 `INFO`, `INFO storage`, `INFO latency stats` 与未知段名 | 全段含 `# Latency` 与 `# Storage` 且记录真实非零计数与延迟/缓存指标, 单段与多段过滤准确, 未知段返回空串 |
| [W] `SLOWLOG` 慢日志记录, 参数截断与 `CONFIG SET` 动态调节 | 设置 `slowlog-log-slower-than = 0` 执行大参数写读与 `EVAL`, 再执行 `SLOWLOG GET`/`LEN`/`RESET` 与 `CONFIG SET` 动态缩容/禁用 | 6 元组格式完整, 超 128 字节参数正确截断, `CONFIG SET` 实时生效且缩容/禁用行为符合规范 |
| [W] 双连接 `PubSub` 实时推送与退订恢复 | 建立订阅连接与发布连接, 订阅后发布消息并执行 `UNSUBSCRIBE` | 订阅连接实时收到 `message` 推送, 退订后恢复普通命令执行 |
| [W] 配置文件加载与停服重启持久化 | 分别加载 `.toml` 与 `.json` 配置启动写入, 调用 `shutdown()` 后同目录重启 | 配置校验通过, 停服优雅排空落盘, 重启后已写数据 100% 恢复 |
| [W] `worker_threads=0` 模式解析与 `bind` 端口 `0` | 以 2C/4C/8C 单机与 2C/4C 集群 CPU 数调用纯函数解析, 并设置显式非零配置与 `127.0.0.1:0` 监听 | 2C 单机 `0 -> 2`, 2C 集群 `0 -> 1`, 4C/8C 单机 `4/8`, 4C 集群 `2`, 显式值保持不变; 端口 `0` 两种模式均只创建单个监听且返回非零实际端口 |
