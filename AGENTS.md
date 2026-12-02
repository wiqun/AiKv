# AGENTS.md

开发或修改 `AiKv` 前, 必读 [README.md](./README.md), [ARCHITECTURE.md](./ARCHITECTURE.md), [GLOSSARY.md](./GLOSSARY.md) 与 [ROADMAP.md](./ROADMAP.md).

## 1. 常用命令

```sh
bash .agents/scripts/install-hooks.sh                                        # 首次初始化挂载本地 Git Hooks
uv run python .agents/scripts/check_docs.py                                  # 运行 DocAsCode 文档门禁
uv run python .agents/scripts/check_docs.py --list                           # 查看受控文档行数预算
uv run python .agents/ui/build_board.py --out board.html                     # 生成工程看板
cargo build                                                                  # 编译服务端与库产物
cargo test --lib <component>::                                               # 白盒: 单元与组件内测试 (src/ 内 #[cfg(test)])
uv run --project .agents/tests pytest .agents/tests/functional/           # 黑盒: 常规功能黑盒
uv run --project .agents/tests pytest .agents/tests/functional/ -m business # 黑盒: 高保真业务剧本
uv run --project .agents/tests pytest .agents/tests/resilience/           # 黑盒: 容错稳定性黑盒 (隔离环境)
cargo fmt --check && cargo clippy --all-targets --all-features -- -D warnings
docker build -t aikv:dev .                                                # 构建服务端容器镜像
```

黑盒环境变量 (`BLACKBOX_HOST`, `BLACKBOX_PORT` 等) 与前置检查规则见 [.agents/tests/README.md](./.agents/tests/README.md).

## 2. 架构与执行模型红线

- **单机与集群共享同一套数据模型**: 严禁为单机和集群分别编写两套数据结构或命令适配层; 单机模式直落本地 `AiDb`, 集群模式经由统一执行后端路由至对应 `Slot` 的 Raft Group, 100% 复用同一套编解码与命令逻辑.
- **单次逻辑写等于单次批写 Raft 提案**: 复合命令 (`HSET`, `ZADD`, Lua, 原子批) 在本地生成批写后作为单次 `WriteBatch` 级 Raft 提案复制, 严禁拆分为多次单 Key 提案; Raft Log 与业务数据必须通过独立 `AiDb` 实例或 `ColumnFamily` 物理隔离.
- **异步网络与阻塞操作解耦**: RESP 网络层运行在 `tokio` 上, 但 `AiDb` 磁盘 I/O 与长耗时 `Lua 5.1` 脚本严禁阻塞 `tokio` reactor 线程; 跨槽多 Key 请求必须在路由入口尽早拦截并返回 `CROSSSLOT`.
- **存储引擎边界与先底层后上层**: 默认通过 Git `rev` 锁定 `AiDb` 公开 API (本地联调可通过 `.cargo/config.toml` patch 指向 `../aidb`), 严禁直接读写底层文件或将协议/集群语义下沉至 `AiDb`; 底层能力不足时仍须先在 `../aidb` 完成契约, ADR 与测试演进后再推进 `rev`. 本地存在 `/root/.cargo/config.toml` patch 时, 提交前切勿误暂存被改写为本地路径的 `Cargo.lock` (`pre-commit` 已自动拦截, 可用 `git checkout -- Cargo.lock` 还原).

## 3. 代码, 性能与协议边界约束

- **服务端零 Panic 与清晰协议错误**: `src/` 非测试代码严禁 `unwrap()`, `expect()` 与 `panic!()`; 协议解析错误, 类型冲突, 集群重定向 (`MOVED` / `ASK`) 与存储异常均按标准 RESP 错误显式返回.
- **热路径内存与路由收敛**: 命令解析与键编码尽量复用缓冲并避免无谓堆拷贝; 集群路由表单一事实源, 严禁多处维护重复的槽路由状态.
- **零历史包袱**: 从零重构, 键编码格式, 集群元数据与服务端配置直接按长期最优方案演进, 不为旧数据迁移引入历史兼容补丁.

## 4. 文档门禁与协作底线

- **事实与因果分离**: 架构目录与 `src/*/specs/` 仅描述当前空间事实, 严禁历史比较残句; 决策取舍记录于 `.agents/adr/` (纯黑盒测试决策维护于 `.agents/tests/adr/`), 仅组件 `README.md` 可按需关联 ADR, 严禁在 `ARCHITECTURE.md` 或 `.agents/tests/README.md` 手工枚举 ADR 链接.
- **契约与术语门禁**: `specs/<contract>.md` 禁写私有字段名, 局部辅助函数名与非契约内部容器选型; `*-test.md` 须含运行命令与场景表 (禁硬编码测试函数名); 严格使用 [GLOSSARY.md](./GLOSSARY.md) 术语 (黑盒增量补充见 `.agents/tests/GLOSSARY.md`) 与英文标点 (由 `check_docs.py` 自动校验, 配置见 [.agents/manifest.json](./.agents/manifest.json)).
- **测试与提交**: 白盒遵循 Rust 惯例 (仅在 `src/` 内各模块底部维护 `#[cfg(test)]`), 黑盒位于 [.agents/tests/](./.agents/tests/README.md) 严禁耦合 `src/`, 回归用例就地并入并标 `[Regression]`; 修改 `src/` 同步核查契约与 `GLOSSARY.md`; Commit 首行 `<type>(<scope>): <中文描述>` (`(<scope>)` 可选, 本地免绑 Issue, 严禁 AI `Co-Authored-By`), 核心变更 PR 正文须绑定 Issue.
- **外部技能适配**: 使用外部技能协作时, 术语沿用仓根 `GLOSSARY.md` 4 列表格, ADR 统一写入 `.agents/adr/` (黑盒写入 `.agents/tests/adr/`), 复盘门禁落盘 `.agents/scripts/` 或 `AGENTS.md`, `code-review` 的 Spec 源指向 `src/<component>/specs/`, 严禁新建 `docs/adr/`, `docs/agents/`, `GLOSSARY-MAP.md` 或 `CODING_STANDARDS.md`.

## 5. 外部只读参考

- **业务需求与优先级**: 业务负载画像, 协议兼容边界与优化优先级统一以 `../business/README.md` 及 `../business/services/` 为准 (**只读**), 不在本文件堆砌业务细则; 仅当文档存疑需核实时按需只读查阅 `<local-gitlab-root>/<repo>`.
- **技术参考与对照**: 开源协议规范与历史对照仓位于 `../reference/` (**只读**), 阅读 `../reference/aikv-origin/` 时以 `src/` 实际代码为准, 不轻信旧文档.
