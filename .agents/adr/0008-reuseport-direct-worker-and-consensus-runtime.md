---
status: Accepted
date: 2026-12-02
components: [common, server, cluster]
related: [0001-layered-dag-and-sync-command-engine, 0005-slot-key-concurrency-and-linearizability, 0007-standalone-hotpath-and-2c-memory-governance]
supersedes: 0007-standalone-hotpath-and-2c-memory-governance
superseded_by:
reason:
---

# ADR-0008: SO_REUSEPORT 直通 WorkerRuntime, ConsensusRuntime 隔离与 jemalloc 治理

## 1. 问题与背景

在 `2C / 2G` 容器高并发 `P=1` 压测与 `perf` 实证采样中, 原有「全局 work-stealing `tokio` + `StorageWorkerPool` 跨线程跳切」及 `glibc malloc` 暴露出三类结构性瓶颈:
1. 单次 `P=1` 读写每次额外付出 `BoxFuture` + `oneshot` + 全局 `Mutex<VecDeque>` + `2` 次跨线程唤醒开销 (`GET 1KB` 下占总 CPU 的 `77%`, `IPC` 仅 `0.31`);
2. 写锁管理器全量使用 `tokio::sync::RwLock`/`Mutex` 导致 `Arc::clone` 与异步分配开销, `StandaloneCoalescer` 在无竞争单写上仍执行 3 次条带锁;
3. `glibc` 下 `malloc/free` 在范围扫描占 `5.26%` CPU, 且默认全层 `LZ4` 与 `32 MiB` `MetaCF` 写缓冲引发 `24` 次 `MemTable` `WriteStall` (`avg 341 ms`).

## 2. 最终决策

1. **`SO_REUSEPORT` 多 `WorkerRuntime` + `ConsensusRuntime` 物理隔离**:
   - 客户端接入采用 `server.worker_threads` (`0` 自动适配 `2..=8`) 条独立 OS 线程, 每条线程以 `socket2` 绑定 `SO_REUSEPORT` 监听套接字并驱动独立单线程 `tokio` `current_thread` `WorkerRuntime`, 消除跨核任务窃取;
   - 集群模式启用独立 2 线程 `ConsensusRuntime` (`aikv-raft`) 承载 `MetaRaft`, `DataGroup` 与 `RpcTransport`, 保证共识心跳与复制永不被客户端磁盘 I/O 饿死;
   - 单机常规读写直接在 `WorkerRuntime` 原地同步调用 `CommandEngine` + `DataDB`, `LuaSandbox` 与 `KEYS`/`SCAN`/运维命令继续隔离在专用线程池 (部分修订 ADR-0001).
2. **同步无 `.await` 锁表与无竞争直通合批**:
   - `LockManager` 为单机写路径提供 `parking_lot` 同步 `KeyLock` 与 `SlotLock::try_read()` 无 `.await` 快速通道 (遇写型 `Lua` 互斥时安全回退 `.await` `SlotLock::read`, 严格保持 `SlotLock -> 升序去重 KeyLock` 全序);
   - `StandaloneCoalescer` 在 `try_lock_single_sync` 成功且分片空闲时零入队直接原地执行, 仅在热键碰撞时入队合批.
3. **`tikv-jemallocator` 与存储配置治理 (取代 ADR-0007)**:
   - 启用全 Safe Rust `tikv-jemallocator` (`_rjem_` 前缀构建) 配合 `_RJEM_MALLOC_CONF="thp:never,narenas:4,dirty_decay_ms:500,muzzy_decay_ms:0,background_thread:true"` 控制 `2C / 2G` 容器 RSS 回收并免疫宿主机 THP 膨胀;
   - 默认调整为 `L0/L1` 无压缩 + `L2+` `LZ4`, `SubkeyCF` `block_size = 16 KiB`, `max_write_buffer_number = 6`, `meta_cf_write_buffer_bytes = 64 MiB`.

## 3. 否决的备选方案

- **备选方案 A: 客户端彻底弃用 `tokio`, 改写纯 `mio` 同步事件循环**:
  - **放弃原因**: 需自研连接写缓冲背压, 定时器, `PubSubHub` 跨线程唤醒及 `ClusterBackend` 异步桥接, 工程复杂度与回归风险显著高于 `current_thread` `tokio`.
- **备选方案 B: 引入 `io_uring` (`monoio` / `compio`) Thread-per-core**:
  - **放弃原因**: Docker 默认 seccomp 常禁用 `io_uring`, 且 `!Send` 模型与 `openraft` 生态割裂.
- **备选方案 C: 保留 `StorageWorkerPool` 全量跨线程卸载, 仅优化锁与内存**:
  - **放弃原因**: 无法消除 `P=1` 每次请求固定的跨线程上下文切换与队列唤醒开销, 实测 `P=1` 天花板被压在 `1.09x`.

## 4. 影响与妥协代价

- **获得收益**: 彻底消灭 `P=1` 热路径跨线程跳切, `WriteStall` 清零且显著降低尾延迟抖动, 同时保留 `Cluster` 共识隔离与 `PubSub`/优雅停机基础设施.
- **妥协与限制**: 单机直通下若单个 `WorkerRuntime` 遇到极端冷盘点查或超大 `HGETALL`, 会短暂阻塞同线程其他连接 (依赖多 `WorkerRuntime` 分摊并发连接); 后续若实测 `tokio` `current_thread` 自身调度仍为主要瓶颈, 可再局部评估 `mio`.
