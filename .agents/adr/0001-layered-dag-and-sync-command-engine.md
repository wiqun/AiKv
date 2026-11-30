---
status: Accepted
date: 2026-11-30
components: [common, protocol, codec, pubsub, storage, engine, script, cluster, server]
related: []
supersedes:
superseded_by:
reason:
---

# ADR-0001: 9 组件单向无环 DAG 与单一同步 CommandEngine 架构

## 1. 问题与背景

在基于嵌入式同步 LSM-Tree 引擎构建 Redis 兼容服务端与集群时, 常见的朴素分层做法容易陷入三类结构性退化:
1. 若命令处理层直接编写为异步 `async` 状态机, 而嵌入式 `Lua 5.1` 的 `redis.call` 回调接口是纯同步的, 工程上往往被迫为脚本引擎完整复写第二套同步命令实现, 引发双倍代码维护与长期语义分叉;
2. 若在单机与集群间叠加多层异步存储适配器并在事务批 (`ATOM.EXEC`) 中靠全量导出再覆盖恢复来模拟回滚, 既会引入无谓的序列化与拷贝, 也会因回滚丢失 TTL 或覆盖并发写而破坏原子性;
3. 若协议分帧与阻塞磁盘 I/O 共用同一运行时模型, 粘包分片易退化为二次方内存拷贝, 同步读盘也会直接卡死异步网络事件循环.

因此需要在顶层锁定严格单向无环的组件拓扑与「同步计算 + 异步提交」的统一执行边界.

## 2. 最终决策

1. **9 组件四层单向无环 DAG**:
   - 基础层 `common`: 错误, 配置, `Slot`/`HashTag`, 命令元数据表, 原子指标与编译期开关;
   - 原子层 `protocol`, `codec`, `pubsub`, `storage`: `protocol` 采用增量游标推进 `BytesMut` 消除粘包二次方拷贝; `codec` 统一键值编解码; `pubsub` 承接内存广播; `storage` 封装 `AiDb` 接入与 `StoreView`/`TxOverlay`;
   - 协同层 `engine`, `script`, `cluster`: `engine` 承载唯一同步 `CommandEngine`, `script` 复用 `engine` 执行 `redis.call`, `cluster` 承载 MultiRaft 与节点间通信;
   - 编排层 `server`: 负责 `tokio` TCP 接入, 并发锁调度, 工作线程池派发与单机/集群 `ExecutionBackend`.
2. **单一同步 `CommandEngine` + `TxOverlay` 三入口复用**:
   - 全部数据命令 (`String`/`Bitmap`, `Hash`, `Set`, `ZSet`, `List`, `Streams`, `JSON.*`, `Key`, `ATOM.EXEC`) 仅实现为唯一一套纯同步函数, 仅依赖 `StoreView` + 内存 `TxOverlay` 产出 `(RespValue, WriteBatch)`;
   - 普通命令, `Lua 5.1` 回调与 `ATOM.EXEC` 100% 复用这套同步实现; `ATOM.EXEC` 任一条件失败直接丢弃内存 `TxOverlay` 实现零开销真原子回滚;
   - 所有同步命令计算与脚本执行均在专用阻塞/脚本线程池运行, 仅由统一异步 `ExecutionBackend` 将 `WriteBatch` 提交至单机 `DataDB` 或集群对应 `DataGroup`.

## 3. 否决的备选方案

- **备选方案 A: 命令层保持 `async`, 为 Lua 单独维护同步命令复写层**:
  - **放弃原因**: 命令代码量翻倍且难以保持边界语义一致, 每次新增命令或修复缺陷都必须双端同步改动.
- **备选方案 B: 在 `tokio` worker 内使用 `block_in_place` 直接执行同步存储与脚本**:
  - **放弃原因**: 在高并发冷读, 大范围扫描或耗时脚本下容易耗尽或抖动异步网络工作线程, 破坏网络层尾延迟稳定性.
- **备选方案 C: 通过全量 `DUMP`/`RESTORE` 快照补偿实现 `ATOM.EXEC` 回滚**:
  - **放弃原因**: 写前导出大对象开销极高, 失败回滚会丢失原 TTL 并存在无锁覆盖并发写的正确性漏洞.

## 4. 影响与妥协代价

- **获得收益**: 彻底消灭单机/集群/脚本三套命令分叉; `ATOM.EXEC` 天然具备零拷贝原子回滚能力; 组件依赖单向清晰, 支持自底向上分阶段独立装配与白盒测试.
- **妥协与限制**: 单机热路径读写需经过一次网络线程到工作线程的轻量派发, 需在 `server` 侧对通道批处理与线程亲和性做合理调优以控制微秒级切换开销.
