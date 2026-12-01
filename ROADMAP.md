# 重构装配顺序

从零构建或重构 `AiKv` 时, 保持 `.agents/adr/` 与 `.agents/tests/` 不变, 先确认上游 `AiDb` 必备修补前置条件 (本地可通过 `../aidb` 联调演进后锁定 Git `rev`), 再沿以下 `9` 组件无环 DAG 分 `4` 个独立可验收阶段自底向上装配与验证, 严禁跳步或遗留未实现的半成品.

## 0. 上游前置条件 (`AiDb` / 本地联调 `../aidb`)

- **P0 前置必做 (编写 `src/storage/` 前同批落地)**:
  1. 修复 `CompactionRemovalListener` 回调对长度 `>= 8` 字节 `UserKey` 的二次截断缺陷;
  2. 修复单次 `Subcompaction` 切分多 `SSTable` 时 `RangeTombstone` 全部落入最后一个文件导致 `L1+` 键范围重叠的隐患;
  3. 补齐 `CompactionPointReader::get_cf(&self, cf_id: u32, user_key: &[u8])` (支撑 `SubkeyFilter` 跨 CF 无锁点查 `MetaCF`);
  4. 补齐 `WriteOptions { sync: true }` 同步刷盘与 `DB::sync_wal(&self) -> Result<()>` (支撑 `RaftLogDB` 异步 `IOFlushed` 攒批刷盘).
- **P1 后续按需 (Phase 3 / 4 前落地)**:
  1. `DB::cf_level_stats` 与 `DB::approximate_size_cf` (支撑 `INFO` 运维指标与按 `Slot` 体积均衡);
  2. `DB::delete_files_in_range_cf` (支撑 `SlotMigration` 与快照后零墓碑物理卸载整文件 SST).

## 1. 组件装配拓扑与分阶段门禁

```mermaid
flowchart TD
    S1["1. common"] --> S2["2. protocol / codec / pubsub"]
    S2 --> S3["3. storage"]
    S3 --> S4["4. engine"]
    S4 --> S5["5. script"]
    S5 --> S6["6. server (单机闭环)"]
    S6 --> S7["7. cluster (MultiRaft)"]
    S7 --> S8["8. server (集群闭环)"]
    S8 --> S9["9. SlotMigration 与总验收"]

    classDef base fill:#f1f3f5,stroke:#868e96,color:#343a40
    classDef atomic fill:#d0ebff,stroke:#1c7ed6,color:#0b3d70
    classDef coord fill:#ffe8cc,stroke:#f76707,color:#7c2d00
    classDef orch fill:#e5dbff,stroke:#7950f2,color:#3b1f82
    classDef verify fill:#d3f9d8,stroke:#2b8a3e,color:#1b4332

    class S1 base
    class S2,S3 atomic
    class S4,S5,S7 coord
    class S6,S8 orch
    class S9 verify
```

> 图例: 灰 = 基础层 | 蓝 = 原子层 | 橙 = 协同层 | 紫 = 编排层 | 绿 = 迁槽与黑盒总验收

### Phase 1: 基础与存储底座 (`common` -> `protocol`/`codec`/`pubsub` -> `storage`)

1. **Step 1 (`common`)**: 加载 `src/common/README.md` 与 `specs/`, 验收 `cargo test common::` 与 `cargo clippy --all-targets --all-features -- -D warnings` 100% 通过.
2. **Step 2 (`protocol`, `codec`, `pubsub` 并行)**: 分别加载各自 `README.md`, `specs/` 与 `src/common/README.md`, 验收各自组件白盒测试 100% 通过 (重点验证 `protocol` 分片无 `$O(N^2)$` 拷贝与 `codec` 二进制安全边界).
3. **Step 3 (`storage`)**: 加载 `src/storage/README.md`, `specs/` 与 `common`/`codec` 的 `README.md`, 验收 `cargo test storage::` 100% 通过 (重点验证显式 `BlockCache` 注入, 三 CF 原子 `WriteBatch`, `TxOverlay`, `SegmentCache` 与 `CompactionFilter` 过期宽限期回收).

### Phase 2: 单机完整闭环 (`engine` -> `script` -> `server` 单机后端)

4. **Step 4 (`engine`)**: 加载 `src/engine/README.md`, `specs/` 与下游 `README.md`, 验收 `cargo test engine::` 100% 通过 (覆盖 `String`/`Bitmap` MSB 与编译期 LSB, `Hash`, `Set`, `ZSet`, `List`, `Streams`, `JSON.*`, `ATOM.EXEC` 零拷贝回滚与 TTL 保留).
5. **Step 5 (`script`)**: 加载 `src/script/README.md`, `specs/` 与 `common`/`storage`/`engine` 的 `README.md`, 验收 `cargo test script::` 100% 通过 (覆盖独立线程 VM 沙箱, `cjson` UTF-8 与数字键保对象, `bit`, `TIME` 只读与 `EVALSHA` LRU).
6. **Step 6 (`server` 单机交付与黑盒门禁)**: 加载 `src/server/README.md`, `specs/` 与下游 `README.md`; 验收 `cargo test server::` 全绿且对单机实例跑通 [.agents/tests/functional/](./.agents/tests/functional/README.md) 全部 `37` 条业务剧本 (集群专属用例除外) 与 `6` 条核心契约.

