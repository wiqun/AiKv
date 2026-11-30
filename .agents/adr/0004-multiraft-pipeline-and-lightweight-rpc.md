---
status: Accepted
date: 2026-11-30
components: [cluster, storage, pubsub, server]
related: [0002-dual-db-and-three-cf-storage-layout, 0003-slot-prefixed-encoding-and-adaptive-string]
supersedes:
superseded_by:
reason:
---

# ADR-0004: MultiRaft 流水线并发, 轻量 TCP 二进制 RPC 与安全快照迁槽

## 1. 问题与背景

在 MultiRaft 分布式键值集群中, 吞吐衰减与尾延迟毛刺往往由以下瓶颈共同放大:
1. 若每组前置批处理强制 `in-flight = 1` 串行等待单次共识 RTT, 并在集群写路径中反复经过多套序列化格式 (如本地编码, 日志编码, Protobuf RPC 与从节点再编码), 集群写吞吐会相对单机腰斩;
2. 若每个 `DataGroup` 独立高频发送心跳且节点间引入重型 gRPC/HTTP2 栈与伪 Gossip 裸建连探测, 既放大网络噪音与依赖体积, 又容易因单节点短暂抖动误判全集群不可用;
3. 若路由信息分散在多份异步轮询缓存中, 极易出现路由视图漂移; 若 Raft 快照安装采用关闭并原地清空数据目录, 中途崩溃会导致毁库或重开后永久丢失 `CompactionFilter`; 若槽迁移按原始物理键临时算槽而未识别子键归属, 大集合子键会被遗留在源分片导致数据丢失.

## 2. 最终决策

1. **基于 `openraft v0.10.2` 的全链路批处理, 流水线与线性读**:
   - 默认集群拓扑为 `1` 个 `MetaRaft` (`group_id = 0`) + 可配 `N` 个 `DataGroup` (`group_id = 1..=N`, 默认 `16`); 关闭 `runtime-stats` feature 节省每组 `~33.5 KiB` 直方图内存, 利用 `v0.10.2` 修复的切主线性读防卡死, 初始化/跳过快照持久性与 `WriteOption::expect_last_log_id()` 能力;
   - 取消 `in-flight = 1` 串行批处理瓶颈, 并发 `WriteBatch` 提案直接进入 `OpenRaft` 原生 `rx_api` 批量消费与流式 `ApplyBatch`; 集群线性读默认走 Leader `LeaseRead` (`get_local_read_linearizer`, 租约失效自动回退 `ReadIndex`);
   - `RaftLogStorage::append` 将磁盘 `fdatasync` 卸载至专用异步写线程批量写入 `RaftLogDB` (`sync = true`), 落盘后触发 `IOFlushed` 回调, 彻底解耦共识循环与磁盘抖动;
   - 关闭单组独立心跳, 由节点级统一定时器经 `AppendBatcher` 按目标节点聚合批量心跳 RPC, 消除 MultiRaft 心跳风暴.
2. **单一事实源路由 (`RouteSnapshot`) 与通道隔离 `RpcTransport`**:
   - `MetaRaft` 维护唯一权威集群拓扑与 `16384` `Slot -> DataGroup` 映射, 变更时原子发布不可变 `ArcSwap<RouteSnapshot>`, 彻底消除多份重叠路由状态, 伪 Gossip 探测与只写不读的本地节点配置文件;
   - 节点间通信采用轻量长连接多路复用二进制帧 `RpcTransport` (直接运行于 `tokio` TCP 之上), 对应 `RaftNetworkFactory::new_heartbeat_client` / `new_snapshot_client` 将心跳, 日志复制与大快照/迁槽流通道隔离防队头阻塞, 并按 `v0.10.2` 契约实现连接保活, 卡死 RPC 检测与 `stream_append()` 排空关闭; 内部线格式与 `WriteBatch` 载荷统一编码, 将单次集群写序列化从多次降为 `1` 次, 彻底移除 `tonic`/`prost`/`protoc` 重依赖.
3. **安全 `Slot` 区间统一 SST 管线 (`full_snapshot` + `SlotMigration`)**:
   - Raft `full_snapshot` 与在线 `SlotMigration` 复用同一套 `SstFileWriter` + 目标副本 `apply()` 内统一 `ingest_external_file` 零重写管线: 基于 `DataDB` 一致 `Snapshot` 按 `[slot_id, slot_id+1)` 导出业务数据与 `RaftMetaCF`; 副本安装时在 `MetaCF` 对目标 `Slot` 区间清理旧元键 (旧 `Subkey` 交由 `SubkeyFilter` 异步回收, 后续可由 `delete_files_in_range_cf` 加速物理卸载) 再导入新数据, 全程不关闭不清空 `DataDB`, 永不丢失 `CompactionFilter`;
   - 在线 `SlotMigration` 统一由 `MetaRaft` 驱动单套状态机, 利用 `[slot_id: 2B BE]` 物理连续性同步迁移 `MetaCF` + `SubkeyCF`, 追平增量后短暂停写单 `Slot` (`CuttingOver`, 返回 `ASK`) 原子切换归属, 绝不中断全集群 `SCAN`.

## 3. 否决的备选方案

- **备选方案 A: 沿用每组 `in-flight = 1` 外部凑批器 + `tonic` gRPC**:
  - **放弃原因**: 单在途串行严重限制集群写吞吐并放大尾延迟; `tonic`/`prost`/`hyper` 引入上百个额外 crate, 宿主机 `protoc` 构建依赖及多余的 Protobuf 编解码拷贝.
- **备选方案 B: 快照安装时关闭并原地替换 `DataDB` 目录**:
  - **放弃原因**: 无法在节点级共享 `DataDB` 架构下按单组安装快照, 且原地清目录在崩溃时不可恢复并易遗漏过滤器重新挂载.
- **备选方案 C: 维持定期轮询同步的多份路由缓存与独立 TCP 伪 Gossip**:
  - **放弃原因**: 路由视图滞后且多源状态易不一致, 裸 TCP 建连探活不断制造连接噪音并易引发误判.

## 4. 影响与妥协代价

- **获得收益**: 打破集群单在途吞吐天花板并消除多轮序列化开销; `Cargo.lock` 依赖规模与编译耗时大幅下降; 快照安装与 `SlotMigration` 天然覆盖全部子键且崩溃安全.
- **妥协与限制**: 自研轻量 `RpcTransport` 需自行覆盖帧边界校验, 超时重连, 连接复用与背压控制白盒测试; `SlotMigration` 切换窗口内对迁移中单 `Slot` 的写请求会有短暂 `ASK` 重定向.
