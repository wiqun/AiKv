# 专业术语

本文件定义 `AiKv` 核心领域概念与统一语言. 所有文档, 代码命名, 注释与对话必须严格使用以下术语, 严禁自行发明同义词. 上游存储引擎术语沿用上游 `AiDb` `GLOSSARY.md` (本地联调路径 `../aidb/GLOSSARY.md`) 定义 (`ColumnFamily`, `WriteBatch`, `Snapshot`, `SuperVersion`, `BlockCache`, `WriteBufferManager`, `WriteStall`, `CompactionFilter`, `Checkpoint`, `ExternalSst`).

> **边界约束**: 仅写「是什么」及契约边界, 严禁写入内部数据结构, 锁顺序或算法实现细节 (实现细节归 `src/<component>/specs/`).

## 核心概念

| 术语 / 代码标识 | 中文名称 | 严格定义与边界约束 | 禁用同义词 |
| :--- | :--- | :--- | :--- |
| `Slot` | 路由槽位 | 覆盖 `0..16384` 的逻辑分片路由单元, 决定数据归属与同槽多键原子操作边界 | `Shard`, `Bucket` |
| `HashTag` | 分片标签 | 业务键名中首个非空 `{...}` 子串, 用于显式控制多个业务键映射到同一 `Slot` | `ShardTag`, `RouteTag` |
| `DataDB` | 业务数据实例 | 承载业务键值, 集合子键与状态机提交位点的节点级独立 `AiDb` 实例 | `KvDb`, `MainDb` |
| `NodeSharedWal` | 节点级共享单 WAL | 集群模式下节点内全部共识组共享的单条顺序预零分段 WAL 文件, 与 `DataDB` 物理隔离 | `FlatLog`, `PerGroupWal` |
| `ReadyDriver` | 同步批驱动器 | 按分片固定 OS 线程同步批量驱动全部 `RaftCore` 状态机实例的共识执行引擎 | `RaftTaskPool`, `GroupLoop` |
| `Witness` | 轻仲裁副本 | `DataGroup` 中仅参与投票与日志确认, 不落业务列族数据, 不承接客户端读写的轻仲裁副本角色 | `Arbiter`, `VoterOnly` |
| `MetaCF` | 元数据列族 | `DataDB` 内存储键头信息, 过期时间与内联短值的 `ColumnFamily`, 兼作顶层键遍历视图 | `HeaderCf`, `PrimaryCf` |
| `SubkeyCF` | 子键列族 | `DataDB` 内存储集合元素, 二级排序索引, 流条目与大字符串分块的 `ColumnFamily` | `ElementCf`, `ChildCf` |
| `RaftMetaCF` | 状态机元数据列族 | `DataDB` 内与业务数据同批原子提交共识应用位点与成员配置的 `ColumnFamily` | `SmMetaCf`, `ApplyMetaCf` |
| `MetaKey` | 元数据键 | `MetaCF` 中以 `Slot` 前置编码的逻辑主物理键 | `HeaderKey`, `TopKey` |
| `Subkey` | 集合子键 | `SubkeyCF` 中绑定 `Slot`, 逻辑键名与 `CollectionVersion` 的元素级物理键 | `FieldKey`, `MemberKey` |
| `CollectionVersion` | 集合版本代号 | 单调不重复的逻辑代号, 用于在 O(1) 删除与重建时逻辑隔离旧 `Subkey` | `KeyEpoch`, `GenId` |
| `InlineString` | 内联字符串 | 未超过内联阈值, 随 `MetaKey` 同步存放的单值字符串形态 | `ShortString`, `SmallValue` |
| `ChunkedString` | 分块字符串 | 超过阈值或触发大偏移稀疏写入时拆分为定长稀疏分块按需读写的字符串形态 | `BlobString`, `PagedString` |
| `SegmentCache` | 脏段缓存 | 单次命令执行期内按需加载并追踪已修改分块的局部工作集 | `ChunkBuffer`, `PageCache` |
| `HotKeyCache` | 语义热键缓存 | 位于业务存储底座实时点查路径的有界分片缓存, 采用二次命中准入与频率比较淘汰, 按提交后失效与原子代际防回填保持与本地已应用状态一致 | `RowCache`, `KeyCache` |
| `DurableApplyBarrier` | 持久化应用屏障 | 集群关闭 `DataDB` 本地 WAL 时的节点级后台持久化协调器, 合并日志裁剪请求异步完成业务列族刷盘与 `RaftMetaCF` 水位持久化后再回收日志, 不阻塞 RaftCore | `FlushBarrier`, `ApplyCheckpoint` |
| `StoreView` | 同步只读存储视图 | 向命令层提供同步点查与有序区间遍历的统一只读存储契约 | `StorageAdapter`, `ScriptIo` |
| `TxOverlay` | 内存写覆盖层 | 在单次命令, 脚本或原子事务提交前暂存未落盘读写变更的内存视图, 失败可直接丢弃回滚 | `WriteOverlay`, `InFlightBuffer` |
| `CommandEngine` | 同步命令引擎 | 统一承接普通命令, 脚本回调与原子批的唯一同步命令执行契约 | `ScriptExecutor`, `CommandAdapter` |
| `ExecutionBackend` | 异步提交后端 | 将 `CommandEngine` 产出的 `WriteBatch` 统一交付单机落盘或集群共识提交的后端契约 | `ClusterAdapter`, `StorageBackend` |
| `MetaRaft` | 元数据共识组 | 集群全局唯一共识组, 维护节点成员, 槽位映射与迁移状态机的权威事实源 | `ControlRaft`, `TopoRaft` |
| `DataGroup` | 数据分片共识组 | 承载一组 `Slot` 持久化读写与多副本复制的 MultiRaft 共识实例 | `RaftShard`, `DataShard` |
| `RouteSnapshot` | 只读路由快照 | 由 `MetaRaft` 原子发布的不可变全局槽路由与节点拓扑视图 | `SlotMap`, `RouteTable` |
| `RpcTransport` | 节点间传输层 | 承载 MultiRaft 共识消息, 快照流, 槽迁移数据与集群广播的复用二进制通信契约 | `RaftGrpc`, `ClusterRpc` |
| `SlotLock` | 槽级读写锁 | 按 `Slot` 隔离常规显式多键写与派生键脚本写的并发控制单元 | `ShardLock`, `SlotMutex` |
| `KeyLock` | 键分桶写锁 | 按确定顺序保护显式目标键并发读改写的细粒度写锁单元 | `RowLock`, `RecordLock` |
| `LuaSandbox` | 脚本隔离沙箱 | 屏蔽危险全局能力并为单次脚本调用提供独立执行环境的 `Lua 5.1` 沙箱边界 | `ScriptVmPool`, `LuaContext` |
| `PubSubHub` | 内存订阅枢纽 | 承接非持久化频道订阅与消息实时分发的纯内存路由中心 | `ChannelBroker`, `EventBus` |
| `SlotMigration` | 在线槽迁移任务 | 在两个 `DataGroup` 间按 `Slot` 区间复制数据并原子切换路由归属的协同流程 | `ReshardJob`, `MoveSlot` |
| `WorkerRuntime` | 客户端直通运行时 | 独占 `SO_REUSEPORT` 监听与单线程异步事件循环并原地直通执行常规读写命令的工作线程运行时 | `ClientLoop`, `IoReactor` |
| `ConsensusRuntime` | 共识隔离运行时 | 专职承载 `MetaRaft`, `DataGroup` 与 `RpcTransport` 的独立异步运行时, 与客户端网络流量物理隔离 | `RaftPool`, `ClusterLoop` |
| `SnapshotTransfer` | 流式快照传输 | 在隔离快照通道上以定长分块与逐块校验传输大体积状态镜像的节点间传输契约 | `SnapStream`, `FileSync` |
| `StagedSnapshot` | 暂存快照句柄 | 指向本地磁盘一致性快照目录并随生命周期自动回收临时文件的只读镜像句柄 | `TempSnap`, `SnapFile` |
| `GroupRegistry` | 共识组注册表 | 节点内动态维护 `MetaRaft` 与 `DataGroup` 运行实例, 负责按需挂载与离组本地存储清理的统一注册表 | `RaftRegistry`, `GroupMap` |
| `MembershipChange` | 成员变更任务 | `MetaRaft` 记录的单个 `DataGroup` 副本增删状态机, 用于约束三阶段安全换副本流程并与 `SlotMigration` 互斥 | `ReplicaMove`, `MemberJob` |
| `MembershipReconciler` | 成员调谐器 | 依据 `RouteSnapshot` 周期驱动本地 `DataGroup` 启停并推进 `MembershipChange` 三阶段收敛的后台调谐组件 | `TopoReconciler`, `ReplicaController` |