### Phase 3: MultiRaft 静态分片集群闭环 (`cluster` -> `server` 集群后端)

7. **Step 7 (`cluster` 共识与传输)**: 加载 `src/cluster/README.md`, `specs/` 与 `common`/`codec`/`storage`/`pubsub` 的 `README.md`, 验收 `cargo test cluster::` 100% 通过 (覆盖 `MetaRaft`, `DataGroup`, `RaftLogDB` 异步刷盘, `AppendBatcher` 心跳合批, `RpcTransport`, `RouteSnapshot`, 安全 `Snapshot` 安装与集群 `Pub/Sub` 广播).
8. **Step 8 (`server` 集群交付与黑盒门禁)**: 接入集群 `ExecutionBackend` 与 `CLUSTER *` 协议命令; 对多节点集群跑通 [.agents/tests/functional/](./.agents/tests/functional/README.md) 全量功能黑盒 (含全部 `37` 条业务剧本), [.agents/tests/resilience/](./.agents/tests/resilience/README.md) 主从强杀/恢复用例以及 [.agents/tests/benchmark/](./.agents/tests/benchmark/README.md) 单机 vs 集群基准对比.

### Phase 4: 在线动态 `SlotMigration` 与终验

9. **Step 9 (`SlotMigration` 与全量总验收)**: 补齐 `MetaRaft` 驱动的 Slot-Range 在线迁移 (`Migrating` / `Importing` / `CuttingOver`), 跑通 [.agents/tests/README.md](./.agents/tests/README.md) 全部三级黑盒递进验收 (`functional/` -> `resilience/` -> `benchmark/`).

## 2. 重构更优判定标准

重构全部装配完成后, 对照旧版基线 (`reference/aikv-origin/src/` `53,235` 行 + `reference/aidb-origin/src/cluster/` `16,779` 行, 详见 `issues/reports/BeelinkWsl-1130-00.md`) 完成以下四维综合评估:

| 评估维度 | 验收标准与对比项 | 重构前基线 | 重构后目标 |
| :--- | :--- | :--- | :--- |
| **1. 重构目的达成度** | 彻底消除跨仓倒挂, 双套适配层, `13,635` 行 Lua 复写, 全局锁与 `12` 项 P0 缺陷 | 存储引擎内嵌 `16,779` 行集群代码; `in-flight = 1` + 共享 DB 写放大 + `6` 份路由源 + `12` 项 P0 缺陷 | `9` 组件严格无环 DAG; 单一同步 `CommandEngine` 复用三入口; 节点级双库隔离 + 3 CF; `12` 项 P0 缺陷清零 |
| **2. 功能与容错等价性** | `.agents/tests/functional/` (`core/` + `37` 条 `business/`) 与 `.agents/tests/resilience/` 全通过 | 缺失 `Streams` / `Pub/Sub`; 大 List 集群损坏; `SETRANGE`/`BITFIELD` 丢 TTL; 快照安装丢过滤器与毁库风险 | 单机与集群 `functional/` 与 `resilience/` 通过率均 `100%`; 大集合 `DEL`/重建, 快照安装与迁槽零丢数零串槽 |
| **3. 服务性能与尾延迟** | 同硬件运行 `.agents/tests/benchmark/` 对比单机与集群吞吐及 P99 / P999 | 集群写衰减 `0.53x~0.79x`; `ZADD` 集群 P999 `1,261.57 ms`, `ZREM` `156.67 ms`; 集群 6 节点内存峰值 `11.3~12.2 GB` | 集群/单机写比显著提升 (`>= 0.85x` 目标); 消除 `ZADD`/`ZREM` 百毫秒~秒级尾延迟毛刺; `1.5 MiB` 局部读写零整块拷贝 |
| **4. 架构与代码精简度** | 组件边界清晰度, 非测试代码零 `unwrap`/`expect`/`panic`, 单文件 `<= 800` 行与依赖瘦身 | 合计 `70,014` 行 (`aikv` `53,235` + `aidb` cluster `16,779`); `Cargo.lock` `362` crate; `5` 套序列化 | 核心非测试代码控制在旧版 `50%` 以内 (`<= 30,000` 行); 砍掉 `tonic`/`prost`/`opentelemetry` 默认重依赖; 统一二进制帧 |
