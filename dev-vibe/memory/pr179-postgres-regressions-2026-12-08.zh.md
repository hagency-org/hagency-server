# PR #179 只读连接 PostgreSQL 回归

基于 PR 提交 `32bab330515507964ed04b13a0eb10e732c401d6`，在
`crates/db-runtime/tests/postgres.rs` 增加四项真实 PostgreSQL 回归：

- 成功读取复用相同 backend PID；保留已完成的 future 仍可借用唯一池连接。
- 同一物理连接交替执行只读查询和写事务；查询观察到已提交数据，普通路径的 session setting 和 session advisory lock 不泄漏到后续只读查询。
- SQL 完成后让 callback 超过 runtime operation deadline，独立验证客户端超时丢弃物理会话，而非依赖 PostgreSQL statement timeout。
- 先通过独立 observer 在 pg_stat_activity 中确认只读 pg_sleep 查询正在执行，再取消任务；确认旧会话及时关闭，并可借用不同 PID 的新连接。

超时和取消测试均通过独立 observer 等待旧 backend 从 pg_stat_activity 消失，再确认单连接池恢复可用。
读写测试使用连接自身的临时表，不写部署数据库，不依赖全局测试表。

## 本地验证

2026-12-08，在专用 PostgreSQL 18.1 临时实例、隔离数据库运行：

- `cargo test --locked -p hagency-db-runtime --features postgres-tests`：5 个单元测试、11 个 PostgreSQL 测试、1 个 compile-fail 文档测试全部通过，0 ignored。
- `cargo clippy --locked -p hagency-db-runtime --all-targets --features postgres-tests -- -D warnings`：通过。
- `cargo fmt --all -- --check`：通过。
- `git diff --check`：通过。

现有 CI quality job 已运行带 postgres-tests feature 的测试，无需修改工作流。
构建使用 workspace 正常 target_directory，未修改 Cargo home、target 或 TEMP/TMP。
