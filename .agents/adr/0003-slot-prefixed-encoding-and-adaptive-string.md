---
status: Accepted
date: 2026-11-30
components: [codec, storage, engine, cluster]
related: [0002-dual-db-and-three-cf-storage-layout]
supersedes:
superseded_by:
reason:
---

# ADR-0003: Slot 前置二进制安全编码, 集合统一子键模型与双模自适应 String

## 1. 问题与背景

在 LSM-Tree 上映射 Redis 多数据结构面临三项核心矛盾:
1. 若采用固定分隔符 (如 `0x01`) 拼接主名与子键且用 `u16` 编码长度, 二进制主名包含分隔符或超长元素时会静默截断错位, 集群按前缀路由时也极易因遗漏某类标签导致数据落错槽位;
2. 若对 `Hash`/`Set`/`ZSet`/`List` 同时维护「小集合内联 + 超阈值 (`64`) 拆分为子键」两套存储形态, 所有集合命令与脚本逻辑复杂度翻倍, 且跨越阈值瞬间一次性写出上百条 KV 记录会引发严重的写放大与 P999 尾延迟尖刺;
3. 业务中同时存在海量短字符串与 `16 KiB` ~ `1.5 MiB` 的定长二进制分片及状态表 (`GETRANGE`/`SETRANGE`/`BITFIELD`), 若大值按单 KV 整块序列化且将 TTL 置于变长载荷尾部, 修改 `1` 字节或更新过期时间都需整块反序列化与重写 `1.5 MiB` 数据.

## 2. 最终决策

1. **单机与集群 100% 统一的 `Slot` 前置二进制安全编码**:
   - `MetaKey` (`MetaCF`): `[slot_id: 2B BE][user_key]`, 同 `Slot` 键物理连续, 单机与集群采用完全相同的 CRC16 槽号前缀;
   - `Subkey` (`SubkeyCF`): `[slot_id: 2B BE][key_len: 4B BE][user_key][version: 8B BE][sub_tag: 1B][sub_payload]`, 通过 `4B` 显式长度定界彻底消除分隔符冲突与 `u16` 截断 (协议入口保留对集合超长元素 `> 65535 B` 与含 `0x01` 集合键的显式拒绝守卫以兼容既定业务契约, 且不误杀 String 二进制键);
   - `MetaKey` 值采用手写定长 `9 B` 头 `[type_flags: 1B][expire_ms: 8B BE]` (`0` 表示永不过期), 检查 TTL 零拷贝零反序列化, 集合类型追加 `[version: 8B BE][size: 8B BE]`.
2. **集合类数据统一 `MetaKey + CollectionVersion + Subkey` 单一模型**:
   - `Hash`, `Set`, `ZSet`, `List` 与 `Streams` 全部统一采用元数据头 + 64-bit `CollectionVersion` (Snowflake 风格 `[ts_ms: 42b][node_id: 10b][seq: 12b]`, 携带 `node_id` 防切主与时钟回拨碰撞) + 独立 `Subkey`, 取消小集合内联双路径;
   - `DEL` 恒为 O(1) 仅删除 `MetaKey`, 重建分配新 `CollectionVersion` 立即逻辑屏蔽旧数据, 旧 `Subkey` 由 `SubkeyFilter` 异步回收;
   - `RENAME`/`COPY` 严格按逻辑完整语义处理或遵循统一键复制契约, 不允许仅复制元数据头丢失子键.
3. **`32 KiB` 双模自适应 String / Bitmap (`InlineString` + `ChunkedString`)**:
   - `<= 32 KiB` 的 String, 小 JSON 文档与 `16 KiB` 二进制分片 CAS Blob 采用 `InlineString`, 载荷直接紧随 `MetaKey` `9 B` 定长头存放, 保障热 Key `GET`/`SET` 仅需 `1` 次 `get_pinned` 零拷贝点查;
   - `> 32 KiB` 或触发大偏移 `SETRANGE`/`SETBIT`/`BITFIELD` 时自动晋升为固定 `4 KiB` 稀疏分块 `ChunkedString` (对齐 `AiDb` `block_size`, 全 `0` 空洞不落盘, 精准覆盖 `192 KiB` 位图与 `1.5 MiB` 状态表); 局部读写通过命令级 `SegmentCache` 仅按需读取与写回脏分块; `EXPIRE`/`DEL` 全 O(1);
   - `SETRANGE`/`SETBIT`/`BITFIELD`/`APPEND`/`INCR*` 均严格保留原键未过期 TTL, 仅覆盖式 `SET` (未带 `KEEPTTL`) 按 Redis 语义清除 TTL.
4. **扩展格式契约 (`JSON.*` 与 `DUMP`/`RESTORE`)**:
   - `JSON.*` 分配独立 `type_tag = Json` 存 `MetaCF` (与 String 类型隔离, 超 `32 KiB` 复用同一套 `4 KiB` 稀疏分块);
   - `DUMP` / `RESTORE` 采用 Redis RDB 负载子集 + CRC64 校验尾, 无 `REPLACE` 遇已存在键返回 `BUSYKEY`.

## 3. 否决的备选方案

- **备选方案 A: 保留集合 `<= 64` 内联与 `> 64` 拆分双路径**:
  - **放弃原因**: 双路径导致每条集合命令与脚本维护成本翻倍, `64 -> 65` 晋升瞬间爆写 `131` 条 KV 记录造成严重尾延迟毛刺, 且极易出现某类集合漏迁移或逐条提案拆单 Bug.
- **备选方案 B: 所有 String (含 `1.5 MiB` 状态表) 均存为单 KV 整值 RMW**:
  - **放弃原因**: 每次 `GETRANGE`/`SETRANGE`/`BITFIELD`/`EXPIRE` 均触发兆字节级整块读写拷贝与写放大, 无法满足高密度二进制状态表的低延迟与低内存要求.
- **备选方案 C: 沿用 `serde`/`postcard` 并将 `expires_at` 置于值尾部**:
  - **放弃原因**: Compaction 与 `TTL`/`EXPIRE` 检查必须完整反序列化大值载荷, 带来严重 CPU 与堆分配开销.

## 4. 影响与妥协代价

- **获得收益**: 彻底消灭二进制键分隔符冲突, 集合阈值写放大毛刺与大值整块拷贝; 同 `Slot` 键物理连续直接赋能高效快照与 `SlotMigration`; 检查 TTL 与大集合 `DEL` 全部 O(1).
- **妥协与限制**: 元素极少的集合点查 (`HGET`/`ZSCORE`) 需执行 `MetaCF` + `SubkeyCF` 两次点查, 依赖小体积 `MetaCF` 常驻 `BlockCache` 消化额外开销; `ChunkedString` 整串读取 (`GET`) 需按序拼接非零分块并补齐稀疏零洞.
