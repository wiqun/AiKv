# 集合与 Streams 契约

定义 `Hash`, `Set`, `List`, `ZSet` 与 `Streams` 在统一 `MetaKey + CollectionVersion + Subkey` 模型下的存储与语义约束.

对应白盒测试清单: [collections-test.md](./collections-test.md)

## 1. 统一集合模型与守卫

```mermaid
flowchart LR
    Write["集合写入 / RESTORE"] --> Guard["validate_collection_key/element"]
    Guard --> Meta["MetaCF: MetaKey + CollectionVersion"]
    Meta --> Sub["SubkeyCF: 绑定 Version 的 Subkey"]
    Del["DEL / 清空元素"] -->|"O(1) 删除 MetaKey"| Drop["旧 Subkey 逻辑屏蔽"]
    Rebuild["重建同名集合"] -->|"分配新 Version"| Meta
```

- 所有集合与 `Streams` 均由 `MetaCF` 元信息 (`CollectionVersion` + 元计数/边界) 与 `SubkeyCF` 元素记录组成, 不设小集合内联双路径;
- 集合写入与 `RESTORE` 恢复前强制调用 `validate_collection_key` (拒绝 `0x01`) 与 `validate_collection_element` (拒绝 `> 65535 B`);
- 集合操作 (`HDEL`/`SREM`/`LPOP`/`RPOP`/`LTRIM`/`ZREM`/`ZPOPMIN`/`ZPOPMAX`/`ZREMRANGEBY*`) 使 `size == 0` 时立即删除 `MetaKey` (`EXISTS == 0`);
- 重建同名集合时由 `VersionGenerator` 分配全新 `CollectionVersion`, 立即逻辑屏蔽旧 `Subkey`.

## 2. Hash, Set 与 List

- `Hash` (`HSET`/`HMSET`/`HSETNX`/`HGET`/`HMGET`/`HDEL`/`HEXISTS`/`HLEN`/`HKEYS`/`HVALS`/`HGETALL`/`HINCRBY`/`HINCRBYFLOAT`): 无序协议语义, `SubkeyTag::Hash` 载荷为 `field`; 多字段 `HSET`/`HDEL` 复用连续前缀缓冲, 小批量复用缓冲逐键点查, 大批量 (`>= 16` 字段) 走单次 `multi_get_pinned` 批量点查, 出现重复字段时回退逐条读写以保持计数与大小扣减语义;
- `Set` (`SADD`/`SREM`/`SISMEMBER`/`SMISMEMBER`/`SMEMBERS`/`SCARD`/`SPOP`/`SRANDMEMBER`/`SSCAN`): 无序协议语义, `SubkeyTag::Set` 载荷为 `member`, 支持正负 `count` 与游标分页扫描; `SMISMEMBER` 携带 `NO_READ_SNAPSHOT`, 单次 `multi_get_pinned` 批量查询 member 并保持重复/缺失顺序;
- `List` (`LPUSH`/`LPUSHX`/`RPUSH`/`RPUSHX`/`LPOP`/`RPOP`/`LLEN`/`LRANGE`/`LINDEX`/`LSET`/`LREM`/`LTRIM`/`LINSERT`): 初始游标 `u64::MAX / 2`, 保持 `[head, tail)` 严格连续 (`tail - head == size`); `LTRIM` 仅删裁剪端 `Subkey`, `LREM`/`LINSERT` 变更后分配新 `CollectionVersion` 紧凑重排.

## 3. ZSet 与 Streams

- `ZSet` 维护双 `Subkey`: `SubkeyTag::ZSetMember` (`member -> f64 BE`) 与 `SubkeyTag::ZSetScore` (`[encode_sortable_score(score): 8B][member] -> []`);
- 支持 `ZADD` (`NX`/`XX`/`GT`/`LT`/`CH`/`INCR`), `ZREM`, `ZSCORE`, `ZMSCORE`, `ZRANK`, `ZREVRANK`, `ZRANGE`/`ZREVRANGE`, `ZRANGEBYSCORE`/`ZREVRANGEBYSCORE`, `ZRANGEBYLEX`/`ZREVRANGEBYLEX`, `ZCOUNT`, `ZLEXCOUNT`, `ZINCRBY`, `ZPOPMIN`/`ZPOPMAX`, `ZREMRANGEBYRANK`/`ZREMRANGEBYSCORE`/`ZREMRANGEBYLEX`; `ZMSCORE` 携带 `NO_READ_SNAPSHOT`, 单次 `multi_get_pinned` 批量读取 member 分值并保持重复/缺失顺序; `ZREM` 多 member 复用连续前缀缓冲, 小批量逐键点查且大批量 (`>= 16` member) 走单次 `multi_get_pinned`, 重复 member 回退逐条删除, `ZCOUNT`/`ZREMRANGEBYSCORE` 通过 `score_scan_bounds` 精准 seek 后保持开闭区间过滤, `ZADD` 选项零分配比较;
- `Streams` (`XADD`/`XDEL`/`XRANGE`/`XREVRANGE`/`XLEN`): 支持 `*`, `<ms>-*` 与显式 `ms-seq` 且强制单调 `> last_id` (拒绝 `0-0`); `XDEL` 清空后保留 `MetaValue::Stream` 与 `last_id` 以维持后续 `XADD` 单调性.
