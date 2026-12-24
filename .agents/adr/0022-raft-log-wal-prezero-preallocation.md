---
status: Accepted
date: 2026-12-24
components: [common, wal, db, cluster]
related:
  - 0002-dual-db-and-three-cf-storage-layout
  - 0017-cluster-hotpath-buffered-rpc-and-group-coalescing
  - 0021-cluster-strong-consistency-write-path-optimization
supersedes:
superseded_by:
reason:
---

# ADR-0022: RaftLogDB WAL 预零预分配与后台备文件

## 1. 问题与背景

116 上集群强一致写路径 CPU 路径已达 `39.8k-43.4k` SET P1 (`tmpfs`), 但 ext4 下只有约 `22k`, 单次 `fdatasync` 平均约 `1.5-1.7ms`. 源码核查确认 `AiDb` 的 `WalConfig.preallocate_size` 在 `open_db` 被硬编码为 `0`, 且 `PosixWritableFile::allocate` 仅调用 `set_len`, 在 ext4 上只创建稀疏逻辑长度, 后续追加持续触发 extent 分配与元数据日志.

2026-12-24 在 116 ext4 (`/var/lib/ops-tools`) 做物理微基准 (`400` 次 `pwrite(4 KiB)+fdatasync`):
- sparse 追加扩展: avg `1.68-1.69ms`, p50 `1.66ms`;
- `fallocate(fd, 0, 0, len)` unwritten extents: avg `1.635-1.688ms`, 无收益;
- `set_len` 或 `fallocate` 后写入零填充至已写 extent: avg `0.44-0.47ms`, p50 `0.44ms`, 约 `3.6x` 改善;
- 预零初始化一次性耗时: `16MiB` 约 `41-52ms`, `32MiB` 约 `75-79ms`, `64MiB` 约 `145-156ms`.

因此仅实现 `libc::fallocate` 不能解决问题, 真正有效的是把活跃 WAL 区间转成已写 extent, 且可用 Rust 安全 API 完成; 若在每次轮转时同步预零 32-64 MiB, 会在高写入速率下造成显著 P99 停顿, 需要后台备文件.

## 2. 最终决策

1. **安全预零分配**: `PosixWritableFile::allocate(len)` 超过当前长度时先 `set_len(len)`, 再通过 `write_all_at` 以 `1 MiB` 零块覆盖新增区间并 `sync_all`; 使用 pwrite 保持文件游标不变, 不引入 `unsafe` 或平台 `fallocate` 依赖; 失败直接透传.
2. **DbOptions 与 RaftLogDB 接入**: 新增 `DbOptions::wal_preallocate_size` (默认 `0`, 校验 `<= max_wal_size`); `open_db` 将其传入 `WalConfig.preallocate_size`; `AiKv` 新增 `ClusterConfig::raft_wal_preallocate_bytes` (默认 `32 MiB`, 允许 `0` 或 `1..=64 MiB`); `RaftLogDB` 设置 `wal_preallocate_size` 并在非 0 时联动 `max_wal_size` 同值, `DataDB` 默认保持 `0` 以免影响单机路径.
3. **后台备文件消除轮转停顿**: `WALManager::open`/`rotate` 启动后台 `aidb-wal-prealloc` 线程创建 `.wal_spare_<pid>_<seq>.tmp` 并完成 `allocate`; 轮转时等待/接管就绪备文件, 通过 `fs.rename` 变为 `wal_<file_number>.log` (已打开句柄游标仍为 0), 随后异步预构造下一备文件; 旧文件仍按原语义 `truncate(written_bytes)` 并同步; `close`/`Drop` join 线程并清理临时文件, `open` 清理崩溃遗留 `.wal_spare_*.tmp`; `scan_wal_files` 天然忽略隐藏临时文件.
4. **兼容与验证**: 保持 `raft_sync_log=true` 与强屏障不变; 不改变 `RaftLogDB` 恢复格式/零尾语义; 增加预零、备文件轮转、零尾恢复与无临时残留白盒测试; 黑盒 T5 强杀/快照/迁移/优雅重启矩阵继续通过.

## 3. 否决的备选方案

- **备选方案 A: 仅通过 aidb-io 调用 `libc::fallocate(fd, 0, 0, len)`**:
  - **放弃原因**: 微基准显示 unwritten extents 对 `fdatasync` 无收益 (`1.635-1.688ms`), 首次写入仍触发 extent 转换; 且当前默认 `PosixFs` 写路径不经 aidb-io, 增加包装层复杂度却无性能收益.
- **备选方案 B: 在每次轮转时同步预零新 WAL**:
  - **放弃原因**: 32 MiB 预零约 `75-79ms`, 高频写场景会周期性造成 P99 尖刺; 改为后台预构造备文件并 `rename` 接管.
- **备选方案 C: 将预零扩大到所有 `DataDB` WAL / 单机模式**:
  - **放弃原因**: 当前目标是 RaftLogDB 强一致写路径; DataDB 集群模板已默认无本地 WAL, 单机行为保持默认不变, 避免无证据扩大影响面.
- **备选方案 D: 关闭 `raft_sync_log` 或弱化 `fdatasync` 语义换取延迟**:
  - **放弃原因**: 违反强一致持久性红线, 不采用.

## 4. 影响与妥协代价

- **正面收益**: 6 节点 RF=3 116 同会话对照 (set P1 n=240k, p16 n=400k): `wal_p0 22.29k -> wal_p32 30.90k`, `nowal_p0 22.82k -> nowal_p32 34.20k`, SET P16 `113.9k -> 159.2k` (`wal`) / `122.5k -> 177.1k` (`nowal`), SET P1 P99 `11.4ms -> 9.7ms`, 0 协议/lease 错误; `raft_log_coalesce_us` 扫频 50-300us 以 100us 接近默认 0, 200/300us P16 回落, 默认保持 0.
- **妥协与限制**: 每个 RaftLogDB 节点常驻活跃 WAL + 一个后台预零备文件 (默认各 `32 MiB`, 真实磁盘占用约 `64 MiB/节点`), 启动/首次打开增加约 `75-79ms` 预零同步耗时; `DbOptions::wal_preallocate_size` 与 `ClusterConfig::raft_wal_preallocate_bytes` 改变后需在节点重启后生效; 备份文件在崩溃后可能遗留 `.tmp`, 下次打开自动清理.
