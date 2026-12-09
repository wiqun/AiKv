# common: 命令支持矩阵与三引擎对比规约

> 对照基准: `Kvrocks` 以 `v2.17.0` 为准, `Redis` 以 `8.12.0` 核心命令集为准 (不含 Redis Stack 模块).
> 表中 `✓` 表示支持或语义一致, `✗` 表示不支持; 存在差异时在「语义」列直接说明区别. 对应白盒测试见 [command-matrix-test.md](./command-matrix-test.md).

```mermaid
flowchart LR
    Meta["CommandMeta 注册表 (common)"] --> Dispatch["Dispatcher 分发"]
    Dispatch --> Engine["engine: String/Hash/List/Set/ZSet/Stream/JSON/Key/ATOM"]
    Dispatch --> Script["script: EVAL/EVALSHA/SCRIPT"]
    Dispatch --> PubSub["pubsub: PUBLISH/SUBSCRIBE/UNSUBSCRIBE"]
    Dispatch --> Server["server / cluster: 会话/运维/集群命令"]
```

---

## 1. String (19 条)

| 命令 | AiKv | Kvrocks (2.17.0) | Redis (8.12.0) | 语义 |
| :--- | :---: | :---: | :---: | :--- |
| `GET` | ✓ | ✓ | ✓ | ✓ |
| `SET` | ✓ | ✓ | ✓ | ✓ (支持 `EX`/`PX`/`EXAT`/`PXAT`/`NX`/`XX`/`KEEPTTL`/`GET`) |
| `SETNX` | ✓ | ✓ | ✓ | ✓ |
| `SETEX` | ✓ | ✓ | ✓ | ✓ |
| `PSETEX` | ✓ | ✓ | ✓ | ✓ |
| `GETSET` | ✓ | ✓ | ✓ | ✓ |
| `MGET` | ✓ | ✓ | ✓ | ✓ (集群下要求同 Slot) |
| `MSET` | ✓ | ✓ | ✓ | ✓ (集群下要求同 Slot) |
| `MSETNX` | ✓ | ✓ | ✓ | ✓ (集群下要求同 Slot) |
| `STRLEN` | ✓ | ✓ | ✓ | ✓ |
| `GETRANGE` | ✓ | ✓ | ✓ | ✓ (AiKv 对 `> 32 KiB` 大值按 `4 KiB` 分块局部读取) |
| `SUBSTR` | ✓ | ✓ | ✓ | ✓ (`GETRANGE` 别名) |
| `SETRANGE` | ✓ | ✓ | ✓ | ✓ (AiKv 对 `> 32 KiB` 大值按 `4 KiB` 分块局部写入) |
| `APPEND` | ✓ | ✓ | ✓ | ✓ |
| `INCR` | ✓ | ✓ | ✓ | ✓ |
| `DECR` | ✓ | ✓ | ✓ | ✓ |
| `INCRBY` | ✓ | ✓ | ✓ | ✓ |
| `DECRBY` | ✓ | ✓ | ✓ | ✓ |
| `INCRBYFLOAT` | ✓ | ✓ | ✓ | ✓ |

## 2. Bitmap (7 条)

| 命令 | AiKv | Kvrocks (2.17.0) | Redis (8.12.0) | 语义 |
| :--- | :---: | :---: | :---: | :--- |
| `SETBIT` | ✓ | ✓ | ✓ | ✓ |
| `GETBIT` | ✓ | ✓ | ✓ | ✓ |
| `BITCOUNT` | ✓ | ✓ | ✓ | ✓ |
| `BITPOS` | ✓ | ✓ | ✓ | ✓ |
| `BITOP` | ✓ | ✓ | ✓ | ✓ (集群下要求全部键同 Slot) |
| `BITFIELD` | ✓ | ✗ | ✓ | 默认 MSB-first; 启用编译特性 `bitfield-lsb` 后为 LSB-first (`INFO server` `bitfield_mode` 可见) |
| `BITFIELD_RO` | ✓ | ✗ | ✓ | 同上 (`BITFIELD` 只读子命令) |

