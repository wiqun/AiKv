# AGENTS.md

开发或修改 `AiKv` 前, 必读 [README.md](./README.md), [ARCHITECTURE.md](./ARCHITECTURE.md), [GLOSSARY.md](./GLOSSARY.md) 与 [ROADMAP.md](./ROADMAP.md).

## 1. 常用命令

```sh
bash .githooks/install-hooks.sh                                        # 首次初始化, core.hooksPath 指向 .githooks
uv run python .agents/scripts/check_docs.py                                  # 运行 DocAsCode 文档门禁
uv run python .agents/scripts/check_docs.py --list                           # 查看受控文档行数预算
uv run python .agents/ui/build_board.py --out board.html                     # 生成工程看板
cargo build                                                                  # 编译服务端与库产物
cargo test --lib <component>::                                               # 白盒: 单元与组件内测试 (src/ 内 #[cfg(test)])
uv run --project .agents/tests pytest .agents/tests/functional/              # 黑盒: 常规功能黑盒
uv run --project .agents/tests pytest .agents/tests/functional/ -m business    # 黑盒: 高保真业务剧本
uv run --project .agents/tests pytest .agents/tests/resilience/              # 黑盒: 容错稳定性黑盒 (隔离环境)
uv run --project .agents/tests python .agents/tests/benchmark/cli.py run --profile smoke # 黑盒: 协议性能压测
cargo fmt --check && cargo clippy --all-targets --all-features -- -D warnings
docker build -t aikv:dev .                                                   # 单仓拉取 AiDb@main 构建镜像 (联调未推送本地 ../aidb 经 ../ops-tools/debug/build.sh, 远端基准经 ../ops-tools/debug/bench.sh)
```

黑盒环境变量 (`BLACKBOX_HOST`, `BLACKBOX_PORT` 等) 与前置检查规则见 [.agents/tests/README.md](./.agents/tests/README.md).

## 2. 架构与执行模型红线

- **单机与集群共享同一套数据模型**: 单机模式直落本地 `AiDb`, 集群模式经统一 `ExecutionBackend` 路由至对应 `Slot` 的 `DataGroup`, 100% 复用同一套编解码与 `CommandEngine`.
- **单次逻辑写等于单次批写 Raft 提案**: 复合命令 (`HSET`, `ZADD`, `Lua`, `ATOM.EXEC`) 在本地生成 `WriteBatch` 后作为单次提案复制; 共识日志 (`NodeSharedWal`) 与 `DataDB` 必须物理隔离.
- **异步网络与阻塞操作解耦**: 同步 `Ready`-Loop MultiRaft (`RaftCore` + `ReadyDriver`) 运行在独立分片线程隔离保护; 单机与集群非阻塞常规读写均在 `SO_REUSEPORT` 单线程 `WorkerRuntime` 原地同步直通 `CommandEngine` + `DataDB`, `Lua 5.1` 脚本与 `KEYS`/`SCAN`/`DBSIZE`/`FLUSH*`/刷盘压实运维命令卸载至专用线程池; 跨槽多 Key 请求在路由入口尽早拦截并返回 `CROSSSLOT`.
- **存储引擎边界与先底层后上层**: `Cargo.toml` 固定指向 `wiqun/AiDb` `main` 分支, 开发期经工作区根 `.cargo/config.toml` patch 自动联调同级 `../aidb`; 严禁绕过 `AiDb` 公开 API 或将协议/集群语义下沉至 `AiDb`, 底层能力不足时先演进 `../aidb` 再接入上层.

## 3. 代码, 性能与协议边界约束

- **服务端零 Panic 与清晰协议错误**: 非测试代码零 `unwrap`/`expect`/`panic!` (由 Clippy `deny` 强制拦截), 协议解析错误, 类型冲突, 集群重定向 (`MOVED` / `ASK`) 与存储异常均按标准 RESP 错误显式返回.
- **热路径内存与路由收敛**: 命令解析与键编码复用缓冲并避免无谓堆拷贝, 集群路由表保持单一事实源.
- **零历史包袱**: 键编码格式, 集群元数据与服务端配置直接按长期最优方案演进, 不为旧版本引入兼容补丁.

## 4. 文档门禁与协作底线

- **事实与因果分离**: 架构目录与 `src/*/specs/` 仅描述当前空间事实, 决策取舍记录于 `.agents/adr/`, 仅组件 `README.md` 可按需链接 ADR.
- **文档自动化门禁**: 契约配对, 预算, 术语 ([GLOSSARY.md](./GLOSSARY.md)), 英文标点与图表规范均由 `check_docs.py` (配置见 [.agents/manifest.json](./.agents/manifest.json)) 与 Git Hooks 自动校验.
- **测试边界**: 白盒测试收敛在各组件 `src/<component>/` (`#[cfg(test)]`), 黑盒测试位于 [.agents/tests/](./.agents/tests/README.md) 与 `src/` 解耦, 回归用例就地并入对应盒子并标 `[Regression]`.
- **同步与提交**: 修改 `src/` 同步核查契约与 `GLOSSARY.md`; Commit 首行 `<type>(<scope>): <中文描述>` (本地免绑 Issue, 禁止 AI `Co-Authored-By`, `commit-msg` 自动拦截), 核心 PR 正文须绑定 Issue.
- **外部技能适配**: 术语沿用仓根 `GLOSSARY.md` 4 列表格, ADR 写入 `.agents/adr/`, 复盘门禁落盘 `.agents/scripts/`, `.githooks/` 或 `AGENTS.md`, `code-review` 的 Spec 源指向 `src/<component>/specs/`.
