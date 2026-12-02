---
status: Accepted
date: 2026-12-02
components: [storage, server]
related: [0002-dual-db-and-three-cf-storage-layout, 0005-slot-key-concurrency-and-linearizability, 0006-lua-sandbox-isolation-and-scope-boundaries]
supersedes:
superseded_by:
reason:
---

# ADR-0007: 单机热路径单跳合批与 2C/2G 内存治理

## 1. 问题与背景

在 `2C / 2G` 容器配额与高并发稳态基准 (`-c 128`) 下, 单机热路径与内存分配面临三类突出瓶颈:

1. 常规点查, 单键写与写型 `Lua` 脚本原先需多次跨越线程队列或获取 `DataDB::snapshot()` 全局锁, 增加额外唤醒延迟与锁争用;
2. 同键高频并发写与流水线连续请求若逐条独立提交至 `StorageWorkerPool`, 会产生严重的跨线程切换与 `WriteBatch` 落盘放大;
3. 容器内 `glibc` 默认按逻辑核数创建较多 arena 容易推高虚存与 RSS, 但若盲目压低 arena 数量, 激进触发 `malloc` 回收或缩减 `WriteBufferManager` / `SubkeyCF` 缓冲配额, 又会在高并发下引发锁争用或压实风暴.

## 2. 最终决策

1. **单机热路径单跳与合批 (`StandaloneBackend`)**:
   - 对无竞争单写直通 `execute_and_commit`, 同键并发写通过写合批器合并提交;
   - 对单机网络流水线连续只读/写命令按段批量调度, 减少工作池排队开销;
   - 持 `SlotLock::write` 的写型 `Lua` 脚本直接在 `aikv-lua` 工作线程原地执行 `DataDB::apply_batch`, 跳过额外线程跳转与无竞争快照锁.
2. **2C/2G 内存与 `WriteStall` 治理**:
   - 容器运行环境变量固定 `MALLOC_ARENA_MAX=8` (不配置低阈值 `MALLOC_TRIM_THRESHOLD_`);
   - `StorageConfig` 默认配置 `write_buffer_manager_bytes = 256 MiB`, `meta_cf_write_buffer_bytes = 32 MiB`, `subkey_cf_write_buffer_bytes = 64 MiB`;
   - `L0` 写停顿阈值调优为 `20 / 36` (`slowdown / stop`), 避免高频写入过早阻塞前台.

## 3. 否决的备选方案

- **备选方案 A: 强设 `MALLOC_ARENA_MAX=2` 并开启 `MALLOC_TRIM_THRESHOLD_=131072`**:
  - **放弃原因**: 实测在 `20` 条并发工作线程下造成 `glibc` arena `futex` 激烈争用与高频 `madvise` 缺页风暴, 吞吐下跌 `18% ~ 39%`.
- **备选方案 B: 将 `write_buffer_manager_bytes` 减半至 `128 MiB` 且 `subkey_cf_write_buffer_bytes` 减半至 `32 MiB`, 或维持窄 `L0` 阈值 `12 / 20`**:
  - **放弃原因**: 实测在 `2C` 配额下引发 `12x` 墓碑压实风暴并在 `SET 1KB` 负载下频繁触发 `WriteStall`, 严重拖垮吞吐与 `P999` 尾延迟.

## 4. 影响与妥协代价

- **获得收益**: 消除单机热路径多余线程跳转与高频 `WriteStall`, 在 `2C / 2G` 配额下兼顾高吞吐, 低尾延迟与可控 `Anon` 内存占用.
- **妥协与限制**: 默认内存预算偏向稳态高并发吞吐而非极致压低空闲 RSS; 后续若调整容器配额或切换内存分配器 (如 `jemalloc`), 须重新执行对照基准验证.
