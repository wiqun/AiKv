---
status: Superseded
date: 2026-12-01
components: [blackbox]
related: []
supersedes:
superseded_by: 0002-unified-target-seam-and-observable-resilience
reason:
---

# ADR-0001: 协议解耦黑盒测试分层与独占进程隔离策略

## 1. 问题与背景

`AiKv` 作为兼容 `RESP2`/`RESP3` 与 Redis Cluster 协议的分布式键值服务, 若黑盒测试直接引用内部 `src/` crate 或在共享测试实例上执行 `FLUSHALL`, `SHUTDOWN`, `SIGKILL` 与高强度压测, 会导致重构期测试耦合失效或污染共享环境数据. 因此必须明确常规在线测试与破坏性/压测套件的物理隔离边界.

## 2. 最终决策

1. **纯外部协议黑盒解耦**:
   - `.agents/tests/` 仅通过 `RESP2`/`RESP3` 网络客户端 (`redis-py` / `redis-benchmark`), `TOML` 配置文件与外部二进制可执行文件交互, 严禁依赖任何内部 `src/` 符号或内部磁盘格式.
2. **三层递进与两类隔离模式**:
   - **第 1 级 (`functional/`, 含 `core/` 与 `business/`)**: 在线安全执行; 通过 `BLACKBOX_*` 环境变量连接已就绪单机或集群实例, 依托 `IsolationPrefix` 与 `SCAN` + `DEL` 清理残留, 严禁调用 `FLUSHALL`/`FLUSHDB`.
   - **第 2 级 (`resilience/`) 与第 3 级 (`benchmark/`)**: 通过 `ManagedCluster` 在独占 `tempfile.TemporaryDirectory` 与动态空闲端口上拉起外部 `aikv` 进程, 用例结束后自动停止进程, 核查节点日志并清理临时目录.

## 3. 否决的备选方案

- **备选方案 A: 所有黑盒均要求外部手动预先拉起并强杀集群**:
  - **放弃原因**: 无法自动化执行 `FLUSHDB`, `SHUTDOWN`, `SIGKILL` 故障注入与重启恢复验证.
- **备选方案 B: 直接在 Rust `src/` 单元测试中替代外部黑盒**:
  - **放弃原因**: 会将外部协议契约与内部数据结构绑定, 失去从零重构时的独立等价性标尺价值.

## 4. 影响与妥协代价

- **获得收益**: `functional/` 可随时对共享或预热环境安全执行; `resilience/` 与 `benchmark/` 一键自包含可重复验证且零端口/目录冲突.
- **妥协与限制**: 运行 `resilience/` 与 `benchmark/` 前需先编译 `aikv` 二进制 (`cargo build --release` 或通过 `BLACKBOX_BIN` 指定).
