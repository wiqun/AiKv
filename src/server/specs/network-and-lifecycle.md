# 网络流水线, 运维命令与生命周期规约

本规约定义 `tokio` TCP 连接处理, `RESP2`/`RESP3` 会话状态, 连接态与运维命令, `PubSubHub` 推送桥接以及 `ServerState` 生命周期.

## 1. 流式 TCP 连接与批量流水线

```mermaid
flowchart LR
    Tcp["TCP 接入 (max_clients 护栏)"] --> Read["增量读入并喂入 RespParser"]
    Read --> Loop["循环 parse_next 批量解析帧"]
    Loop --> Dispatch["Dispatcher 分发执行并编码"]
    Dispatch --> Flush["单次批量写出响应"]
    Sub["SUBSCRIBE 订阅态"] -->|"tokio::select!"| Push["实时刷出 PubSubHub 推送"]
```

- 每条连接配置 `tcp_nodelay`, 并按 `ServerConfig` 参数构造 `RespParser` (`proto_max_bulk_len`, `proto_max_buffer_size`, `proto_max_parse_depth`), 受最大连接数信号量保护.
- `SO_REUSEPORT` `WorkerRuntime` 监听数量: `worker_threads > 0` 按显式配置; `0` 时单机取 `available_parallelism().clamp(2, 8)` (2C 容器为 `2`), 集群取 `(cpus / 2).clamp(1, 8)` (2C 节点为 `1`); `bind` 端口为 `0` 时保持单监听用于测试探测.
- 每次 `stream.read` 后调用 `parser.feed`, 循环 `parser.parse_next()` 消费当前读缓冲内的全部完整帧, 依次执行并将响应编码写入同一发送缓冲后一次性 `write_all` 刷出.
- 支持 `read_timeout_ms` / `idle_timeout_ms` 超时断开, 协议解析错误先回写 `-ERR protocol error: ...` 再关闭连接.

## 2. 会话状态, 运维命令与 `PubSubHub` 推送

- **鉴权与协议协商**:
  - 配置 `requirepass` 时未鉴权连接除 `AUTH`/`HELLO`/`QUIT` 外统一返回 `NOAUTH`; `AUTH` 失败返回 `WRONGPASS`;
  - `HELLO 2|3 [AUTH user pass] [SETNAME name]` 原子切换 `ProtocolVersion` (`Resp2`/`Resp3`) 并返回标准服务端属性 `Map`.
- **单库与运维命令**:
  - `SELECT 0` 返回 `+OK`, 非零库返回越界错误;
  - `CLIENT SETINFO`/`SETNAME`/`GETNAME`/`ID`, `INFO [section ...]`, `CONFIG GET <pattern>`, `CONFIG SET slowlog-*`, `SLOWLOG GET|LEN|RESET`, `COMMAND [COUNT|INFO|DOCS]`, `SAVE`/`BGSAVE`, `SHUTDOWN [SAVE|NOSAVE]`;
  - `INFO` 支持 `all` / `default` / `everything` 全量输出或按 `server`, `clients`, `memory`, `persistence`, `stats`, `replication`, `cpu`, `commandstats`, `latencystats`, `errorstats`, `cluster`, `keyspace`, `aidb` 过滤, 其中 `# Memory` 暴露进程 `RSS`, cgroup 内存与 Lua 内存, `# LatencyStats` 暴露按命令耗时分位, `# AiDb` 暴露 `DataDB` 存储引擎统计, 缓存指标与热键缓存观测;
  - 单机模式下 `CLUSTER *` 返回 `"ERR This instance has cluster support disabled"`.
- **`PubSubHub` 实时推送**:
  - 首次 `SUBSCRIBE` 时在 `PubSubHub` 注册连接级有界异步推送通道; 订阅态下仅放行 `SUBSCRIBE`/`UNSUBSCRIBE`/`PING`/`QUIT`;
  - 通过 `tokio::select!` 监听订阅推送通道并立即 `write_all` 刷出 `["message", ch, payload]`, 断连或 `SHUTDOWN` 时自动注销清理.

## 3. `ServerState` 生命周期与配置加载

- `AiKvServer` 严格遵循 `Initializing` -> `Recovering` -> `Running` -> `Draining` -> `Closed` 状态转移;
- 集群模式下按 `ClusterConfig::consensus_threads` (默认 `0` 自动伸缩到 `2..=8`) 创建独立 `ConsensusRuntime`, 连接会话共享只读 `Arc<str>` 地址避免每命令字符串拷贝;
- `shutdown()` 先切至 `Draining` 停止接新连接并通知在途连接退出, 排空后调用 `DataDB::flush_all()` 落盘并置 `Closed`;
- `load_config_file(path)` 支持 `.toml` 与 `.json` 格式并执行全量 `AiKvConfig::validate()`.

对应组件白盒测试见 [network-and-lifecycle-test.md](./network-and-lifecycle-test.md).
