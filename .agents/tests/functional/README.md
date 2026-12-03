# 常规功能黑盒测试

本目录存放**不中断服务, 不破坏运行环境, 可在线安全重复执行**的 `AiKv` 常规功能黑盒测试 (第 1 级), 按文件前缀分为核心契约 (`test_core_*.py`, `6` 项 `[FC]`) 与高保真业务剧本 (`test_biz_*.py`, `37` 项 `[FB]`).

## 1. 前置环境检查与数据预热

- **环境检查**: 通过 `BLACKBOX_HOST` / `BLACKBOX_PORT` 连接已运行目标实例 (或设置 `BLACKBOX_MANAGED=standalone|cluster` 由 `ManagedCluster` 拉起独占实例); 启动时自动执行 `PING`, 拓扑探测与探针读写删自检.
- **数据预热与隔离**: 用例内按代表规模动态预置数据; 全部 Key 绑定唯一 `IsolationPrefix` (`{bb:<run_id>:<slot>}`), 结束时遍历全部主节点按前缀执行 `SCAN` + `DEL` 清理, **严禁使用 `FLUSHALL` / `FLUSHDB`**.

## 2. 按模块靶向执行命令

```sh
uv run --project .agents/tests pytest .agents/tests/functional/                      # 运行全部 43 条常规功能黑盒
uv run --project .agents/tests pytest .agents/tests/functional/ -m core              # 仅运行核心协议与数据类型契约
uv run --project .agents/tests pytest .agents/tests/functional/ -m business          # 仅运行 37 条业务剧本
BLACKBOX_MANAGED=cluster uv run --project .agents/tests pytest .agents/tests/functional/
```

## 3. 测试套件与场景清单 (`6` `[FC]` + `37` `[FB]`)

