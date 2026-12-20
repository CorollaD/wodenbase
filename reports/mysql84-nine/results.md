# 九项 MySQL 8.4 兼容性改进验收

2026-12-20 · `codex/mysql84-compat-nine` · 基线 `cbadf18b` · [改进方案与测试计划](plan.md)

## 验收结果

| 范围 | 结果 | 证据 |
|---|---|---|
| 目标 9 项 | 复核基线 0/9，本次 9/9 PASS | [严格报告](output/nine/report.md) · [原始数据](output/nine/report.json) |
| 历史 31 项 | 基线 2/31，本次 11/31 PASS。新增通过恰为 9 项，TX_04、ADV_25 持续通过 | [严格报告](output/review/report.md) · [原始数据](output/review/report.json) |
| 相邻用例 | 130/130 PASS。覆盖协议、会话、SQL、日志和运维，和 31 项不重叠 | [严格报告](output/adjacent/report.md) |
| 补充驱动对照 | 两端均通过，覆盖协议、日志位点、数据和执行计划 | [补测结果](output/probes.json) |
| Rust 回归 | nextest 466/466 通过，含 7 个新增测试 | [测试清单](output/rust.txt) |
| 代码检查 | cargo fmt --all -- --check、git diff --check 均通过 | 在新 worktree 执行 |

本地结果目录由回归脚本生成。9 项包含于历史 31 项。此次差分共 161 个不同 ID，没有跳过、基准失败或清理错误。其余 20 项保留严格 FAIL，未修改外部测试用例及评分。未跑完整 850 项或整个 Rust 测试库，不能据此给出新的全量通过率。

## 实现与实测

| ID | 变更与源码 | 本次观测 |
|---|---|---|
| PRT_03 | [参数域推导](../../src/engine/executor/prepared_numeric/parameters.rs) 和 [PREPARE 绑定](../../src/engine/executor/prepared_numeric.rs) 保留双占位符算术的浮点类型，避免扩展到未推导参数和整数除法 | 同一二进制游标执行整数、浮点、NULL、再绑定，结果为 42、2、NULL、42，类型码恒为 5。大整数 DIV 和普通整数加法均精确保留 9007199254740993。 |
| PRT_19 | [握手与换用户](../../src/mysql/session.rs) 保存实际压缩状态，[会话状态](../../src/engine/system.rs) 统一精确匹配及完整列表 | 压缩与普通连接重置前后均为 ON/OFF，64 KiB 往返成功。PFS 会话状态一致，全局不展示。 |
| SES_36 | [会话诊断](../../src/engine/api.rs) 在 max_error_count 截断前按 sql_notes 过滤 Note | 0→1→0 切换，OK 包与 SHOW WARNINGS 计数同步为 0→1→0，普通 Warning 和 Error 保留。 |
| SQL_106 | [表达式字符集](../../src/engine/expr.rs) 与 [类型推导](../../src/engine/expr_type.rs) 让 QUOTE 二进制入参使用连接字符集 | 原转义内容相同，客户端得到 str。QUOTE(NULL) 仍为文本 NULL，latin1 输入保留原字符集。 |
| SQL_109 | 同上，CHARSET/COLLATION 描述名称使用系统文本字符集 | 在默认 utf8mb4 结果设置下，名称的协议排序规则编号为 255，直接二进制字面量仍为 63。 |
| SEC_17 | [权限错误映射](../../src/engine/executor/dispatch.rs) 表级委派失败返回 1142，沿用原鉴权条件 | 1142/42000，接收者授权未变。授予 GRANT OPTION 后可合法转授。 |
| OPS_08 | [TREE 渲染](../../src/engine/executor/select/explain.rs) 保留持有实测数据的投影节点。融合子节点只显示归属 | 点查命中、未命中、范围查询分别得到 1、0、3 行，均有实际时间和一次循环，JSON 执行总行数一致。 |
| OPS_37 | [管理语法](../../src/parser/manual.rs) 将 TABLE 与 TABLES 接入相同执行路径 | 单表、多表、带库名和 LOCAL 表达成功。缺少全局 RELOAD 时，单数和复数形式均返回 1227。这个错误映射也适用于其他共用全局 RELOAD 检查的操作。沿用本地全局刷脏页语义，不提供按表物理刷盘保证。 |
| OPS_41 | [解析](../../src/parser/manual.rs)、[DDL 日志入口](../../src/engine/executor/mod.rs) 和 [执行保护](../../src/engine/executor/dispatch.rs) 共同处理 LOCAL/NO_WRITE_TO_BINLOG | 多表、直方图创建及删除、PREPARE/EXECUTE、缺表诊断均未推进位点。后续普通 ANALYZE 推进位点，sql_log_bin=0 时不推进。先前事务仍按规则隐式提交。 |

