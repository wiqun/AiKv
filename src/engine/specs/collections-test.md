# 集合与 Streams 白盒测试

对应契约: [collections.md](./collections.md)

## 运行命令

```sh
rtk bypass cargo test --lib engine::
```

## 场景清单

| 用例编号 | 覆盖目标 | 预期断言 |
| :--- | :--- | :--- |
| `ENG-COL-01` | 大集合 (`> 64`) `DEL` 后同名重建 | `Hash`/`Set`/`ZSet` 写入超 64 元素后 `DEL` 并重建, 旧 `Subkey` 不污染新集合; `DataDB::compact_all` 后物理回收 |
| `ENG-COL-02` | `0x01` 键与 `65535 B` 元素守卫 | 含 `0x01` 集合键与超 `65535 B` 元素均返回错误且不破坏既有数据 |
| `ENG-COL-03` | 空集合自动清理 `MetaKey` | `HDEL`/`SREM`/`ZREM`/`LPOP`/`LTRIM` 清空后 `EXISTS == 0` |
| `ENG-LIST-01` | `List` 连续游标与 `LREM`/`LINSERT` | `LPUSH`/`RPUSH`/`LTRIM`/`LREM`/`LINSERT` 后 `LRANGE` 与 `LINDEX` 索引连续准确 |
| `ENG-ZSET-01` | 53-bit 位打包 `score` 与开闭区间查询 | `(cnt << 32) \| ts` 无损往返, `(` 开区间, `WITHSCORES`, `LIMIT` 与 `ZRANGEBYLEX` 结果精确 |
| `ENG-STRM-01` | `Streams` 单调 ID, `XDEL` 与重排 | `*` 自动生成递增 ID, 倒退 ID 报错, `XDEL` 清空后新 `XADD` 仍保持单调 |
