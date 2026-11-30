---
status: Accepted
date: 2026-11-30
components: [storage, cluster]
related: [0001-layered-dag-and-sync-command-engine]
supersedes:
superseded_by:
reason:
---

# ADR-0002: 节点级双库隔离, 三列族布局与 CompactionFilter 异步 GC

## 1. 问题与背景

在基于 LSM-Tree 构建 MultiRaft 持久化键值服务时, 存储实例与列族规划直接决定尾延迟稳定性与回收安全性:
1. 若将 Raft 共识日志与业务状态机数据混放在同一个存储引擎实例内, 每次集群写入会产生双倍 `MemTable` 压力, 且共享同一条 `WAL` 与全局 `WriteStall` 故障域; 一旦业务大写入触发写停顿, 会直接拖垮 Raft 日志刷盘并引发心跳超时与选主抖动;
2. 若为每个 `DataGroup` 独立打开一套存储引擎实例与后台线程池, 随分片数量增长会导致线程数, 文件句柄与内存碎片成倍膨胀, 且跨组共识日志无法合并 `fdatasync`;
3. 若将顶层元键与海量集合子键混放在单一列族并通过反序列化值内容区分类型, 压实过滤器和 `SCAN` 极易把原始字节子键误判为过期顶层键造成活数据误删或孤儿永久泄漏.

## 2. 最终决策

1. **节点级物理双 `DB` 实例 (`DataDB` + `RaftLogDB`)**:
   - 单机模式仅打开 1 个 `DataDB`; 集群模式每节点打开固定 1 对 `DataDB` + `RaftLogDB`, 承载本节点全部 `MetaRaft` 与 `DataGroup` (按 `[group_id: 8B BE]` 分区), 避免后台线程数随分片数线性膨胀;
   - 启动时显式通过 `DB::open_cf_with_resources` 为 `DataDB` 注入 `BlockCache`, `TableCache` 与 `WriteBufferManager` (避免默认无块缓存陷阱); `RaftLogDB` **独占独立小配额 `WriteBufferManager` 与 `BlockCache`**, 两库仅按需共享 `TableCache`, 彻底堵死共享写缓冲引发的跨库 `WriteStall` 传导;
   - `RaftLogDB` 保持单默认列族以启用并行跳表写组, 采用强 `sync = true` 持久化并由单 `WriteThread` 自然合并跨组 `fdatasync`; 集群模式下 `DataDB` 默认 `use_wal = true, sync = false` (`disable_wal` 留作后续可选调优), 优雅停机 (`Draining`) 须显式调用 `flush_cf()` (因 `DB::drop` 不自动 Flush `MemTable`).
2. **`DataDB` 内部 3 列族 (`MetaCF` / `SubkeyCF` / `RaftMetaCF`)**:
   - `MetaCF`: 存放 `MetaKey` (键头, 过期时间与内联短值), 体积小且高命中 `BlockCache`, 兼作 `SCAN`/`KEYS` 唯一遍历视图;
   - `SubkeyCF`: 存放集合元素, 排序索引, 流条目与 `ChunkedString` 分块, 与 `MetaCF` 物理隔离压实流量;
   - `RaftMetaCF`: 存放各共识组 `last_applied_log` 与成员配置, 与业务数据通过单次跨 CF `WriteBatch` 原子提交, 保证崩溃恢复状态一致.
3. **双 `CompactionFilter` 异步回收与 `MergeOperator` 边界**:
   - `MetaCF` 挂载 `MetaFilter` 丢弃已过期元键; `SubkeyCF` 挂载 `SubkeyFilter`, 通过上游 `CompactionPointReader::get_cf(cf_id, user_key)` 无锁跨 CF 点查 `MetaCF` (使用线程局部缓存复用同键连续子键的元数据查询, 过期判定保留 `5` 分钟宽限期防止与并发 `EXPIRE` 续期竞态), 绝不对 `SubkeyCF` 写入范围墓碑;
   - `CompactionRemovalListener` 仅作非关键路径近似观测钩子, 严禁作为数据正确性或精确 `DBSIZE` 依赖; 高频计数命令 (`INCR`/`HINCRBY`/`ZINCRBY`) 因协议要求同步返回新值或维护二级索引, 采用锁内同步读改写而非盲写 `MergeOperator`.

## 3. 否决的备选方案

- **备选方案 A: Raft 日志与业务数据共用单个 `DB` 实例**:
  - **放弃原因**: 共享 `WAL` 与全局 `WriteStall`, 业务写入突发会直接冻结共识日志提交并制造百毫秒至秒级尾延迟毛刺.
- **备选方案 B: 每个 `DataGroup` 独立目录与独立 `DB` 实例**:
  - **放弃原因**: 后台 Flush/Compaction 线程与内存缓冲随组数成倍放大, 且无法自然聚合跨组 `fdatasync`; 安装快照时关闭重开目录还会引入毁库与丢失过滤器风险.
- **备选方案 C: `DataDB` 采用单默认列族 + 1 字节前缀分区**:
  - **放弃原因**: 小体量热元数据与海量冷子键混在同一 SST 层级中互相触发压实放大, 难以对 `MetaCF` 单独控制缓存与按 `Slot` 快速清理.

## 4. 影响与妥协代价

- **获得收益**: 彻底隔离共识日志与业务存储的写停顿与刷盘策略; 后台线程数恒定 O(1); `MetaCF` / `SubkeyCF` 物理分离根除子键误删与 `SCAN` 泄漏; 单次 `WriteBatch` 跨 CF 原子更新状态机与位点.
- **妥协与限制**: `DataDB` 使用多列族时当前上游 `AiDb` 写路径采用串行多 CF 写组, 需依靠批量 Apply 与独立 `RaftLogDB` 保持高吞吐; `SubkeyFilter` 与 `RaftLogDB` 刷盘依赖上游 P0 补齐 `CompactionPointReader::get_cf` 与 `DB::sync_wal`, 冷孤儿回收仍需配套 `periodic_compaction_secs`.
