# 网络流水线, 运维命令与生命周期白盒测试

本测试契约验证 [network-and-lifecycle.md](./network-and-lifecycle.md) 中的真实 TCP 流水线, `AUTH`/`HELLO`/`INFO`/`CLIENT`, `PubSub` 推送以及停服重启持久化.

## 运行命令

```sh
cargo test --lib server::
```

## 场景清单

| 用例编号 | 覆盖目标 | 核心断言 |
| :--- | :--- | :--- |
| `SRV-NET-01` | `RESP2`/`RESP3` 与大帧流水线 | `HELLO 2`/`HELLO 3` 切换正确; 单包多命令流水线批量返回; `1.5 MiB` 分片包无损读写; 畸形帧回错断连 |
| `SRV-AUTH-01` | 鉴权, `SELECT 0` 与运维命令 | `NOAUTH`/`WRONGPASS`/`AUTH` 正确; `SELECT 1` 被拒; `CLIENT SETINFO`/`INFO`/`CONFIG GET`/`CLUSTER INFO`/`QUIT` 符合契约 |
| `SRV-PUBSUB-01` | 双连接 `PubSub` 实时推送 | 订阅连接实时收到 `message` 推送, 退订后恢复普通命令 |
| `SRV-LIFE-01` | 配置加载与停服重启持久化 | `TOML`/`JSON` 配置加载校验通过; `shutdown()` 后同目录重启数据 100% 恢复 |