## 测试隔离与边界

- 首次用 cargo test 在同一进程并行跑扩展集，28 个用例失败。独立重跑 28 个均通过。另一次包含 RELOAD 校验的并行试跑出现 27 个失败。两个数字来自不同运行，不能相加。
- 缩小到一个持久化变量测试、一个默认值测试、一个点查测试后，即使串行也能重现后两个失败。前序测试用 SET PERSIST 把进程的 autocommit 改为 0，导致后续测试不同会话间的 INSERT 不可见。两个测试现在将当前全局值写入各自临时目录，保留原有持久化和重置断言。未改变数据库的 SET PERSIST 语义。
- 修正后，[同进程串行复跑 30 项](output/shared-process.txt) 中有 29 项通过，剩余一项是 LOB 存储测试。单独按顺序运行 wb_lob_compression_runtime_tunable、m5_compression_with_shrink_and_extent 可复现第二项失败。前者设置全局 LOB 压缩，后者尝试通过环境变量配置 LOB 收缩。拆为[前 29 项和独立 LOB 测试](output/serial.txt) 后均通过。本次未改动 LOB 存储和测试。完整扩展集采用仓库配置的 nextest 进程隔离。HTTP 策略和最大包长等其他进程级共享状态仍应使用隔离运行，不声称任意测试组合可以安全地共享全局环境。
- FLUSH TABLE 使用 Wodenbase 现有全局刷新策略。此次未扩展为按表刷盘，也未调整事务默认值、间隙锁、在线 DDL 或 binlog 格式范围。

## 复现

使用两个独立且无其他写入的临时实例，MySQL 8.4.13 开 GTID，双方启用 ROW/FULL 日志。Wodenbase 为当前 worktree 的 dev 构建，使用回环地址、空数据目录、`--log-bin --server-id 902`。测试账号可管理临时库、用户和日志。mysql-compatible v0.2.0 配置使用 127.0.0.1 的两个不同端口，密码从环境变量读取，read_timeout=8、innodb_lock_wait_timeout=1。客户端为 PyMySQL 1.2.4、Connector/Python 9.7.0 和 mysqlbinlog 8.4.9。

从 worktree 根目录运行，先完成构建并启动上述实例。将 mysql-compatible 虚拟环境和 MySQL 8.4 客户端加入 PATH，传入本机配置文件和新的输出目录。

```bash
CARGO_PROFILE_DEV_DEBUG=0 cargo build --locked --bin wodenbase
CARGO_PROFILE_DEV_DEBUG=0 cargo nextest run --locked -p wodenbase --lib --test-threads=6 --no-fail-fast audit1022_binlog_commands_require_distinct_privileges mysql84_compat prepared_numeric:: mysql80_compat_auth:: mysql80_compat_set:: mysql80_compat_binlog_multi:: string_func_edge:: string_binary_kernel:: string_collation:: charset_collation:: expression_contract:: explain_analyze status_counters:: parses_analyze admin_grammar compression_ show_warnings sql_notes
python reports/mysql84-nine/run.py /path/to/lab.toml /path/to/new-output
```

[差分入口](run.py) 保留框架原始判定，并检查 9 项、之前通过的两项及相邻用例。[驱动补测](verify.py) 在单独的随机库中运行，最后清理。本地原始结果位于 output 目录，按仓库规则未纳入版本控制。运行脚本可重新生成差分结果，Rust 运行记录需另行重定向。
