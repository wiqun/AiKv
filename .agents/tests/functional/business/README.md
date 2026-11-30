# 常规功能黑盒: 高保真业务剧本

本目录存放**在线安全, 可重复执行, 严格脱敏**的高保真业务协议黑盒套件, 按抽象业务负载模式分 `8` 个模块共 `37` 条用例, 覆盖文档事务, 时序分段, 位图字节块, 多 Key Lua 状态机, 游标计数, 离线队列, 集群大集合边界与扩展能力.

## 1. 前置环境检查与数据预热

- **环境检查**: 通过 `BLACKBOX_HOST` / `BLACKBOX_PORT` 连接已运行目标实例; 启动前自动执行 `PING`, Single / Cluster 拓扑探测与探针读写删检查.
- **数据预热与清理**: 业务数据均在用例内按「触发真实存储引擎分支 (如 `> 64` 集合拆分阈值, `16 KB` 二进制分片, `1.5 KB` 稀疏状态表, `3` 段时序分裂) 的最小代表规模」动态预置; 全部 Key 绑定唯一 `{bb:<run_id>:<slot>}` 前缀, 结束时按前缀 `SCAN` + `DEL` 清理, **严禁 `FLUSHALL` / `FLUSHDB`**.

## 2. 按模块靶向执行命令

```sh
uv run --project .agents/tests pytest .agents/tests/functional/business/                     # 运行全部 37 条业务剧本
uv run --project .agents/tests pytest .agents/tests/functional/business/test_doc_store.py    # 仅运行文档存储与事务
uv run --project .agents/tests pytest .agents/tests/functional/business/ -m "biz_lua or biz_clu"
BLACKBOX_BITFIELD_MODE=lsb uv run --project .agents/tests pytest .agents/tests/functional/business/test_bitmap_blob.py
```

## 3. 测试套件与场景清单

*(统一使用 `[FB]` Business 业务前缀, 回归用例尾标 `[Regression]`, 不硬编码测试函数名)*

