# 在线 `SlotMigration` 契约规约

本规约定义 `MetaRaft` 驱动的在线 `SlotMigration` 状态机, 零重写 SST 迁移管线, 写门控排空与共享 `DataDB` 归属版本围栏契约.

## 1. 状态机与分块迁移流程

```mermaid
flowchart LR
    S["Stable (源组)"] -->|"MetaRaft 提交"| M["Migrating (每批 <= 64 槽)"]
    M -->|"MetaRaft 提交"| C["CuttingOver (源端拒写返 ASK)"]
    C -->|"写门控排空 + 线性读"| E["导出外部 SST"]
    E -->|"目标 DataGroup 共识"| I["InstallSlotRange 零重写导入"]
    I -->|"MetaRaft 提交"| Done["Stable (目标组)"]
    E -.->|"失败回退"| S
```

- **单活迁移与分块粒度**: 同一时刻仅允许执行一个 `SlotMigration` 任务, 并发发起返回 `TRYAGAIN`; 按每批最多 `64` 个连续 `Slot` 切分迁移区间 `[slot_start, slot_end)`.
- **四阶段原子状态转移**:
  1. **准备 (`Migrating`)**: 通过 `MetaRaft` 原子提交 `SetSlotRangeState`, 将目标区间标记为 `SlotState::Migrating`, 并等待路由版本同步;
  2. **切主门控 (`CuttingOver`)**: 提交 `SetSlotRangeState` 将区间切为 `SlotState::CuttingOver`, 源端拒绝新写请求并返回 `ASK` (目标端 `ASKING` 期间若仍未见新归属则防自环返回 `TRYAGAIN`);
  3. **导出与安装**: 源端 Leader 校验线性一致读并排空在途写提案后, 复用 `export_slot_ranges_staged` 导出 `MetaCF` 与 `SubkeyCF` 外部 SST 至暂存区并计算 CRC32C, 经 `SnapshotTransfer` 流式推送至目标组**非 `Witness` 数据副本**成员暂存区; 目标端 `DataGroup` 通过共识复制轻量 `StagedMigrationManifest` 并在各数据副本复用共享 `slot_apply` 调用 `install_slot_range_from_ssts` 零重写导入 (`Witness` 成员仅推进位点; 缺失暂存文件的落后数据 Follower 经 `FetchMigrationSst` 补拉后安装, 目标 Leader 随后主动触发快照推进水位). 在 `ReadyLoop` 下 `DataBatch` 继续零拷贝走 `EntryNormal`, `InstallSlotRange` / `PurgeMigratedSlot` 编码为 `WalRecordKind::EntrySlotControl = 8`, 通过组级 `heavy_op_inflight` + `pending_apply_queue` 异步卸载至阻塞线程池执行且完成后回投 `HeavyApplyDone`, 不阻塞同分片 `MetaRaft` 与其余 `DataGroup`;
  4. **原子提交与清理 (`Stable`)**: 通过 `MetaRaft` 提交 `CommitSlotRangeOwner` 将区间归属切换至目标 `DataGroup` 并恢复 `SlotState::Stable`; 若导出或安装失败, 自动回退区间状态为 `SlotState::Stable`.

## 2. 零丢写与共享 `DataDB` 安全不变量

- **槽区间写门控排空**: 客户端写提案在进入 `DataGroup` 共识前基于 `64` 位条带位掩码对对应 `Slot` 获取分条带读锁 (单条带零堆分配直通) 并复核 `RouteSnapshot` 状态; 源端导出前按升序位掩码获取区间写锁排空全部在途写提案, 随后再执行一次线性一致读确认已提交日志全部落盘.
- **归属版本围栏**: 节点级共享 `DataDB` 场景下, 各 `DataGroup` 状态机共享同一 `MetaCF` 与 `SubkeyCF`; 归属版本围栏维护版本表与每槽原子归属组数组, 在状态机应用热路径无锁跳过延迟旧源组日志中已迁走 `Slot` 的过期 `MetaCF`/`SubkeyCF` 写入, 并拦截乱序旧版本 SST 安装.
- **安全迁后清理**: 源端仅在**非目标 `DataGroup` 成员**的节点上范围删除已迁走 `Slot` 的旧 `MetaCF` 键 (旧 `Subkey` 交由 `SubkeyFilter` 异步回收); 若本节点同时属于目标 `DataGroup` 成员, 则安全跳过清理以保护共享 `DataDB` 内的已迁入数据.

对应组件白盒测试见 [slot-migration-test.md](./slot-migration-test.md).
