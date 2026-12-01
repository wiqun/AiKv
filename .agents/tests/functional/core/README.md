# 常规功能黑盒: 核心协议与数据类型契约

本目录存放**在线安全, 可重复执行**的 `AiKv` 核心产品契约测试 (`[FC]` 前缀), 验证 `RESP2`/`RESP3` 线格式, 二进制安全数据类型, 过期重命名, 错误语义及集群拓扑与跨槽拦截契约.

## 1. 前置环境检查与数据预热

- **环境检查**: 复用会话级 `TargetContext`, 自动完成 `PING`, Single / Cluster 探测与探针读写删自检.
- **数据预热与隔离**: 全部测试键使用唯一 `IsolationPrefix` 与 `CaseNamespace`, 结束后通过 `SCAN` + `DEL` 清理, **严禁 `FLUSHALL` / `FLUSHDB`**.

## 2. 执行命令

```sh
uv run --project .agents/tests pytest .agents/tests/functional/core/
```

## 3. 测试场景清单 (`4` 条 `[FC]`)

| 场景名称 | 被测能力 | 输入与代表规模 | 预期外部观测结果 |
| :--- | :--- | :--- | :--- |
| `[FC]` 协议握手与二进制字符串生命周期 | `PING`/`ECHO`, `HELLO 2/3`, 二进制安全与 `64 KiB` 分块, `INCR`/`MSETNX` | `\x00`/`\r\n`/空值/`64 KiB` 载荷 + 带 TTL 计数 | 协商成功, 字节零损坏, 计数保留 TTL, `MSETNX` 原子互斥 |
| `[FC]` 四大集合 CRUD 与空键自动清理 | `Hash`, `Set`, `List`, `ZSet` 增删查与空清理 | 写入多元素后逐一移除至空 | 读写有序或内容一致, 移除最后一个元素后 `EXISTS == 0` |
| `[FC]` 键过期, 删除与错误语义 | `EXPIRE`/`PTTL`/`PERSIST`/`UNLINK` 与异常拦截 | 过期续期 + `WRONGTYPE` + 错误参数/未知命令 | TTL 切换准确, `UNLINK` 后旧键消失, 异常返回标准 RESP 错误 |
| `[FC]` 集群拓扑查询与跨槽多键拦截 | `CLUSTER INFO`/`SLOTS`/`NODES`/`SHARDS`/`MYID`/`KEYSLOT`/`MIGRATION` | 集群模式多槽 `MGET` 与槽键扫描 | 全部拓扑输出格式合法, 跨槽 `MGET` 返回 `CROSSSLOT` |