## 3. Hash (13 条)

| 命令 | AiKv | Kvrocks (2.17.0) | Redis (8.12.0) | 语义 |
| :--- | :---: | :---: | :---: | :--- |
| `HSET` | ✓ | ✓ | ✓ | ✓ |
| `HMSET` | ✓ | ✓ | ✓ | ✓ |
| `HSETNX` | ✓ | ✓ | ✓ | ✓ |
| `HGET` | ✓ | ✓ | ✓ | ✓ |
| `HMGET` | ✓ | ✓ | ✓ | ✓ |
| `HDEL` | ✓ | ✓ | ✓ | ✓ |
| `HEXISTS` | ✓ | ✓ | ✓ | ✓ |
| `HLEN` | ✓ | ✓ | ✓ | ✓ |
| `HKEYS` | ✓ | ✓ | ✓ | ✓ |
| `HVALS` | ✓ | ✓ | ✓ | ✓ |
| `HGETALL` | ✓ | ✓ | ✓ | ✓ |
| `HINCRBY` | ✓ | ✓ | ✓ | ✓ |
| `HINCRBYFLOAT` | ✓ | ✓ | ✓ | ✓ |

## 4. List (13 条)

| 命令 | AiKv | Kvrocks (2.17.0) | Redis (8.12.0) | 语义 |
| :--- | :---: | :---: | :---: | :--- |
| `LPUSH` | ✓ | ✓ | ✓ | ✓ |
| `LPUSHX` | ✓ | ✓ | ✓ | ✓ |
| `RPUSH` | ✓ | ✓ | ✓ | ✓ |
| `RPUSHX` | ✓ | ✓ | ✓ | ✓ |
| `LPOP` | ✓ | ✓ | ✓ | ✓ |
| `RPOP` | ✓ | ✓ | ✓ | ✓ |
| `LLEN` | ✓ | ✓ | ✓ | ✓ |
| `LRANGE` | ✓ | ✓ | ✓ | ✓ |
| `LINDEX` | ✓ | ✓ | ✓ | ✓ |
| `LSET` | ✓ | ✓ | ✓ | ✓ |
| `LREM` | ✓ | ✓ | ✓ | ✓ |
| `LTRIM` | ✓ | ✓ | ✓ | ✓ |
| `LINSERT` | ✓ | ✓ | ✓ | ✓ |

## 5. Set (8 条)

| 命令 | AiKv | Kvrocks (2.17.0) | Redis (8.12.0) | 语义 |
| :--- | :---: | :---: | :---: | :--- |
| `SADD` | ✓ | ✓ | ✓ | ✓ |
| `SREM` | ✓ | ✓ | ✓ | ✓ |
| `SISMEMBER` | ✓ | ✓ | ✓ | ✓ |
| `SMISMEMBER` | ✓ | ✓ | ✓ | ✓ |
| `SMEMBERS` | ✓ | ✓ | ✓ | ✓ |
| `SCARD` | ✓ | ✓ | ✓ | ✓ |
| `SPOP` | ✓ | ✓ | ✓ | ✓ |
| `SRANDMEMBER` | ✓ | ✓ | ✓ | ✓ |

## 6. ZSet (21 条)

