# aidb-io

`AiDb` 外置平台 I/O 适配器 crate, 提供 `DirectIoFs` 与 `IoUringFs`, 不向 `AiDb` 核心仓引入 `unsafe`, 平台依赖或异步运行时.

## 适配范围

- 仅替换 `FileSystem::open_random_access` 下的 `.sst` 只读文件句柄; WAL, Manifest, 目录锁, 重命名与写路径继续透传 `PosixFs`.
- `DirectIoFs`: 对 `.sst` 尝试 `O_DIRECT` 打开, 按 `STATX_DIOALIGN` 自动探测或使用显式配置的对齐字节数, 合并连续/重叠对齐读区间, 通过有界对齐缓冲池减少 bounce buffer 分配.
- `IoUringFs`: 在 Direct I/O 基础上通过单 ring 同步批量提交 `IORING_OP_READ`, 支持配置队列深度; `FileSystem::read_multi_at` 可跨同一适配器打开的多个 SST 文件合并提交, 并保留请求顺序与逐项错误隔离.
- 降级策略: `.sst` 打开 `O_DIRECT` 失败时逐文件降级缓冲读并计数; 对齐读返回 `EINVAL`/`EOPNOTSUPP` 时切换该文件缓冲读并计数; `io_uring_setup` 失败时退化为同步 Direct I/O/缓冲读路径并计数.

## 配置

通过 `AiDb` 公共 `FileSystem` Trait 注入 `DbOptions::fs`, 适配器参数 `IoConfig`:

- `queue_depth`: `io_uring` 队列深度与单批提交上限, 默认 `32`.
- `alignment`: `0` 表示自动探测, 否则显式指定 Direct I/O 对齐字节数.

## 观测

`IoStatsHandle::snapshot()` 返回 `IoStatsSnapshot`: 批量读调用/请求/最大跨度, `O_DIRECT` 打开成功与打开/读降级, `io_uring` 降级/批次/请求, 请求字节与对齐读字节 (用于读放大比) 以及对冲缓冲复用次数.
