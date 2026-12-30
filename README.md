# Firebird 数据库修复工具（fbrepair）

在 Windows 上自动修复损坏的 Firebird 2.5 数据库，例如出现下面这类错误时：

```
internal Firebird consistency check (can't continue after bugcheck)
```

单个 exe，内嵌 Firebird 2.5.8 引擎，不需要安装 Firebird，也不需要 SYSDBA 密码。给运维人员使用：选择数据库，点“开始修复”，看结果，决定是否启用。

下载：[Releases](https://github.com/cwangfr/fbrepair/releases) 中的 `FbRepair.exe`。

> **早期版本，尚未完成验收。** 还没有在真实的损坏数据库和大型数据库上充分验证，建议先用数据库的副本试一次。
> 结果为“部分修复”时，启用前请核对业务数据，并保留好原数据库。

## 修复过程

工具只读取原数据库，所有修复都在副本上进行。前一步的结果完整，就不做后一步：

1. 复制原数据库，对副本做完整备份，再恢复成新库。
2. 如果不完整，对副本执行 `gfix` 的 mend 和完整校验，再备份和恢复。
3. 如果仍有记录读不出来，从未经修补的副本中逐表、逐条抢救，跳过损坏的记录。

最后校验新库，并与原库比较各表的记录数和对象（索引、触发器、存储过程等），写入报告。

| 结果 | 命令行显示 | 含义 |
|---|---|---|
| 没有损坏 | `Healthy` | 没有发现损坏，不需要修复 |
| 修复完成 | `Fixed` | 只有索引损坏，已经重建，没有发现数据丢失 |
| 部分修复 | `Partial` | 得到了可以使用的新库，但有数据损坏或丢失，详见报告 |
| 修复失败 | `Failed` | 没有得到可用的新库，原数据库没有改动 |

报告和日志保存在数据库旁边的 `FbRepair-时间` 目录中。

只有在你确认后，才会启用新库。原数据库改名为 `名称.original-时间.fdb`，保留在原来的目录，不会删除。

## 使用

- 需要管理员权限。
- 先关闭使用该数据库的软件。
- 磁盘剩余空间至少为数据库大小的 4 倍再加 500 MB。

命令行版本（没有提供下载，需要自行构建）：

```
fbrepair-cli repair C:\data\shop.fdb            只修复，不启用
fbrepair-cli repair C:\data\shop.fdb --apply    修复并启用
```

退出码：0 没有损坏或修复完成，1 部分修复，2 失败或没有开始。

注意：`--apply` 不再询问，结果为“部分修复”时也会启用新库。

## 目前的限制

- 只面向 Firebird 2.5 的数据库。
- 事务页、系统表或文件头损坏时，通常无法修复。
- 指针页（记录一张表有哪些数据页的目录）损坏时，会在副本中重建目录，再取出其中的记录。数据页本身也损坏时，其中的记录无法找回，也无法准确计数。
- 事务页（记录每次修改是否已保存）损坏时，有些记录无法判断是否保存过。目录同时损坏时，这样的记录以及和它们在同一页上的记录不放入新库，报告会写明条数。
- 少数情况下（文件头较旧，同时后面的事务页损坏），没有保存过的新增、修改或删除可能进入新库。报告会提示核对，原文件始终保留。
- 目前在 Wine 和 Windows 10 上测试；Windows 7 和 Windows 11 尚未测试。

## 构建

在 Linux 上构建，只需要 Docker：

```bash
scripts/fetch-firebird.sh   # 下载官方 Firebird 2.5.8 嵌入式版本并校验
scripts/dev.sh build        # 生成 target/i686-pc-windows-gnu/release/ 下的 exe
scripts/dev.sh test         # Linux 测试
scripts/dev.sh test-win     # Windows 测试，用 Wine 运行
```

设计和实施计划见 [设计文档](2026-12-29-firebird-repair-tool-design.md) 和 [实施计划](2026-12-29-firebird-repair-tool-plan.md)。

## 许可证

本项目的代码使用 [MIT 许可证](LICENSE)。

构建出的 exe 内嵌 Firebird 引擎及其附带的运行库，它们不属于本项目，使用各自的许可证。Firebird 使用 IPL 和 IDPL，许可证原文在 `scripts/fetch-firebird.sh` 下载的文件中。本项目与 Firebird 项目没有隶属关系。
