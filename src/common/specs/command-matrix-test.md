# common: 命令支持矩阵白盒测试说明

本文件对应 [command-matrix.md](./command-matrix.md), 覆盖全仓命令注册表一致性, 已裁剪命令拦截与 `COMMAND` 元数据返回校验.

## 1. 测试代码位置与运行命令

- **代码位置**: `src/common/command.rs` 底部 `#[cfg(test)] mod tests`, 及对应 `engine` / `server` 分发单测.
- **按需执行命令**:

```sh
cargo test --lib common::command
```

## 2. 测试场景清单

| 场景名称 | 测试输入与前置条件 | 预期结果 |
| :--- | :--- | :--- |
| `[W] 全仓注册命令唯一性与大小写规范` | 遍历 `all_commands()` 校验全部已注册命令名 | 命令名全大写, 无重复项, 与 `command_count()` 一致 |
| `[W] 已裁剪僵尸命令家族拦截校验` | 查询 `MULTI`/`EXEC`/`BLPOP`/`SINTER`/`PFADD`/`GEOADD`/`PSUBSCRIBE`/`ACL` | `lookup` 均返回 `None`, 确保裁剪红线不被破坏 |
| `[W] `COMMAND COUNT` 与 `COMMAND INFO` 对齐注册表` | 服务端启动后执行 `COMMAND COUNT` 与 `COMMAND INFO` | 返回数量与 `command_count()` 一致, 元数据与矩阵对齐 |