| 命令 | AiKv | Kvrocks (2.17.0) | Redis (8.12.0) | 语义 |
| :--- | :---: | :---: | :---: | :--- |
| `ZADD` | ✓ | ✓ | ✓ | ✓ |
| `ZREM` | ✓ | ✓ | ✓ | ✓ |
| `ZSCORE` | ✓ | ✓ | ✓ | ✓ |
| `ZMSCORE` | ✓ | ✓ | ✓ | ✓ |
| `ZRANK` | ✓ | ✓ | ✓ | ✓ |
| `ZREVRANK` | ✓ | ✓ | ✓ | ✓ |
| `ZRANGE` | ✓ | ✓ | ✓ | ✓ |
| `ZREVRANGE` | ✓ | ✓ | ✓ | ✓ |
| `ZRANGEBYSCORE` | ✓ | ✓ | ✓ | ✓ |
| `ZREVRANGEBYSCORE` | ✓ | ✓ | ✓ | ✓ |
| `ZRANGEBYLEX` | ✓ | ✓ | ✓ | ✓ |
| `ZREVRANGEBYLEX` | ✓ | ✓ | ✓ | ✓ |
| `ZLEXCOUNT` | ✓ | ✓ | ✓ | ✓ |
| `ZCARD` | ✓ | ✓ | ✓ | ✓ |
| `ZCOUNT` | ✓ | ✓ | ✓ | ✓ |
| `ZINCRBY` | ✓ | ✓ | ✓ | ✓ |
| `ZPOPMIN` | ✓ | ✓ | ✓ | ✓ |
| `ZPOPMAX` | ✓ | ✓ | ✓ | ✓ |
| `ZREMRANGEBYLEX` | ✓ | ✓ | ✓ | ✓ |
| `ZREMRANGEBYRANK` | ✓ | ✓ | ✓ | ✓ |
| `ZREMRANGEBYSCORE` | ✓ | ✓ | ✓ | ✓ |

## 7. Stream (5 条)

| 命令 | AiKv | Kvrocks (2.17.0) | Redis (8.12.0) | 语义 |
| :--- | :---: | :---: | :---: | :--- |
| `XADD` | ✓ | ✓ | ✓ | ✓ (暂不支持 Consumer Group 消费组族命令) |
| `XDEL` | ✓ | ✓ | ✓ | ✓ |
| `XRANGE` | ✓ | ✓ | ✓ | ✓ |
| `XREVRANGE` | ✓ | ✓ | ✓ | ✓ |
| `XLEN` | ✓ | ✓ | ✓ | ✓ |

## 8. JSON 与事务扩展 (13 条)

| 命令 | AiKv | Kvrocks (2.17.0) | Redis (8.12.0) | 语义 |
| :--- | :---: | :---: | :---: | :--- |
| `JSON.GET` | ✓ | ✓ | ✗ | Redis 核心无 (需 RedisJSON 模块); AiKv 与 Kvrocks 均支持 JSONPath 读取 |
| `JSON.MGET` | ✓ | ✓ | ✗ | 同上 (集群下要求全部键同 Slot) |
| `JSON.SET` | ✓ | ✓ | ✗ | 同上 (AiKv 为原生文档存储) |
| `JSON.DEL` | ✓ | ✓ | ✗ | 同上 |
| `JSON.UPDATE` | ✓ | ✗ | ✗ | AiKv 独有扩展, 支持带版本条件更新与 TTL 保留 |
| `JSON.NUMINCRBY` | ✓ | ✓ | ✗ | Redis 核心无; 数值增量更新 |
| `JSON.ARRAPPEND` | ✓ | ✓ | ✗ | 同上 |
| `JSON.MSET` | ✓ | ✓ | ✗ | 同上 (集群下要求全部键同 Slot) |
| `JSON.TYPE` | ✓ | ✓ | ✗ | 同上 |
| `JSON.STRLEN` | ✓ | ✓ | ✗ | 同上 |
| `JSON.ARRLEN` | ✓ | ✓ | ✗ | 同上 |
| `JSON.OBJLEN` | ✓ | ✓ | ✗ | 同上 |
| `ATOM.EXEC` | ✓ | ✗ | ✗ | AiKv 独有扩展: 单请求 JSON 数组形式执行多命令隔离原子批 (整批提交或回滚), 替代 `MULTI`/`EXEC` |

## 9. Key (13 条)

