# 在线 `SlotMigration` 白盒测试用例映射

对应规约: [slot-migration.md](./slot-migration.md).

## 场景清单

| 用例编号 | 覆盖目标 | 核心断言 |
| :--- | :--- | :--- |
| `CLU-MIG-01` | 归属版本围栏与自环 `ASK` 防卫 | 延迟旧源组 `MetaCF`/`SubkeyCF` 操作被拦截, 旧版本 SST 被拦截, 回迁高版本放行; `Migrating`/`CuttingOver` 期间目标 Leader 收到 `ASKING` 返回 `TRYAGAIN` 无自环重定向 |
| `CLU-MIG-02` | 三节点全类型在线迁槽与往返迁移 | `InlineString`, `> 4 KiB` `ChunkedString`, `Hash`, `ZSet` 在迁槽后全节点副本一致, 支持空槽迁移, 往返迁移 (`G1 -> G2 -> G1`) 与非法目标拒绝 |
| `CLU-MIG-03` | 共享 `DataDB` 清理隔离与过期源日志拦截 | 共享成员节点执行清理时不误删已迁入数据, 非目标成员节点正确清理旧 `MetaCF` 键, 延迟源组日志不覆盖新主数据 |

## 运行命令

```sh
cargo test --lib cluster::
```
