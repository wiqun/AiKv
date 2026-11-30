---
status: Accepted
date: 2026-11-30
components: [common, engine, script, pubsub, server]
related: [0001-layered-dag-and-sync-command-engine, 0003-slot-prefixed-encoding-and-adaptive-string]
supersedes:
superseded_by:
reason:
---

# ADR-0006: 线程独占 Lua 5.1 沙箱, 协议扩展开关与 v1 能力边界

## 1. 问题与背景

在生产业务中, `Lua 5.1` 脚本承担了高频多键原子状态机流转, 同时业务对 `BITFIELD` 位序, `Streams`, 实时缓存失效广播及可观测依赖存在明确边界约束:
1. 若将轻量脚本或首次执行脚本直接放在 `tokio` worker 线程同步执行, 或多个线程争抢共享 `VM` 池且归还时仅清理 `KEYS`/`ARGV`, 既会阻塞网络事件循环, 又会造成跨请求全局变量污染与 `SCRIPT FLUSH` 字节码泄漏;
2. 若内建 `cjson`/`bit` 未严格对齐 Redis 语义 (例如将 JSON 字符串数字键强转数组, 解码无递归深度限制, `bit` 位移未按 `31` 掩码, `TIME` 缺失只读标记), 会引发业务数据损坏, 栈溢出 DoS 或只读脚本报错;
3. 若盲目实现上百条生产零调用命令 (阻塞队列, 集合多键运算, 原生 `MULTI`/`EXEC`/`WATCH`, `SORT`, `FT.*`) 并默认开启重型遥测 SDK, 会使代码库与依赖树膨胀近半却无业务收益.

## 2. 最终决策

1. **线程独占 `!Send` `Lua 5.1` (`mlua 0.12`, `lua51` + `vendored`, 关闭 `send`) 与强隔离 `LuaSandbox`**:
   - 所有 `EVAL`/`EVALSHA` 脚本均在独立脚本线程池执行, 每条工作线程独占持有 `1` 个 `!Send` `mlua::Lua` VM (显式关闭 `send` feature 退化为无锁零原子计数的 `Rc` 透传), 彻底消除 VM 池锁竞争与 `tokio` 阻塞;
   - 全局表 `_G` 冻结为只读沙箱 (封禁 `getfenv`/`setfenv`/`os`/`io`/`dofile`), 每次脚本调用分配独立空 `env` 防跨请求污染; `SCRIPT FLUSH` 递增全局 `cache_epoch` 令各线程惰性清旧字节码; `EVALSHA` 缓存上限为 `4096` LRU 并按原始字节保存源码; `SCRIPT KILL` 绑定单请求取消令牌避免误杀并发脚本;
   - 内置库严格契约: `cjson` 保持原生 UTF-8 直出, 数字字符串键严格保持对象不转数组, 解码深度上限 `128` 并完整支持 UTF-16 代理对, `cjson.null` 为不可变轻量 userdata; `bit` 严格遵循 `shift & 31` 与 32 位取模; `TIME`/`PING`/`ECHO` 正确标注只读并支持 `TIME` 后继写 (基于 Effect-based Replication, 仅将确定性 `WriteBatch` 提交共识复制).
2. **明确拍板的协议扩展与兼容性开关**:
   - `BITFIELD` 位序内核默认标准 Redis `MSB-first`, 仅提供编译期 Cargo feature 开关切换 `LSB-first` 兼容分支 (不暴露运行时配置文件开关);
   - 补齐基础 `Streams` (`XADD`, `XDEL`, `XRANGE`, `XREVRANGE`), 复用统一 `MetaKey` + `Subkey` 持久化;
   - 补齐轻量非持久化 `PubSubHub` (`PUBLISH`/`SUBSCRIBE`), 纯内存分发, 集群模式下经 `RpcTransport` 全节点广播;
   - `HGETALL`/`SMEMBERS` 遵循无序协议语义, 不承诺插入序.
3. **v1 命令与依赖精简边界**:
   - 聚焦业务实测核心命令集 (含 `JSON.*`, `ATOM.EXEC`, `DUMP`/`RESTORE`, `SCAN`, 必要协议/运维/集群命令), 服务端固定单库 `DB 0`;
   - 显式裁剪零生产调用命令: 全部阻塞命令 (`BLPOP`/`BRPOP`/`BZPOP*`), 集合多键运算 (`SINTER`/`SUNION`/`ZUNION*`), 原生 `MULTI`/`EXEC`/`WATCH`, `SORT`, 多 DB (`SWAPDB`/`MOVE`) 与 `FT.*`;
   - 默认不引入重型 OpenTelemetry SDK, 仅保留轻量 `tracing` 日志与无锁原子指标 (未来有需求时作为独立可选 feature 接入).

## 3. 否决的备选方案

- **备选方案 A: 轻脚本直跑 `tokio` 线程 + 全局 `Mutex<Vec<Lua>>` VM 池**:
  - **放弃原因**: 首次执行或磁盘冷读脚本阻塞网络线程, 且共享 VM 池存在锁竞争与跨请求全局状态残留隐患.
- **备选方案 B: 通过运行时配置文件暴露 `BITFIELD` 位序开关**:
  - **放弃原因**: 运行时切换位序会导致同实例内历史位图数据错乱, 运维误配风险高; 编译期开关可确保过渡期结束后零残留删除.
- **备选方案 C: 首版全量对齐 Redis 180+ 命令与默认开启全量 OTel 导出栈**:
  - **放弃原因**: 约四成代码与上百个依赖属于生产零调用包袱, 显著拖慢编译, 扩大攻击面并分散核心热路径优化精力.

## 4. 影响与妥协代价

- **获得收益**: 脚本热路径零 VM 池锁争用且与网络层彻底隔离; 杜绝 `cjson` 数据损坏与跨请求状态污染; 代码库与依赖树显著精简, 研发与压测聚焦核心业务热路径.
- **妥协与限制**: 脚本线程池中每线程常驻一个 Lua VM 会占用少量固定基线内存 (按线程数线性可控); 若未来新增依赖阻塞命令或原生 `MULTI`/`EXEC` 的新业务, 需单独评审并新增 ADR 扩展.