| 场景名称 | 被测功能 | 对应应用场景 | 输入与操作条件 | 预期外部观测结果 |
| :--- | :--- | :--- | :--- | :--- |
| `[FC] 协议握手与 RESP3 线格式` | `PING`/`ECHO`/`HELLO 2/3`/`SUBSCRIBE` | 客户端协议协商与推送帧校验 | 原生 TCP socket 往返 `HELLO 2/3`, 缺失 `GET` 与 `SUBSCRIBE` | `HELLO 3` 返回 `%` Map 与 `_\r\n` 空值, `SUBSCRIBE` 返回 `>` Push |
| `[FC] 二进制字符串与分块局部读写` | 二进制安全, `64 KiB` 与 `1.5 MiB` `ChunkedString` | 载荷保真, 稀疏状态表与计数 TTL | `\x00`/`\r\n`/空值, `1.5 MiB` `SETRANGE`/`GETRANGE`, `INCR`, `MSETNX` | 字节零损坏, 局部读写与计数保留 TTL, `MSETNX` 原子互斥 |
| `[FC] 四大集合 CRUD 范围与空键清理` | `Hash`/`Set`/`List`/`ZSet` 完整操作 | 集合读写删与空清理 | 写入多元素, 执行区间/列表修改后逐一移除至空 | 读写有序或内容一致, 移除最后元素后 `EXISTS == 0` |
| `[FC] 键过期, SCAN 游标与错误语义` | `EXPIRE`/`PEXPIRE`/`PTTL`/`PERSIST`/`UNLINK`/`SCAN`/`SSCAN` | 过期控制, 游标遍历与异常拦截 | 过期续期, 跨批 `SCAN` 并发 `DEL`, Lua `SSCAN`, `WRONGTYPE`, 未知命令 | TTL 切换准确, 边扫边删零残留, `SSCAN` 完整遍历, 异常返回标准 RESP 错误 |
| `[FC] 集群拓扑查询与跨槽多键拦截` | `CLUSTER *` 拓扑与跨槽 `MGET` | 集群节点发现与路由边界校验 | 集群模式执行拓扑指令与跨槽 `MGET` | 拓扑格式合法, 跨槽请求返回 `CROSSSLOT` |
| `[FC] 非主节点 MOVED 与 READONLY 副本读` | `MOVED` 重定向与 `READONLY` 副本读 | 客户端路由刷新与读写分离 | 直连非 Leader 槽节点与发送 `READONLY` 查副本 | 非主节点返回 `MOVED`, `READONLY` 允许读取副本数据 |
| `[FB] 文档 XE/NN 互斥与 TTL 过期` | `JSON.SET` 条件写与到期清理 | 文档生命周期管理 | 单元素 `[doc]` 包装, `XE`/`NN`, TTL `2s` | `XE` 重复写报错, `NN` 对缺失键不创建, 到期不可读 |
| `[FB] JSONPath 投影与原地修改` | 嵌套文档局部读取与变更 | 文档局部字段投影与更新 | 嵌套文档 + `NUMINCRBY` / `ARRAPPEND` / `JSON.DEL` | 投影仅返回指定字段, 原地更新与删字段生效 |
| `[FB] Version 乐观锁条件更新` | `JSON.UPDATE` 条件路径控制 | 文档版本号并发控制 | 条件路径 + `""` / `NN` | 匹配 `Version` 成功递增, 过期版本报错或 `NN` 静默跳过 |
| `[FB] ATOM.EXEC 多文档提交与回滚` | 同槽多文档事务原子性 | 跨文档原子变更 | 同槽 `2` 篇文档二维 JSON 批 | 全命中原子提交, 任一条件失败整体报错并回滚 |
| `[FB] ATOM.EXEC 重复键拦截与 JSON.MSET` | 事务键冲突拦截与批量文档读写 | 批处理冲突保护与批量查询 | 同键双操作 + `2` 键 `JSON.MSET`/`MGET` | 重复键报错不落盘, 批量往返一致 |
| `[FB] 三层时序分段自动分裂` | 时序分段满阈值自动切分 | 时序事件流分段索引 | 单前缀 `KEYS[1]`, `12` 条 / `max=5` | 自动切分 `3` 段, `AllTmSeg` 与 `IdSeg` 索引一致 |
| `[FB] 历史时间戳回补不分裂与空段清理` | 历史回补定位与空段索引清理 | 乱序回补与段回收 | 满段后写入 `ts <= max_ts` 再清空 | 回补落入原段, 清空段后 `AllTmSeg` 同步移除段号 |
| `[FB] 递归 tValues 展开写入` | 不依赖 `unpack` 的参数展开 | 大参数列表 Lua 展开 | `16` 对 Hash field/value 参数 | 全部 `16` 个字段成功写入 |
| `[FB] 53-bit 延迟队列与死信转移` | 位打包 Score 精度与重试转死信 | 延迟任务调度与死信归档 | `tm * 2^21 + dc` Score, `max_retry=2` | 旧 `dc` 确认被拒, 超限任务原子转入死信 ZSet/Hash |
| `[FB] 双层时空位图与 BITPOS 归零` | 位图层次读写与清零扫描 | 时空索引位图维护 | `32B` 二级 + `768B` 一级位图 | `BITFIELD GET u8` 符合 `msb`/`lsb`, 清零后 `BITPOS == -1` |
| `[FB] 稀疏 SETRANGE 12B 表与 bit.bor` | 大偏移稀疏写零填充与位合并 | 状态表按槽合并 | 槽位 `120` (`1440B` 偏移) 状态表 | 自动零填充 `12B` 对齐, 旧时间忽略, 同时间 `bit.bor` 合并 |
| `[FB] 16432B 分片 Blob CAS 与自删` | 定长分片二进制 CAS 与空键清理 | 分片大对象并发更新 | `16B` 头 + `32B` 位 + `256*64B` | 错 expected 返回 `{0,2}`, 清空最后槽位后自动 `DEL` |
| `[FB] 512-bit SETBIT 头与变宽 BITFIELD` | 混合位宽位图读写保真 | 位图头与变宽指标混存 | `SETBIT` + `u24` / `u16` 混合读写 | 位头与变宽字段按配置位序无损读回 |
| `[FB] 固定 u32 位图自存自取` | 固定位宽 `BITFIELD` 往返一致性 | 寄存器式位段存取 | 偏移 `0` 与 `64` 写 `u32` | 同一引擎内 `BITFIELD GET/SET u32` 往返完全一致 |
| `[FB] 5 Key 同槽级联写入与同步淘汰` | 多键同槽定容淘汰一致性 | 固定容量排行榜与详情联动 | `5` 键同槽 `cap=5` 写入 `8` 条 | 淘汰最老 `3` 条, 双 ZSet 与详情 Hash 计数严格一致 |
| `[FB] 52-bit 位打包 Score 与阈值自毁` | 高精度 Score 打包与达阈值自毁 | 复合排序与达限清理 | `(cnt<<32)|ts` + `threshold=2` | `52-bit` Score 无损精度, 达阈值三键同时 `DEL` |
| `[FB] Lua cjson UTF-8 中文与 Emoji 往返` `[Regression]` | `cjson` 原生 UTF-8 编码保真 | 多语言与 Emoji JSON 处理 | 含中文, 换行, 引号, Emoji JSON | 原生 UTF-8 直出 (无 Latin-1 错转义), 反序列化一致 |
| `[FB] 7 Key 租约 TIME 与动态键清理` | `TIME` 后继写与动态键数组清理 | 分布式租约纪元推进 | `epoch` 推进 + `1+3*N` 清理 | `TIME` 后继写正常, `ZRANGEBYLEX` 分页无漏, 批量 `DEL` 生效 |
| `[FB] Hash 清单 cjson.decode 有界清理` | 保护最新记录的清单垃圾清理 | 任务历史清单裁剪 | 含 `latest` 与多条 `attempt` Hash | 保护 `latest` 对应记录不被清理, 其余 stale 记录删净 |
| `[FB] EVALSHA 缓存命中与 NOSCRIPT 回退` | 脚本 SHA1 缓存与缺失回退 | 脚本热路径缓存 | 唯一随机注释脚本 | 未加载时 `EVALSHA` 报 `NOSCRIPT`, `EVAL` 后 `EVALSHA` 命中 |
| `[FB] ZSet + Hash 分块游标与幂等去重` | 翻块分页与重复成员跳过 | 分页列表与幂等追加 | `limit=3`, `8` 条新 + `2` 条重复 | 自动翻块 `0/1/2`, 重复跳过, 倒序分页与 `HMGET` 完整 |
| `[FB] 6 维 ZSet 索引与按维惰性过期` | 多维索引查询期惰性淘汰 | 多维度条件检索 | `6` 维索引 + 过期时间 ZSet | 查询时清理已过期成员, `-1` 正确映射为 `-inf`/`+inf` |
| `[FB] 滑动窗口过期清理与限额控制` | 时间窗淘汰与配额上限拦截 | 滑窗限流与配额统计 | 窗口 `60s`, 上限 `100` 写入序列 | 过期记录被清理回收额度, 超限写入返回 `0` 拒绝 |
| `[FB] 并发计数零丢失与 EXPIREAT + TopN` | 高并发原子计数与定点过期裁剪 | 并发统计与榜单裁剪 | `6` 线程 x `10` 次 + `top_n=3` | `INCR`/`HINCRBY` 总和精确, `EXPIREAT` TTL > 0, Top3 保留 |
| `[FB] 日分片负 Score 哨兵与 CAS 快照删` | 负哨兵计数与 CAS 条件删除 | 每日消息数哨兵与快照删 | `__count__=-100` 哨兵 + CAS 删 | 快照不匹配拒绝删除, 匹配后同步扣减负哨兵计数 |
| `[FB] 15 位 downId 53-bit 精度自迁移` | 大整数编码自升级与格式化精度 | 设备下行游标升级 | `<3e14` 旧编码升级至 `>=8.7e14` | `string.format('%d')` 输出精确 15 位整数串 |
| `[FB] 队列溢出 LTRIM + MSET 与单调 ACK` | 离线队列裁剪与消费进度单调性 | 聊天离线消息裁剪 | `max_q=10`, `roam=3`, 写入 `12` 条 | 强裁留 `3` 条, 偏移下调 clamp `>=0`, 迟到 ACK 单调 |
| `[FB] 多设备 TTL + ZPOPMIN 淘汰与漫游清理` | 设备上限淘汰与同步计数扣减 | 多端登录设备管理 | `4` 设备 (`1` 过期), `max_devs=2` | 过期与最久未登设备 `DEL`, `DECRBY` + `LTRIM` 保留 `4` 条 |
| `[FB] Hash Tag 同槽多 Key 与跨槽检验` | 集群同槽路由与跨槽拦截 | 业务分片标签控制 | `{tag}` 多键 `MSET`/`MGET` | 同槽成功, 集群模式下不同槽 `MGET` 触发跨槽错误 |
| `[FB] 百元素大 ZSet 淘汰, DEL 与同名重建` `[Regression]` | 大规模 ZSet 删除与重建完整性 | 热点排行榜重建 | `101` 条写入 -> `DEL` -> 重建 `101` | 重建后 `ZCARD` 稳定恢复 `100`/`101`, 无旧元素串扰 |
| `[FB] 百元素大 Hash/Set DEL 后同名重建` `[Regression]` | 大规模 Hash/Set 删除零残留 | 大字典/大集合重建 | `90` 元素 Hash/Set `DEL` 后重建 | 重建后基数精确 `90`, 全量内容与重建前零串扰 |
| `[FB] Hash 与 Set 无序内容等价断言` | 集合返回无序协议语义校验 | 字典与集合全量读取 | 含多键 Hash 与 Set | 严格按键值映射/集合内容等价校验, 不依赖返回顺序 |
| `[FB] Subkey 65536B 越界与 0x01 键边界` | 集合元素超长拒绝与 `0x01` 守卫 | 编码边界与二进制 String 放行 | `65` 元素集合 + `65536B` / `0x01` 键 | 越界集合写返回 `-ERR`, 含 `0x01` 二进制 String 读写无损 |
| `[FB] DUMP / RESTORE 关系备份往返` | RDB 序列化备份恢复与冲突检查 | 关系键跨库迁移备份 | 含二进制 field Hash + TTL `60s` | `RESTORE` 后内容与 `TTL > 0` 一致, 重复报 `BUSYKEY` |
| `[FB] 裸 SET 丢 TTL 与 SET KEEPTTL` | `SET` 覆盖时 TTL 保留与清除语义 | 缓存更新保活控制 | `EX 30` 后分别裸 `SET` 与 `KEEPTTL` | 裸 `SET` 清除 TTL (`-1`), `KEEPTTL` 保留剩余 TTL (`> 0`) |
| `[FB] Streams 写入分页与 Lua 重排删除` | `Streams` 读写裁剪与脚本联动 | 事件流消费与重排 | `XADD`/`XRANGE`/`XREVRANGE`/`XDEL` | 分页顺序严格, Lua 重排更新版本号, `XDEL` 清空无残留 |
| `[FB] 轻量非持久化 PUBLISH / SUBSCRIBE` | 实时缓存失效广播订阅收发 | 跨连接缓存失效通知 | 独立订阅连接 + 主连接 `PUBLISH` | 实时收到广播载荷且 `PUBLISH` 返回订阅者数 `>= 1` |
