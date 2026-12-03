# 在线 `SlotMigration` 白盒测试用例映射

对应规约: [slot-migration.md](./slot-migration.md).

## 场景清单

| 场景名称 | 测试输入与前置条件 | 预期结果 |
| :--- | :--- | :--- |
| [W] 归属版本围栏与自环 `ASK` 防卫 | 注入延迟旧源组写日志, 旧版本 SST 以及 `Migrating`/`CuttingOver` 期间目标端 `ASKING` 请求 | 过期 `MetaCF`/`SubkeyCF` 与旧版本 SST 均被拦截, 回迁高版本放行; 目标端返回 `TRYAGAIN` 无自环 |
| [W] 三节点全类型在线迁槽与往返迁移 | 写入 `InlineString`, `> 4 KiB` `ChunkedString`, `Hash` 与 `ZSet`, 执行 `G1 -> G2 -> G1` 往返及空槽/非法迁移 | 迁槽后全节点副本一致, 空槽迁移正常完成, 非法目标参数明确拒绝 |
| [W] 共享 `DataDB` 清理隔离与过期源日志拦截 | 分别在共享成员节点与非目标成员节点触发迁后清理并重放延迟源组日志 | 共享成员不误删已迁入数据, 非目标成员正确清理旧 `MetaCF` 键, 延迟源日志不覆盖新主 |
| [W] 落后 Follower 缺失暂存文件补拉恢复 | 在未预先推送 `transfer_id` 暂存文件的 Follower 上应用 `InstallSlotRange` | 通过 `FetchMigrationSst` 向目标 Leader 补拉 SST 后完成导入, 节点零 Fatal 停机 |

## 运行命令

```sh
cargo test --lib cluster::
```