| 命令 | AiKv | Kvrocks (2.17.0) | Redis (8.12.0) | 语义 |
| :--- | :---: | :---: | :---: | :--- |
| `DEL` | ✓ | ✓ | ✓ | ✓ (AiKv 对集合按版本代际 O(1) 逻辑删除, 后台 Compaction 清理) |
| `UNLINK` | ✓ | ✓ | ✓ | ✓ (AiKv 与 `DEL` 均采用 O(1) 元数据删除, 行为一致) |
| `EXISTS` | ✓ | ✓ | ✓ | ✓ |
| `TYPE` | ✓ | ✓ | ✓ | ✓ |
| `EXPIRE` | ✓ | ✓ | ✓ | ✓ |
| `EXPIREAT` | ✓ | ✓ | ✓ | ✓ |
| `TTL` | ✓ | ✓ | ✓ | ✓ |
| `PTTL` | ✓ | ✓ | ✓ | ✓ |
| `PERSIST` | ✓ | ✓ | ✓ | ✓ |
| `KEYS` | ✓ | ✓ | ✓ | ✓ |
| `SCAN` | ✓ | ✓ | ✓ | ✓ |
| `DUMP` | ✓ | ✓ | ✓ | ✓ (三者内部序列化格式各自独立, 不跨引擎互导) |
| `RESTORE` | ✓ | ✓ | ✓ | 同上 (`RESTORE` 仅还原同引擎 `DUMP` 载荷) |

## 10. Script (5 条)

| 命令 | AiKv | Kvrocks (2.17.0) | Redis (8.12.0) | 语义 |
| :--- | :---: | :---: | :---: | :--- |
| `EVAL` | ✓ | ✓ | ✓ | AiKv 与 Redis 使用标准 Lua 5.1; Kvrocks 使用 LuaJIT |
| `EVALSHA` | ✓ | ✓ | ✓ | 同上 |
| `EVAL_RO` | ✓ | ✓ | ✓ | 同上 (只读沙箱, 拒绝写命令) |
| `EVALSHA_RO` | ✓ | ✓ | ✓ | 同上 |
| `SCRIPT` | ✓ | ✓ | ✓ | ✓ (`LOAD`/`EXISTS`/`FLUSH`) |

## 11. PubSub (3 条)

| 命令 | AiKv | Kvrocks (2.17.0) | Redis (8.12.0) | 语义 |
| :--- | :---: | :---: | :---: | :--- |
| `PUBLISH` | ✓ | ✓ | ✓ | ✓ (AiKv 集群下跨节点广播) |
| `SUBSCRIBE` | ✓ | ✓ | ✓ | ✓ |
| `UNSUBSCRIBE` | ✓ | ✓ | ✓ | ✓ |

## 12. Server (19 条)

| 命令 | AiKv | Kvrocks (2.17.0) | Redis (8.12.0) | 语义 |
| :--- | :---: | :---: | :---: | :--- |
| `PING` | ✓ | ✓ | ✓ | ✓ |
| `ECHO` | ✓ | ✓ | ✓ | ✓ |
| `TIME` | ✓ | ✓ | ✓ | ✓ |
| `AUTH` | ✓ | ✓ | ✓ | AiKv 仅支持 `requirepass` 单密码 (`AUTH <pass>`), 不支持 Redis ACL 用户名 |
| `HELLO` | ✓ | ✓ | ✓ | ✓ (支持 RESP2 / RESP3 协议版本协商) |
| `QUIT` | ✓ | ✓ | ✓ | ✓ |
| `SELECT` | ✓ | ✓ | ✓ | AiKv 固定单库 `DB 0`, 非 `0` 返回 `DB index is out of range`; Kvrocks 仅支持 `DB 0`; Redis 默认 16 库 |
| `DBSIZE` | ✓ | ✓ | ✓ | ✓ |
| `FLUSHDB` | ✓ | ✓ | ✓ | ✓ |
| `FLUSHALL` | ✓ | ✓ | ✓ | ✓ |
| `INFO` | ✓ | ✓ | ✓ | 字段与分段存在差异, 详见 [info-sections.md](../../server/specs/info-sections.md) |
| `CONFIG` | ✓ | ✓ | ✓ | AiKv 支持 `CONFIG GET <pattern>` (9 项只读镜像含 `slowlog-*`) 与 `CONFIG SET slowlog-log-slower-than|slowlog-max-len` |
| `SLOWLOG` | ✓ | ✓ | ✓ | 支持 `GET [count]` / `LEN` / `RESET` (默认阈值 `5_000 us`, 上限 `2048` 条) |
| `COMMAND` | ✓ | ✓ | ✓ | ✓ (`COMMAND`/`COUNT`/`DOCS`/`INFO`) |
| `CLIENT` | ✓ | ✓ | ✓ | AiKv 支持 `SETINFO`/`SETNAME`/`GETNAME`/`ID`/`PING` |
| `OBJECT` | ✓ | ✓ | ✓ | AiKv 仅提供基础子命令检查 |
| `SAVE` | ✓ | ✗ | ✓ | Kvrocks 2.17.0 不支持 `SAVE`; AiKv 执行 `DataDB::flush_all` 同步刷盘 |
| `BGSAVE` | ✓ | ✓ | ✓ | ✓ |
| `SHUTDOWN` | ✓ | ✓ | ✓ | ✓ (支持 `NOSAVE`) |

