# 在线 `SlotMigration` 白盒测试用例映射

对应规约: [slot-migration.md](./slot-migration.md).

## 场景清单

| 场景名称 | 测试输入与前置条件 | 预期结果 |
| :--- | :--- | :--- |
| [W] 归属版本围栏与自环 `ASK` 防卫 | 注入延迟旧源组写日志, 旧版本 SST 以及 `Migrating`/`CuttingOver` 期间目标端 `ASKING` 请求 | 过期 `MetaCF`/`SubkeyCF` 与旧版本 SST 均被拦截, 回迁高版本放行; 目标端返回 `TRYAGAIN` 无自环 |
| [W] 三节点全类型在线迁槽与往返迁移 | 写入 `InlineString`, `> 4 KiB` `ChunkedString`, `Hash` 与 `ZSet`, 执行 `G1 -> G2 -> G1` 往返及空槽/非法迁移 | 迁槽后全节点副本一致, 空槽迁移正常完成, 非法目标参数明确拒绝 |
| [W] 共享 `DataDB` 清理隔离与过期源日志拦截 | 分别在共享成员节点与非目标成员节点触发迁后清理并重放延迟源组日志 | 共享成员不误删已迁入数据, 非目标成员正确清理旧 `MetaCF` 键, 延迟源日志不覆盖新主 |
| [W] 落后 Follower 缺失暂存文件补拉恢复 | 在未预先推送 `transfer_id` 暂存文件的 Follower 上应用 `InstallSlotRange` | 通过 `FetchMigrationSst` 向目标 Leader 补拉 SST 后完成导入, 节点零 Fatal 停机 |
| [W] `ReadyLoop` 在线迁槽与 `Witness` 保护 (`T31`) | 3 节点 2 组 `ReadyLoop` (`witness_replicas=1`) 向 `slot 0` 写入 15 键后执行 `migrate_slots(0, 1, dst_gid)` | `slot 0` 归属切换至 `dst_gid`, 全部 15 键在目标组数据副本完整可读, 非源组数据副本的 `Witness` 业务 `MetaCF` 为空 |
| [W] `ReadyLoop` 全类型/空槽/往返/并发写与 WAL 编码校验 (`T31`) | 3 节点 2 组 `ReadyLoop` 写入 `InlineString`/`ChunkedString`/`Hash`/`ZSet`, 迁槽期间并发执行写请求 (`ASK`/`MOVED`/`TRYAGAIN` 重试), 空槽迁移并往返迁回, 停机重开 `NodeSharedWal` | 全 3 节点多类型键及全部并发已 ack 键 0 丢失 (`MIGRATE_MISSING=0`), `DataBatch` 保持 `EntryNormal`, `InstallSlotRange` 使用 `EntrySlotControl` |
| [W] `ReadyLoop` 4 节点非成员源组清理 (`T31`) | 4 节点 2 组 `ReadyLoop` (`RF=3, witness_replicas=0`) 触发成员不重合后执行 `migrate_slots` | 目标组数据副本完整保留全部键, 非目标组成员的源组 `DataReplica` 经 `PurgeMigratedSlot` 清空旧键, 共享成员不误删 |
| [W] `ReadyLoop` 缺失 SST 补拉与同分片零阻塞 (`T31`) | `META_GROUP_ID (0)` 与 `data_group_id(1) (2)` 共享 `ReadyDriver` 分片 0; 仅在远端暂存 SST 并提交 `InstallSlotRange`, 再注入 3×50ms 失败重试的缺失 `transfer_id` | Follower 经真实 `ChannelKind::Snapshot` `FetchMigrationSst` 自动补拉安装成功; 重试期间同分片 `META_GROUP_ID` 线性读 `< 60ms` 零阻塞且失败准确回传 |

## 运行命令

```sh
cargo test --lib cluster::
```