| 场景名称 | 测试场景描述 | 输入与代表规模 | 预期外部观测结果 |
| :--- | :--- | :--- | :--- |
| `[FB]` 文档 `XE`/`NN` 互斥与 TTL 过期 | 文档条件写互斥与到期清理 | 单元素 `[doc]` 包装, TTL `2s` | `XE` 重复写报错; `NN` 对不存在键不创建; 到期不可读 |
| `[FB]` JSONPath 投影与原地修改 | 嵌套文档局部读取与变更 | 嵌套文档 + `NUMINCRBY` / `ARRAPPEND` | 投影仅返回指定字段; 数值与数组原地更新; `JSON.DEL` 生效 |
| `[FB]` `Version` 乐观锁条件更新 | 文档版本号并发控制 | `JSON.UPDATE` 条件路径 + `""` / `NN` | 匹配 `Version` 成功递增; 过期 `Version` 报错或 `NN` 静默跳过 |
| `[FB]` `ATOM.EXEC` 多文档提交与回滚 | 同槽多文档事务原子性 | 同槽 `2` 篇文档二维 JSON 批 | 全命中原子提交; 任一条件失败整体报错并回滚 |
| `[FB]` `ATOM.EXEC` 重复键拦截与 `JSON.MSET` | 事务键冲突拦截与批量文档读写 | 同键双操作 + `2` 键 `MSET` / `MGET` | 重复键报错不落盘; `JSON.MSET` / `MGET` 批量往返正确 |
| `[FB]` 三层时序分段自动分裂 | 时序分段满阈值自动切分 | 单前缀 `KEYS[1]`, `12` 条 / `max=5` | 自动切分 `3` 段, `AllTmSeg` 与 `IdSeg` 索引一致 |
| `[FB]` 历史时间戳回补不分裂与空段清理 | 历史回补定位与空段索引清理 | 满段后写入 `ts <= max_ts` 再清空 | 回补落入原段; 清空段后 `AllTmSeg` 同步移除段号 |
| `[FB]` 递归 `tValues` 展开写入 | 不依赖 `unpack` 的参数展开 | `16` 对 Hash field / value 参数 | 全部 `16` 个字段成功写入 |
| `[FB]` 53-bit 延迟队列与死信转移 | 位打包 Score 精度与重试转死信 | `tm * 2^21 + dc` Score, `max_retry=2` | 旧 `dc` 确认被拒; 超限任务原子转入死信 ZSet / Hash |
| `[FB]` 双层时空位图与 `BITPOS` 归零 | 位图层次读写与清零扫描 | `32B` 二级 + `768B` 一级位图 | `BITFIELD GET u8` 符合 `msb` / `lsb` 配置; 清零后 `BITPOS == -1` |
| `[FB]` 稀疏 `SETRANGE` 12B 表与 `bit.bor` | 大偏移稀疏写零填充与位合并 | 槽位 `120` (`1440B` 偏移) 状态表 | 自动零填充 `12B` 对齐; 旧时间忽略; 同时间 `bit.bor` 合并 |
| `[FB]` `16432B` 分片 Blob CAS 与自删 | 定长分片 Base64 CAS 与空键清理 | `16B` 头 + `32B` 位 + `256*64B` | 错 expected 返回 `{0,2}`; 清空最后槽位后自动 `DEL` |
| `[FB]` `512`-bit `SETBIT` 头与变宽 `BITFIELD` | 混合位宽位图读写保真 | `SETBIT` + `u24` / `u16` 混合读写 | 位头与变宽字段按配置位序无损读回 |
| `[FB]` 固定 `u32` 位图自存自取 | 固定位宽 `BITFIELD` 往返一致性 | 偏移 `0` 与 `64` 写 `u32` | 同一引擎内 `BITFIELD GET/SET u32` 往返完全一致 |
| `[FB]` 5 Key 同槽级联写入与同步淘汰 | 多键同槽定容淘汰一致性 | `5` 键同槽 `cap=5` 写入 `8` 条 | 淘汰最老 `3` 条, 双 ZSet 与详情 Hash 计数严格一致 |
| `[FB]` 52-bit 位打包 Score 与阈值自毁 | 高精度 Score 打包与达阈值自毁 | `(cnt<<32)|ts` + `threshold=2` | `52-bit` Score 无损精度; 达阈值三键同时 `DEL` |
| `[FB]` Lua `cjson` UTF-8 中文与 Emoji 往返 `[Regression]` | `cjson` 原生 UTF-8 编码保真 | 含中文, 换行, 引号, Emoji JSON | 原生 UTF-8 直出 (无 Latin-1 错转义), 反序列化一致 |
| `[FB]` 7 Key 租约 `TIME` + `ZRANGEBYLEX` + `#KEYS` | `TIME` 后继写与动态键数组清理 | `epoch` 推进 + `1+3*N` 清理 | `TIME` 后继写正常; `ZRANGEBYLEX` 分页无漏; 批量 `DEL` 生效 |
| `[FB]` Hash 清单 `cjson.decode` 有界清理 | 保护最新记录的清单垃圾清理 | 含 `latest` 与多条 `attempt` Hash | 保护 `latest` 对应记录不被清理, 其余 stale 记录删净 |
| `[FB]` `EVALSHA` 缓存命中与 `NOSCRIPT` 回退 | 脚本 SHA1 缓存与缺失回退 | 唯一随机注释脚本 | 未加载时 `EVALSHA` 报 `NOSCRIPT`; `EVAL` 后 `EVALSHA` 命中 |
| `[FB]` ZSet + Hash 分块游标与幂等去重 | 翻块分页与重复成员跳过 | `limit=3`, `8` 条新 + `2` 条重复 | 自动翻块 `0/1/2`, 重复跳过, 倒序分页与 `HMGET` 完整 |
| `[FB]` 6 维 ZSet 索引与按维惰性过期 | 多维索引查询期惰性淘汰 | `6` 维索引 + 过期时间 ZSet | 查询时清理已过期成员, `-1` 正确映射为 `-inf` / `+inf` |
| `[FB]` 滑动窗口过期清理与限额控制 | 时间窗淘汰与配额上限拦截 | 窗口 `60s`, 上限 `100` 写入序列 | 过期记录被清理回收额度; 超限写入返回 `0` 拒绝 |
| `[FB]` 并发计数零丢失与 `EXPIREAT` + TopN | 高并发原子计数与定点过期裁剪 | `6` 线程 x `10` 次 + `top_n=3` | `INCR` / `HINCRBY` 总和精确; `EXPIREAT` TTL > 0; Top3 保留 |
| `[FB]` 日分片负 Score 哨兵与 CAS 快照删 | 负哨兵计数与 CAS 条件删除 | `__count__=-100` 哨兵 + CAS 删 | 快照不匹配拒绝删除; 匹配后同步扣减负哨兵计数 |
| `[FB]` 15 位 `downId` 53-bit 精度自迁移 | 大整数编码自升级与格式化精度 | `<3e14` 旧编码升级至 `>=8.7e14` | `string.format('%d')` 输出精确 15 位整数串, 无科学计数法 |
| `[FB]` 队列溢出 `LTRIM` + `MSET` 与单调 ACK | 离线队列裁剪与消费进度单调性 | `max_q=10`, `roam=3`, 写入 `12` 条 | 强裁留 `3` 条; 偏移下调 clamp `>=0`; 迟到 / 越界 ACK 单调 |
| `[FB]` 多设备 TTL + `ZPOPMIN` 淘汰与漫游清理 | 设备上限淘汰与同步计数扣减 | `4` 设备 (`1` 过期), `max_devs=2` | 过期与最久未登设备 `DEL`; `DECRBY` + `LTRIM` 保留 `4` 条 |
| `[FB]` Hash Tag 同槽多 Key 与跨槽检验 | 集群同槽路由与跨槽拦截 | `{tag}` 多键 `MSET` / `MGET` | 同槽成功; 集群模式下不同槽 `MGET` 触发跨槽错误 |
| `[FB]` 大 ZSet (`>64`) 淘汰, `DEL` 与同名重建 `[Regression]` | 跨阈值 ZSet 删除与重建完整性 | `101` 条写入 -> `DEL` -> 重建 `101` | 重建后 `ZCARD` 稳定恢复 `100` / `101`, 不在 `64` / `65` 截断 |
| `[FB]` 大 Hash / Set (`>64`) `DEL` 后同名重建 `[Regression]` | 跨阈值 Hash / Set 删除零残留 | `90` 元素 Hash / Set `DEL` 后重建 | 重建后基数精确 `90`, 全量内容与重建前零串扰 |
| `[FB]` 小 / 大 Hash 与 Set 无序内容等价断言 | 集合返回无序协议语义校验 | 含多键 Hash 与 Set | 严格按键值映射 / 集合内容等价校验, 不依赖返回顺序 |
| `[FB]` Subkey `65536B` 越界与 `0x01` 键边界 | Subkey 编码越界拒绝与 String 放行 | `65` 元素集合 + `65536B` / `0x01` 键 | 越界集合写返回 `-ERR`; 含 `0x01` 二进制 String 读写无损 |
| `[FB]` `DUMP` / `RESTORE` 关系备份往返 | RDB 序列化备份恢复与冲突检查 | 含二进制 field Hash + TTL `60s` | `RESTORE` 后内容与 `TTL > 0` 一致; 重复 `RESTORE` 报 `BUSYKEY` |
| `[FB]` 裸 `SET` 丢 TTL 与 `SET KEEPTTL` | `SET` 覆盖时 TTL 保留与清除语义 | `EX 30` 后分别裸 `SET` 与 `KEEPTTL` | 裸 `SET` 清除 TTL (`-1`); `KEEPTTL` 保留剩余 TTL (`> 0`) |
| `[FB]` Streams 写入分页与 Lua 重排删除 | `Streams` 读写裁剪与脚本联动 | `XADD` / `XRANGE` / `XREVRANGE` / `XDEL` | 分页顺序严格; Lua 重排更新版本号; `XDEL` 清空无残留 |
| `[FB]` 轻量非持久化 `PUBLISH` / `SUBSCRIBE` | 实时缓存失效广播订阅收发 | 独立订阅连接 + 主连接 `PUBLISH` | 实时收到广播载荷且 `PUBLISH` 返回订阅者数 `>= 1` |
