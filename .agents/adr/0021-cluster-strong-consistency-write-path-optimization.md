---
status: Accepted
date: 2026-12-23
components: [cluster, server, storage]
related:
  - 0017-cluster-hotpath-buffered-rpc-and-group-coalescing
  - 0019-cluster-wal-free-apply-with-flush-barrier
  - 0020-sharded-hot-key-cache-with-commit-invalidation
supersedes:
superseded_by:
reason:
---

# ADR-0021: 集群强一致写路径 CPU 与日志提交优化

## 1. 问题与背景

6 节点 RF=3 集群在保持 `cluster.raft_sync_log=true` 默认强一致落盘语义时, 116 压测机 SET P1 仅有约 `18k` (旧未均衡口径 `13.2k`), 远低于同机 Kvrocks 异步复制 P1 `58.9k`; SET P16 约 `114k` 也仅接近 Kvrocks `97.5k`. 剖析显示 `aikv-raft` 共识任务约 `74%`, `aikv-raft-log` 约 `9.4%`, 工作线程约 `16.5%`, 其中网络 syscall, openraft 任务/通知, 每次日志编码与写批分配, 慢日志同步序列化以及每请求锁获取构成主要用户态开销; 116 ext4 单次 `fdatasync` 延迟约 `1.5-1.7ms` 是 P1 的物理下限之一.

约束: 不得改变 `raft_sync_log=true` 与 `SaveVote`/`TruncateAfter`/`Purge` 屏障的强刷语义, 不得以丢数/弱化持久化换取吞吐; 保留默认 `disable_data_wal=false`, 二进制 `hot_cache_bytes=0`, 默认 `io_backend=posix`, 不引入协议行为变化.

## 2. 最终决策

1. **每组 512 通道条带合批与轻量直写覆盖层**:
   - `ClusterWriteCoalescer` 由每组 4 通道扩展到 `512` 条带通道, 异键直通, 同条带撞锁合并为单条 Raft 日志 (`128` 请求/`512 KiB` 上限); `TxOverlay::new_direct_indexed` 直接追加 `StorageBatch` 并维护每列族键到最新操作下标索引, 支持批内读己写/扫描归并, 单条命令报错时通过 `truncate_to` 精确截断并重建索引, 保持错误隔离与零未提交脏读.
2. **日志写入与回调减负**:
   - `LogIoWorker` 队列未满走 `try_send`, 按命令统计预分配 `WriteBatch` 容量, 热尾缓存连续序号追加跳过冲突尾部拆分; 同一合批写中每组仅对共享完成水位 watch 的 `Notify` 回调保留最新一条, 独立 `Signal` oneshot 回调必须逐条完成, 不可丢弃合并; `GroupLogStore::save_committed` 与 RPC 请求/响应均按预期长度预分配后编码.
3. **状态机与复制网络低分配**:
   - `DataStateMachine::apply` 使用小容量写批与栈上 postcard 元信息编码, 直接构造零拷贝操作视图; `GroupNetwork::stream_append` 保持有界流水线并发 `buffered(64)`; 未提交的 follower merge/传输窗口/提交批处理等实验均回退.
4. **请求执行与慢日志开销收敛**:
   - 慢日志改为有界队列后台 JSON 输出并限速, 条目使用共享 `Arc` 与 `Bytes` 参数, 静态命令名零拷贝复用; 槽门禁与键锁在无竞争时走 `try_read`/`try_lock_owned` 快速路径; 删除重复路由/命令表查询.
5. **默认持久化语义不变**:
   - 默认 `raft_sync_log=true`, `disable_data_wal=false`, `hot_cache_bytes=0`, `io_backend=posix`; 部署模板保留 `64 MiB` 热缓存配置; 不加入临时压测开关或历史兼容补丁.

## 3. 否决的备选方案

- **备选方案 A: 组级命令合并器**:
  - **放弃原因**: 实测无稳定吞吐收益, 增加排队与尾延迟且扩大锁持有时间.
- **备选方案 B: 串行或 `spawn` 提交合批器**:
  - **放弃原因**: 引入额外任务切换与等待, P1 延迟回退, 收益不如 `LogIoWorker` 内部合批.
- **备选方案 C: follower append 合并或延迟慢 follower 复制合批**:
  - **放弃原因**: 对 P99 和多数派确认延迟不利, 基准无稳定正收益.
- **备选方案 D: 传输层 merge window 或 apply batcher**:
  - **放弃原因**: 吞吐持平或下降, 且增加提交确认链路延迟.
- **备选方案 E: 仅保留最新 `IOFlushed` 回调而不区分回调类型**:
  - **放弃原因**: 会丢弃独立 `Signal` oneshot 导致 `blocking_append`/测试调用方回调丢失; 仅 `Notify` 水位 watch 可安全合并, 已以专门白盒用例锁定.
- **备选方案 F: 关闭 `raft_sync_log` 或降低数据 WAL 持久化要求换取 P1**:
  - **放弃原因**: 违背强一致与默认持久化红线, 不采用任何丢数/延迟落盘权衡.

## 4. 影响与妥协代价

- **正面收益**: 6 节点 RF=3 强一致 SET P1 在同会话 116 压测由基线 `18.07k` 提升至 `21.77k` (旧未均衡基线 `13.2k` 的约 `1.65x`), SET P16 `113.83k` 超过 Kvrocks 异步 `97.5k`, P99 不劣化, 0 协议错误; tmpfs 下 SET P1 达 `39.8k`, 证明用户态路径具备 `30k+` 能力, 剩余主要瓶颈为 116 ext4 `fdatasync` 延迟.
- **妥协与限制**: 116 上 P1 尚未达到旧 `13.2k` 的两倍 (`26.4k`) 验收门槛, 需在多主机 SSD 环境复测确认; 候选机器当前 SSH 鉴权不可用, 故 T9 保持 `Pending`. 合批仅在撞锁/热点条带发生, 异键直通不引入额外等待; 回调合并必须持续区分 `Notify` 与 `Signal`.
