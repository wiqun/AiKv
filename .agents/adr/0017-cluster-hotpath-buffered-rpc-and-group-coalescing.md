---
status: Accepted
date: 2026-12-17
components: [cluster, server, common, storage]
related:
  - 0004-multiraft-pipeline-and-lightweight-rpc
  - 0005-slot-key-concurrency-and-linearizability
  - 0008-reuseport-direct-worker-and-consensus-runtime
  - 0012-http-metrics-and-slowlog-json-observability
  - 0016-aikv-python-benchmark-and-protocol-seam
supersedes:
superseded_by:
reason:
---

# ADR-0017: 集群热路径缓冲 RPC, 零拷贝状态机与每组多通道写合批

## 1. 问题与背景

前期基准评估对比暴露出集群模式高并发吞吐显著落后 `Kvrocks` 与单机预期的结构性瓶颈:
1. `RpcTransport` 每帧执行 `2` 次无缓冲 `read_exact` 系统调用与堆分配, 服务端按帧 `tokio::spawn` 调度任务并逐帧独立 `write_all`, 高并发下系统调用与任务切换开销成倍放大;
2. `DataGroup` 状态机每批 `apply()` 重新解码并整包拷贝 `DataBatch`, 通过带锁检查槽位归属围栏, 每次写入都序列化克隆完整成员配置 (`ClusterMembership`), 且默认通过 `spawn_blocking` 跨线程池落地非刷盘批次;
3. `RaftLogDB` 所有共识组共用同一全局缓存表写锁, `coalesce == 0` 仍加锁唤醒条件变量, 每次提交进度更新单独入队冲洗, 且 `Purge` 同步删除 SST 文件阻塞同线程其余 `16` 个共识组;
4. `ClusterWriteCoalescer` 按固定全局条带分桶导致跨 `DataGroup` 伪串行阻塞, 混合/只读流水线按运行段逐组串行执行未并发扇出跨组请求, 单条命令入口与 `Dispatcher` 携带整包参数克隆, 写型 `Lua` 仍获取完整快照, `SlowLog` 同步写 `stderr` 阻塞网络线程;
5. `AiDb` 多列族串口写入在预检查与 WAL 后重复加锁查找列族表并中间收集操作向量; 基准探测对每物理节点仅采样单个槽标签而非覆盖全部 `16` 个 `DataGroup`.

## 2. 最终决策

1. **配置与运行时弹性缩放**:
   - 新增 `ClusterConfig::{consensus_threads, raft_log_coalesce_us, raft_sync_log}` 与 `effective_raft_log_coalesce()` 方法: 共识运行时默认随可用 CPU 核数在 `2..=8` 之间伸缩, 开放微秒级日志攒批与可选异步日志开关 (`SaveVote`/`TruncateAfter`/`Purge` 控制屏障始终强制刷盘), 默认提高 `StorageConfig::table_cache_capacity` 至 `1024`, 并按 `meta_cf_write_buffer_bytes` 缩放 `RaftMetaCF` 写缓冲.
2. **缓冲批写 `RpcTransport`**:
   - 客户端读端与服务端引入可复用的连续预读帧解析器 (`FrameReader`), 客户端/服务端写端单次聚合至多 `64` 帧 (`256 KiB`) 合并为单次 `write_all`, 服务端连接内并发驱动有限在途 RPC (`1024`) 消除逐帧 `tokio::spawn`.
3. **零拷贝状态机, 无锁槽围栏与位掩码写门控**:
   - `RaftPayload::DataBatch(Bytes)` 携带零拷贝共享切片, `DataStateMachine::apply` 经 `visit_encoded_bytes` 直接切片入 `WriteBatch`, 通过原子数组实现无锁槽位归属判定 (`should_apply_slot`), 将高频 `last_applied` 与低频 `last_membership` 拆键持久化 (`data:{gid}:meta` 与 `data:{gid}:membership`), 对非强刷普通批次直接在状态机协程原地写入 `DataDB`; `SlotWriteGate` 用 `64` 位位掩码实现单条带零分配快速路径.
4. **`RaftLogDB` 锁隔离与非阻塞文件清理**:
   - 为每个共识组持独立热尾缓存句柄隔离跨组锁竞争; 非攒批模式跳过条件变量互斥唤醒; 基于原子脏标记合并高频提交位点冲洗; `Purge`/`PurgeGroupAll` 在逻辑范围删除落盘后异步派发物理 SST 文件回收至独立 `aikv-raft-gc` 线程.
5. **每组四通道合批, 跨组并发流水线与 `Dispatcher`/`SlowLog` 减负**:
   - `ClusterWriteCoalescer` 转为每 `DataGroup` 四通道队列消除跨组阻塞并减少 Follower 外的参数拷贝; 跨组混合流水线与只读线性读校验按组保序并发扇出; 带锁写型脚本直通 `DataDB` 视图; `MGET` 复用 `multi_get_pinned` 批量点查; `Dispatcher` 仅传递参数切片并共享只读 `peer_addr`; `SlowLog` 通过有界队列异步写出 `stderr`.
6. **`AiDb` 多列族内部快路径与全分片压测校准**:
   - `AiDb` 多列族单批及串口组直接复用 WAL 后刷新的活跃内存表句柄流式应用, 零二次列族查找与操作收集分配; 基准套件按 `CLUSTER SLOTS` 全部区间轮询交错探测 `16` 个路由与标签并去重节点级 `SCRIPT LOAD` 与清理.

## 3. 否决的备选方案

- **备选方案 A: 为每个 `DataGroup` 开启独立 `RaftLogDB` 实例与独立 WAL**:
  - **放弃原因**: `16` 组将产生 `17` 组 WAL 与独立 Flush/Compaction 线程风暴, 破坏节点级统一写缓冲预算并恶化磁盘随机写放大.
- **备选方案 B: 直接移除热写路径的组级合批器改为每请求直写 OpenRaft**:
  - **放弃原因**: 单键热点 (`HINCRBY`/`SET` 同槽高频撞锁) 下仍需队列合并以把同槽突发流量压缩为单条 Raft 日志并摊薄每次 `IOFlushed` 与网络往返成本.
- **备选方案 C: 在 `AiDb` 暴露专有外部 `WriteBatch` 快捷接口打破双仓隔离**:
  - **放弃原因**: 违背 `AiDb`/`AiKv` 公共契约边界, 故保持 `AiDb` 优化严格收敛在内部管线实现且零公共签名变更.

## 4. 影响与妥协代价

- **正面收益**: 系统消除跨组伪串行与频繁系统调用/堆拷贝, 为多核高并发集群流水线与热键写吞吐释放线性扩展能力, 且完全不增加跨进程或历史兼容补丁.
- **妥协与限制**: 配置中若主动关闭 `cluster.raft_sync_log`, 极端整机断电场景存在尾部已确认日志丢失窗口 (单节点故障仍由 Raft 多数派复制兜底, 控制屏障保持强刷); 异步 `SlowLog` 输出队列在极高错误风暴下满载 (`1024` 条) 后丢弃溢出文本而非阻塞工作线程.