## 核心状态与生命周期

### Server 运行生命周期

| 状态标识 | 契约含义与状态转移边界 |
| :--- | :--- |
| `Initializing` | 初始态; 解析配置, 校验参数并完成存储与网络资源装配后进入 `Recovering` |
| `Recovering` | 打开 `DataDB` (集群模式同步打开 `NodeSharedWal`), 重放本地状态与共识元信息; 完成后进入 `Running`, 损坏则报错退出 |
| `Running` | 监听客户端协议连接并正常路由读写与集群协同; 收到关停信号转入 `Draining` |
| `Draining` | 停止接收新连接, 等待在途提交排空并刷新状态后进入 `Closed` |
| `Closed` | 释放网络监听句柄, 工作线程与全部 `AiDb` 实例锁的终态 |

### Slot 归属与迁移生命周期

| 状态标识 | 契约含义与状态转移边界 |
| :--- | :--- |
| `Stable` | 正常归属单一 `DataGroup`, 正常响应本槽读写与跨槽校验; 发起 `SlotMigration` 时源端进入 `Migrating`, 目标端进入 `Importing` |
| `Migrating` | 源 `DataGroup` 仍在对外服务并同步复制存量与增量数据至目标端; 追平后进入 `CuttingOver`, 中止则回退 `Stable` |
| `Importing` | 目标 `DataGroup` 接收迁入数据并仅接受显式 `ASKING` 标记的定向请求; 切主完成后进入 `Stable`, 中止则清理回退 `Stable` |
| `CuttingOver` | 源 `DataGroup` 短暂停写本 `Slot` (返回 `ASK`), 待 `MetaRaft` 提交新归属后双端同步切回 `Stable` |

### DataGroup 副本生命周期

| 状态标识 | 契约含义与状态转移边界 |
| :--- | :--- |
| `Initializing` | 创建共识实例并加载 `NodeSharedWal` 与 `RaftMetaCF` 持久化位点, 就绪后进入 `Follower` |
| `Follower` | 接收 Leader 日志复制与心跳; 选举超时转入 `Candidate`, 日志落后过多转入 `Snapshotting` |
| `Candidate` | 发起新一轮任期投票; 赢得多数派转入 `Leader`, 发现更高任期回退 `Follower` |
| `Leader` | 唯一可承接本组 `Slot` 写入提案与线性一致读的权威角色; 任期落后或失联降级为 `Follower` |
| `Snapshotting` | 正在按所属 `Slot` 区间安装来自 Leader 的一致数据镜像; 完成后更新 `RaftMetaCF` 并恢复 `Follower` |
| `Stopped` | 停止心跳与提案承接并退出共识循环的终态 |
