---
status: Accepted
date: 2026-12-01
components: [blackbox]
related: []
supersedes: 0013-protocol-blackbox-and-isolation
superseded_by:
reason:
---

# ADR-0002: 统一黑盒目标接缝, 单层功能套件与纯外部可观测容错

## 1. 问题与背景

随着黑盒套件同时覆盖在线服务验收 (`functional/`), 故障注入 (`resilience/`) 与性能对照 (`benchmark/`), 原有实现逐渐暴露三类结构性摩擦:
1. 连接管理与进程托管分裂为独立的 `TargetContext` 和 `ManagedCluster`, 在集群模式下既重复探测拓扑又在清理时漏扫非主节点, 且无法一键对接外部对照基线;
2. `functional/` 将用例拆入两级子目录并沿用旧编号前缀, 导致工程看板只解析一级 `functional/README.md` 而丢失全部 `41` 条场景与 `[Regression]` 标识;
3. `resilience/` 通过检索 `src/cluster/rpc.rs` 内部日志字符串作为通过条件, 使黑盒套件反向耦合了服务端内部日志实现细节.

## 2. 最终决策

1. **统一 `TargetContext` 门面与双 `TargetAdapter` 接缝**:
   - `TargetContext` 作为全部黑盒用例的唯一交互门面, 收拢连接建立, `CaseNamespace`, `EVALSHA` 自动回退与全主节点 `SCAN` + `DEL` 清理;
   - 接缝背后仅保留 `ExternalEndpoint` (支持在线验收与外部基线地址) 与 `ManagedCluster` (支持独占 `standalone`/`cluster` 进程与 `BLACKBOX_MANAGED` 本地一键验证) 两个适配器.
2. **拍平 `functional/` 并采用纯无编号语义命名**:
   - 取消 `functional/core/` 与 `functional/business/` 子目录, 统一按 `test_core_*.py` (`[FC]`) 与 `test_biz_*.py` (`[FB]`) 文件前缀组织于 `functional/` 下, 全部场景清单收敛至单份 `functional/README.md` 以对接工程看板;
   - 清除所有测试函数与清单中的数字编号前缀及已废除的内部阈值描述, 补齐原生 socket `RESP3` 线格式, `1.5 MiB` `ChunkedString` 与 `MOVED` / `READONLY` 校验.
3. **纯外部可观测容错与共享热键竞争**:
   - 彻底移除对服务端日志文案的断言匹配, 改以进程存活, 退出码与外部协议数据不变量校验系统健康 (节点日志仅作为断言失败时的诊断附件输出);
   - `[RS]` 并发状态机补齐多线程共享热键竞争, 真实 `SIGKILL` 崩溃恢复与集群模式校验, `[RF]` 迁槽验证覆盖 `64 KiB` / `1.5 MiB` `ChunkedString`.

## 3. 否决的备选方案

- **备选方案 A: 保留 `functional/` 三层子目录并修改上游 `build_board.py`**:
  - **放弃原因**: `build_board.py` 属于 `doc-as-code` 模板工具, 拍平为单级文件前缀既符合四箱式极简目录规范, 又与看板零改动天然对齐.
- **备选方案 B: 引入第 3 个 `DockerAdapter` 自动拉起 Redis/Valkey 容器**:
  - **放弃原因**: 会把测试套件耦合到宿主机 Docker daemon 与外部镜像拉取, 横向对照基线直接通过 `ExternalEndpoint` 传入 `--baseline HOST:PORT` 即可解耦实现.
- **备选方案 C: 保留内部日志关键字扫描 (如 `panicked at`) 作为容错断言**:
  - **放弃原因**: 依然依赖特定日志输出格式与日志级别配置, 不如进程非预期退出与协议错误断言稳定且彻底黑盒.

## 4. 影响与妥协代价

- **获得收益**: 黑盒套件彻底脱离 `src/` 日志实现与过时编号包袱, 集群清理零残留, 工程看板完整呈现全部场景, 并具备与外部服务端同台验证的能力.
- **妥协与限制**: `functional/` 拍平后需同步更新 `ROADMAP.md` 与 `AGENTS.md` 中的旧目录引用; 外部对照基线需由调用方预先启动后通过地址接入.
