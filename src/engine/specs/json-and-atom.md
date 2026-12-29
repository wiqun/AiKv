# JSON 与 ATOM.EXEC 契约

定义 `DataType::Json` 独立存储隔离, `JSONPath` 查询与原地变更语义, 12 条 `JSON.*` 命令以及 `ATOM.EXEC` 零拷贝原子回滚.

对应白盒测试清单: [json-and-atom-test.md](./json-and-atom-test.md)

## 1. JSON 存储与 JSONPath 语义

```mermaid
flowchart LR
    Atom["ATOM.EXEC 批请求"] --> Parse["extract_atom_exec_keys 校验并提键"]
    Parse --> Child["基于父 TxOverlay 构造嵌套 TxOverlay"]
    Child --> Loop["逐条 execute_in_overlay"]
    Loop -->|"任一子命令失败"| Rollback["丢弃子 TxOverlay 零拷贝回滚"]
    Loop -->|"全部成功"| Merge["子 StorageBatch 合入父 TxOverlay"]
```

- `JSON.*` 使用独立 `DataType::Json` (`InlineJson` <= `32 KiB`, `ChunkedJson` > `32 KiB` 复用 `SegmentCache` `4 KiB` 分块), 与 `String` 互操作返回 `Error::WrongType`;
- `JSONPath` 支持 `$` / `.`, `$[*]` / `*`, 字段路径遍历, 非负数组索引 `[N]` (负数索引报错), 多字段扁平投影 `['f1','f2']` 以及过滤条件 `[?(...)]` (`||`, `&&`, `!`, `==`, `!=`, `>`, `<`, `>=`, `<=`, `=~`, 嵌套过滤与数值字符串宽松等价).

## 2. JSON.* 命令契约

- `JSON.GET`, `JSON.MGET`: 提取目标路径并序列化 JSON; 根路径校验 `DataType::Json` 后直接返回原字节, 缺失键返回 Nil; `JSON.GET` 对 `$[*]['f1','f2',...]` 与 `$.a.b` 启用固定槽位流式零 DOM 快路径 (`stream_proj`), 遇 `\uXXXX` 转义/浮点/`-0`/嵌套值/复杂过滤表达式透明回退 `extract` 保证逐字节等价;
- `JSON.SET`: 参数 `key path json [ttl_secs] [NX|XX|NN|XE]`; `XE` 在键已存在时报错, `NN`/`XX` 在键不存在时返回 Nil; 根路径覆写时未传正数 `ttl_secs` 清空 TTL, 子路径保留原 TTL;
- `JSON.UPDATE`: 参数 `key where_path (path val)+ [""|"NN"]`; `where_path` 条件不匹配或键不存在时, 尾部 `"NN"` 返回 `OK` 空操作, 否则报错; 保留原 TTL;
- `JSON.DEL`, `JSON.NUMINCRBY`, `JSON.ARRAPPEND`, `JSON.MSET`, `JSON.TYPE`, `JSON.STRLEN`, `JSON.ARRLEN`, `JSON.OBJLEN`: 保留既有键 TTL, 对非数值/非数组等类型错误返回清晰错误.

## 3. ATOM.EXEC 零拷贝原子批

- `extract_atom_exec_keys(json_batch)` 解析 `[[cmd, arg1, ...], ...]` 二维 JSON 数组, 校验命令元信息与标量参数并提取全部目标键供编排层锁与槽校验;
- `ATOM.EXEC` 拒绝同批出现重复目标键 (`duplicate key in batch`), 拒绝嵌套调用 `ATOM.EXEC`;
- 执行期基于 `&*parent_overlay` 构造嵌套 `TxOverlay`, 逐条经 `CommandEngine::execute_in_overlay` 执行; 任一条失败即直接丢弃嵌套 `TxOverlay` 实现零拷贝回滚, 全部成功才将子 `StorageBatch` 合入父 `TxOverlay`.
