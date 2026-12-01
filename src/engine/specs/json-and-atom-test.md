# JSON 与 ATOM.EXEC 白盒测试

对应契约: [json-and-atom.md](./json-and-atom.md)

## 运行命令

```sh
cargo test --lib engine::
```

## 场景清单

| 场景名称 | 测试输入与前置条件 | 预期结果 |
| :--- | :--- | :--- |
| [W] `JSON.SET` 条件标志与 TTL 过期语义 | 对已存在/缺失键分别执行 `XE` 与 `NN` 标志写入, 并推进 `ManualClock` 验证 TTL | `XE` 遇已存在键报错, `NN` 遇缺失键返 Nil, 到期后自动失效 |
| [W] `JSONPath` 多字段投影与原地变更 | 执行 `$[*]['Name','Score','Tags']` 查询及 `JSON.NUMINCRBY`/`JSON.ARRAPPEND`/`JSON.DEL` | 扁平投影结果与各子路径原地修改, 删除语义精确匹配 |
| [W] `JSON.UPDATE` 条件更新与 `NN` 静默开关 | 构造版本条件匹配与失配两类场景, 分别测试无 `NN` 与带 `NN` 参数 | 条件匹配更新成功; 失配时无 `NN` 报错, 带 `NN` 静默返回 `OK` 并保留 TTL |
| [W] `DataType::Json` 类型隔离与 `ChunkedJson` 分块 | 用 `String` 命令读 `JSON` 键, 并读写超 `32 KiB` 的大 JSON 文档 | 跨类型访问返回 `WRONGTYPE`, 大文档经分块正常跨块读写 |
| [W] `ATOM.EXEC` 多文档原子提交与零拷贝回滚 | 构造全部成功以及末尾子命令失败的 `ATOM.EXEC` 事务批 | 全成功共同生效; 任一失败时前序子命令变更完全回滚且原 TTL 不受影响 |
| [W] `ATOM.EXEC` 重复键拒绝与动态键提取 | 传入含重复目标键或嵌套 `ATOM.EXEC` 的批, 并调用 `extract_atom_exec_keys` | 重复键与嵌套调用报错拒绝, 动态键提取精确覆盖全部目标键 |
