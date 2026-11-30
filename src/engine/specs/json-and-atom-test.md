# JSON 与 ATOM.EXEC 白盒测试

对应契约: [json-and-atom.md](./json-and-atom.md)

## 运行命令

```sh
rtk bypass cargo test --lib engine::
```

## 场景清单

| 用例编号 | 覆盖目标 | 预期断言 |
| :--- | :--- | :--- |
| `ENG-JSON-01` | `JSON.SET` `XE`/`NN` 与 TTL 过期 | `XE` 遇已存在键报错, `NN` 遇缺失键返 Nil, TTL 经 `ManualClock` 推进后过期 |
| `ENG-JSON-02` | `JSONPath` 投影与 `NUMINCRBY`/`ARRAPPEND`/`DEL` | `$[*]['Name','Score','Tags']` 多字段扁平投影与原地修改及删除准确 |
| `ENG-JSON-03` | `JSON.UPDATE` 乐观锁与 `NN` 标志 | 版本匹配更新成功, 失配时无 `NN` 报错, 带 `NN` 静默返回 `OK` |
| `ENG-JSON-04` | `DataType::Json` 与 `String` 隔离及 `ChunkedJson` | `GET` 读 `JSON` 键返 `WRONGTYPE`, `> 32 KiB` 文档可跨分块读写 |
| `ENG-ATOM-01` | `ATOM.EXEC` 多文档原子提交与零拷贝回滚 | 全部成功共同生效; 任一子命令条件失败时前序修改完全回滚且保留原 TTL |
| `ENG-ATOM-02` | `ATOM.EXEC` 重复键拒绝与动态键提取 | 同批重复键报错拒绝, `extract_atom_exec_keys` 精确提取全部命令目标键 |
