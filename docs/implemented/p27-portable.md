# P27 Portable 独立运行模式

P27（[#220](https://github.com/elliothux/open-compute/issues/220)）让同一个正式 `ocd` 二进制在 Linux、macOS 和 Windows 上以普通用户权限独立运行单个前台实例，无需安装、`setup`、全局 daemon 或服务注册。所有实现与真实二进制验证均已落地。

## 目标

为 sidecar、嵌入式宿主和临时隔离环境提供零全局状态的 `ocd` 启动模式。单个进程独占一个私有目录，重启保留数据与实例 ID，退出后不留运行期凭据或残留子进程。

## 关键决策

- **唯一命令行入口**：新增 `Command::Portable`，命令形式为 `ocd portable --data-dir <abs> [--listen 127.0.0.1:0] [--lifetime-stdin]`。在 `cli.rs` 中早于全局依赖装配与更新检查分派，拒绝 `--system`、`--instance`、`--config` 及任何受管根路径。
- **回环单监听与就绪事件**：`--listen` 仅接受 `127.0.0.1:<port>` 或 `[::1]:<port>`（默认 `127.0.0.1:0`），拒绝域名、通配和非回环地址。单一监听同时承载管理 API 与 Worker 路由；只有通过直连无代理的 `accounts/<instanceId>` 与 `open-compute/capabilities` 探测后，才向 stdout 写出一行 UTF-8 JSON `ready` 事件（上限 4 KiB），诊断走 stderr。
- **隔离私有根与恢复状态机**：根内固定为 `portable.json`、`ocd.lock`、`compute.toml`、`data/`、`extensions/`、`cache/`、`run/`、`tmp/`。启动先校验根身份与锁，再绑定监听并初始化存储；首次初始化经 `.portable-init.tmp` 暂存与原子替换推进 `initializing` → `initialized` 状态机，中断后可安全续建。重开使用 WAL 感知检查（`inspect_control_db_wal_aware`），校验未 checkpoint 的 SQLite `instance_id` 与 `portable.json` 一致，拒绝不兼容版本、损坏或越界配置。
- **临时凭据轮换与守卫清理**：复用 `generate_distinct_tokens`，每次启动在 `run/keys/` 轮换独立的 `admin.token`、`deployer.token` 与 `read-only.token`，不进入 argv、`ready`、GET 或日志。`EphemeralRunGuard` 仅在原子重命名发布后（`on_publish` 回调）登记已发布令牌，未武装前失败不会误删既有令牌；停机时清理已发布令牌与启动校验后武装的 allowlist Unix socket，再释放根锁。
- **统一生命周期取消**：默认不读取 stdin；显式启用 `--lifetime-stdin` 时仅接受独占管道（拒绝终端和普通文件），且不继承给子进程。管道 EOF、SIGTERM、Ctrl+C、Windows 控制事件与实例不可恢复失败统一汇入同一优雅停机流程（停止接收、限时排空、回收子树、关闭存储、清理凭据、释放根锁）。

## 最终结果

- 生产代码位于 `crates/service/src/run/portable/`（`mod.rs`、`config.rs`、`root.rs`、`ready.rs`、`stdin_watch.rs`、`tests.rs`），并在 `cli.rs` 独立分派，不读取或修改全局登记表、收据及更新缓存。
- 单元测试覆盖 `portable.json` 状态机、`.portable-init.tmp` 续建、WAL 感知重开、未武装守卫清理、越界配置与未来 schema 拒绝。
- 集成测试位于 `crates/service/tests/single_binary/portable.rs`（加入 `single-binary` Gate）和 `crates/service/tests/p0_1_gate/portable_daemon_isolation.rs`，验证无安装启动、与受管 daemon 及多根并发隔离、重复启动拒绝、D1/KV/R2 产品部署与重开持久性、令牌轮换、管道 EOF 与强杀恢复。

## 已接受的限制

- **仅回环入站**：不启用 Gateway、公开监听或外部 ingress；Worker 出站仍沿用既有策略。
- **Unix socket 路径上限**：内部 Unix socket 绝对路径受 103 编码字节限制，超长根目录在绑定与锁之前拒绝，不回退到系统临时目录。
- **扩展静态声明**：HostExtension 需在停机时放入 `extensions/` 并在 `compute.toml` 显式声明，上传的 Worker 不能自行安装原生程序。
