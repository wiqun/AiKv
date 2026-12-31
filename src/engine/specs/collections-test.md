# 集合与 Streams 白盒测试

对应契约: [collections.md](./collections.md)

## 运行命令

```sh
cargo test --lib engine::
```

## 场景清单

| 场景名称 | 测试输入与前置条件 | 预期结果 |
| :--- | :--- | :--- |
| [W] 大集合删除重建逻辑隔离与压实回收 | 对 `Hash`, `Set`, `ZSet` 写入超 `64` 个元素后执行 `DEL` 并重建同名集合, 随后压实 | 新集合完全不受旧 `Subkey` 污染, `DataDB::compact_all` 后旧子键物理回收 |
| [W] 集合键 `0x01` 与元素 `65535 B` 守卫 | 传入含 `0x01` 字节的集合主名或超 `65535 B` 的成员/字段执行写命令 | 均明确返回错误并拒绝写入, 既有合法集合状态不被破坏 |
| [W] 集合元素清空自动删除 `MetaKey` | 对 `Hash`/`Set`/`ZSet`/`List` 执行 `HDEL`/`SREM`/`ZREM`/`LPOP`/`LTRIM` 直至归零 | 归零后立即删除对应 `MetaKey`, 校验 `EXISTS == 0` |
| [W] `List` 连续游标与 `LREM`/`LINSERT` 重排 | 组合执行 `LPUSH`, `RPUSH`, `LTRIM`, `LREM` 与 `LINSERT` 后按索引与范围读取 | `[head, tail)` 始终连续, `LRANGE` 与 `LINDEX` 索引语义与 Redis 一致 |
| [W] `ZSet` 53-bit 位打包分值与开闭区间查询 | 写入 `(cnt << 32) \| ts` 分值, 执行带 `(`, `WITHSCORES`, `LIMIT` 的区间查询与 `ZRANGEBYLEX` | 53-bit 分值精度无损往返, 开闭区间, 字典序过滤与分页结果精确 |
| [W] `ZCOUNT`/`ZREMRANGEBYSCORE` 范围 seek 与多 member `ZREM` | 写入多分值成员后执行闭区间/开区间 `ZCOUNT`, 范围删除与含缺失/重复成员的多 `ZREM` | 计数与删除范围精确, 多 member 批量点查与重复成员回退不改变结果, 归零自动删除 `MetaKey` |
| [W] `HSET`/`HDEL` 重复字段顺序语义 | 对新建与已有 Hash 执行同批重复字段 `HSET`/`HDEL`, 并混合缺失字段 | 新增计数与最终字段值精确匹配 Redis, 重复删除只扣减一次大小, 归零自动删除 `MetaKey` |
| [W] `SMISMEMBER`/`ZMSCORE` 批量查询状态覆盖 | 对 Set/ZSet 执行含命中/缺失/重复 member 的批量查询, 并覆盖过期键, 错类型键与 overlay 未提交写入 | 返回顺序与重复项精确, 缺失项返回 `0`/Nil, 过期视同缺失, 错类型返回 `WrongType`, overlay 未提交写入可见 |
| [W] `Streams` 单调 ID 生成与 `XDEL` 清空延续 | 混合使用 `*` 自动生成, 倒退显式 ID 以及 `XDEL` 清空后再执行 `XADD` | 倒退 ID 报错拒绝, `XDEL` 清空后新 `XADD` 仍严格单调大于原 `last_id` |