## 13. Cluster (4 条)

| 命令 | AiKv | Kvrocks (2.17.0) | Redis (8.12.0) | 语义 |
| :--- | :---: | :---: | :---: | :--- |
| `CLUSTER` | ✓ | ✓ | ✓ | AiKv 基于 MultiRaft, 支持 `INFO`/`SLOTS`/`NODES`/`SHARDS`/`MYID`/`KEYSLOT`/`COUNTKEYSINSLOT`/`GETKEYSINSLOT`/`MIGRATE`/`MIGRATION`/`SETSLOT`/`ADDNODE`/`DELNODE`/`REBALANCE`/`HELP`; 不使用 `CLUSTER MEET`/`ADDSLOTS` |
| `READONLY` | ✓ | ✓ | ✓ | ✓ |
| `READWRITE` | ✓ | ✓ | ✓ | ✓ |
| `ASKING` | ✓ | ✓ | ✓ | ✓ |

---

## 14. Kvrocks / Redis 常见但 AiKv 暂不支持的命令族

| 命令族 / 代表命令 | AiKv | Kvrocks (2.17.0) | Redis (8.12.0) | 说明 / 替代方案 |
| :--- | :---: | :---: | :---: | :--- |
| `MULTI` / `EXEC` / `DISCARD` / `WATCH` | ✗ | ✓ | ✓ | AiKv 使用 `ATOM.EXEC` 或 `EVAL`/`EVALSHA` 实现同槽原子批 |
| `BLPOP` / `BRPOP` / `BZPOPMIN` / `BZPOPMAX` | ✗ | ✓ | ✓ | 暂不支持阻塞式弹出命令 |
| `SINTER` / `SUNION` / `SDIFF` / `ZINTERSTORE` / `ZUNIONSTORE` | ✗ | ✓ | ✓ | 暂不支持多集合服务端集合运算 |
| `PFADD` / `PFCOUNT` / `PFMERGE` | ✗ | ✓ | ✓ | 暂不支持 HyperLogLog |
| `GEOADD` / `GEODIST` / `GEOSEARCH` | ✗ | ✓ | ✓ | 暂不支持地理位置索引 |
| `PSUBSCRIBE` / `PUNSUBSCRIBE` | ✗ | ✓ | ✓ | 当前仅支持精确频道 `SUBSCRIBE`/`UNSUBSCRIBE` |
| `RENAME` / `RENAMENX` / `COPY` | ✗ | ✗ (仅部分版本) | ✓ | 暂不支持跨键重命名/复制 |
| `ACL *` | ✗ | ✗ | ✓ | 鉴权仅通过 `requirepass` |
| `REPLICAOF` / `SLAVEOF` / `PSYNC` | ✗ | ✓ | ✓ | AiKv 集群复制由内置 MultiRaft 接管, 无外部主从复制命令 |
| `CLUSTER MEET` / `CLUSTER ADDSLOTS` | ✗ | ✓ (部分) | ✓ | AiKv 初始通过 TOML 静态 `cluster.peers` 与 `bootstrap = true` 组网, 后续通过 `--join` + `CLUSTER ADDNODE`/`REBALANCE`/`DELNODE` 在线扩缩容, 详见 [error-and-config.md](./error-and-config.md) |
