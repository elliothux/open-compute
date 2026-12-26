# P28 平台后续能力

状态：**已完成（2026-12-26，`eb395f8`）**。P28.1–P28.5 已在 `dev` 交付，补齐显式 instance `.env` 输入、跨平台 operator logger 合同、Hybrid 运行时懒启动与空闲回收、Containers 应用主进程 stdout/stderr 日志采集，以及 Container Broker 资格探针崩溃恢复。P28.6（可嵌入 Container provider）保留为严格资格门槛，不引入双路径或自动回退。

## 目标与关键决策

- **显式输入与零进程环境污染**：instance `.env` 只接受显式 `instance.env_file` 或 `--env-file`，绝不自动探测当前工作目录或 `$HOME`；解析结果保存在零化 [`InstanceEnv`](../../crates/service/src/config_load.rs) 中，全流程不调用 `std::env::set_var`，保证单 daemon 多实例隔离。
- **单一 operator 日志权威与边界分离**：[`operator_log.rs`](../../crates/service/src/operator_log.rs) 统一 Linux/macOS/Windows 的 daemon、service 与 instance 生命周期日志格式、脱敏与原子轮转，与保存租户请求和 Worker 控制台输出的 `[observability]` 严格分离。
- **常驻 Hybrid 默认不变、按需懒启动可选**：`runtime.startup_mode` 默认保持 `eager`，显式配置 `lazy` 时启动阶段仍校验内嵌 runtime 二进制并停在 `SupervisorState::Dormant`，首个请求或到期后台任务经单飞 `ensure_started` 拉起唯一代际，不弱化重启预算、隔离或崩溃恢复合同。
- **有界采集与身份证明清理**：Container 主进程日志复用 Docker 轮转 `json-file` 与有界 8 字节多路复用解帧器，经 [`Redactor`](../../crates/core/src/redact.rs) 清理后进入既有 [`ObservabilityService`](../../crates/service/src/observability.rs)；Broker 资格探针采用先写盘 `fsync` 的 `probe-pending-*` 日志与可信标签证明，仅在精确身份核验通过后强制删除并确认 `404` 不存在。

## 最终结果

### 1. 显式 instance `.env` 输入（P28.1）

- **配置与 CLI 入口**：[`InstanceMetadataConfig`](../../crates/core/src/config.rs) 新增 `instance.env_file`（相对路径相对配置文件目录解析，拒绝 `~`/`$HOME`/`%USERPROFILE%` 与 NUL 字节）；[`Cli`](../../crates/service/src/cli/model.rs) 新增全局 `--env-file`（与 `container-broker`、`portable`、`caddy`、`setup` 互斥）；同步更新 [`share/default-config.toml`](../../share/default-config.toml)。
- **安全读取与隔离**：[`config_load.rs`](../../crates/service/src/config_load.rs) 以无符号链接跟随（Unix `O_NOFOLLOW`）读取常规 UTF-8 文件，校验 Unix 精确 `0600` 权限（Windows 校验私有 ACL），限制单文件 `64 KiB` 与最多 `512` 条键值对；键解析按 instance `.env` 优先于继承进程环境，值自动注册至 runtime 与 operator [`Redactor`](../../crates/service/src/operator_log.rs)，覆盖认证令牌、对象存储与制品凭据加载。

### 2. 跨平台 operator logger 合同（P28.2）

- **配置合同**：[`LoggingConfig`](../../crates/core/src/config.rs)（`[logging]`）定义 `level`（`error`/`warn`/`info`/`debug`/`trace`，默认 `info`）、`format`（`json`/`text`，默认 `json`）、`max_file_bytes`（`1 KiB`–`256 MiB`，默认 `10 MiB`）与 `max_rotated_files`（`0`–`50`，默认 `5`），并写入 [`share/default-config.toml`](../../share/default-config.toml)。
- **脱敏与原子轮转**：[`operator_log.rs`](../../crates/service/src/operator_log.rs) 对每条事件施加 `64 KiB` 缓冲上限，输出前统一经全局 `Redactor` 脱敏，再以私有权限（Unix `0600`、Windows 私有 ACL、拒绝 symlink）写入并原子轮转 `<OCD_DIR>/ocd.log`（保留 `ocd.log.1`..`ocd.log.N`），同时去重镜像到 `stderr`；[`ocd.rs`](../../crates/service/src/bin/ocd.rs) 与服务管理路径接入同一初始化入口。

### 3. Hybrid 运行时懒启动与空闲回收（P28.3）

- **配置与状态机**：[`RuntimeConfig`](../../crates/core/src/config/runtime_products.rs) 新增 `startup_mode`（`WorkerStartupMode::{Eager, Lazy}`，默认 `eager`）与可选 `idle_shutdown_ms`（`100 ms`–`24 h`，仅允许搭配 `startup_mode = "lazy"`）；[`SupervisorState`](../../crates/runtime/src/supervisor/state.rs) 新增 `Dormant`（`DORMANT`）。
- **单飞唤醒、在途保护与失败语义**：[`WorkerdSupervisor::ensure_started`](../../crates/runtime/src/supervisor/mod.rs) 将休眠或启动期间的并发调用合并到单次拉起，并返回持有 `ActiveWorkGuard` 的租约 [`WorkerdEndpoint`](../../crates/runtime/src/supervisor/state.rs)，防止在途请求或后台任务期间触发空闲休眠或排空；空闲计时在所有在途工作释放后平滑回落到 `Dormant`。首请求拉起失败沿 [`runtime_bridge/transport.rs`](../../crates/service/src/runtime_bridge/transport.rs) 确定性返回 HTTP `503`（`RUNTIME_UNAVAILABLE`），并保留既有的重启退避预算与崩溃隔离状态。新增集成与状态机测试 [`lazy_startup.rs`](../../crates/runtime/tests/supervisor/lazy_startup.rs) 与 [`p28_lazy_runtime.rs`](../../crates/service/tests/p28_lazy_runtime.rs)。

### 4. Containers 应用主进程 stdout/stderr 日志采集（P28.4）

- **受控 Engine 日志配置**：[`container_broker/policy.rs`](../../crates/service/src/container_broker/policy.rs) 在应用容器 `observability.logs.enabled = true` 时启用受控轮转 Docker `json-file`（`max-size=4m`、`max-file=2`），否则维持 `LogConfig.Type = none`；inspect 校验同步核对实际日志配置。
- **有界解帧与 Observability 接入**：[`container_broker/logs.rs`](../../crates/service/src/container_broker/logs.rs) 与 [`server/logs.rs`](../../crates/service/src/container_broker/server/logs.rs) 实现 Docker 8 字节多路复用 stdout/stderr 解帧器，施加单次读取超时 `10 s`、默认/最大字节 `256 KiB`/`512 KiB`、默认/最大行数 `512`/`1,024` 与单行 `16 KiB` 截断上限（安全修剪 UTF-8 尾字节）。[`containers/logs.rs`](../../crates/service/src/containers/logs.rs) 按时间戳与消息摘要维护去重游标，调用 [`ObservabilityService::ingest_container_logs`](../../crates/service/src/observability.rs) 叠加版本密钥脱敏后落盘并扇出至 Live/Script Tail。

### 5. Container Broker 资格探针崩溃恢复（P28.5）

- **创建前持久日志与标签证明**：[`container_broker/journal.rs`](../../crates/service/src/container_broker/journal.rs) 在调用 Docker create 前于 Broker `state_dir` 原子写入并 `fsync` `probe-pending-<probe_id>`（单条上限 `8 KiB`，最多 `64` 条），记录 `broker_id`、角色（`resource`/`sidecar`）、容器名、镜像摘要、资源规格与 helper volume；[`engine/resources.rs`](../../crates/service/src/container_broker/engine/resources.rs) 与 [`engine/sidecar.rs`](../../crates/service/src/container_broker/engine/sidecar.rs) 为两类探针写入可信标签 `dev.open-compute.qualification.{probe,role,broker}`。
- **启动与未知创建对账**：[`server/recovery.rs`](../../crates/service/src/container_broker/server/recovery.rs) 在 Broker 启动及 create 响应未知时自动对账所有 `probe-pending-*` 记录：逐项核验容器名、镜像摘要、三项可信标签与资源/网络约束后执行 `DELETE ?force=true`，并按名称与 Docker ID 双重确认 `404` 不存在后才清除日志。业务 execution lease 的持久 fencing 保持独立，覆盖测试见 [`probe_recovery.rs`](../../crates/service/src/container_broker/tests/probe_recovery.rs)。

## 已接受的限制与转交归属

- **P28.6（可嵌入 Container provider）**：保留为严格资格门槛。在可嵌入 provider 对同一私有子集证明等价的资源硬限制、离线分发与生命周期恢复前，继续仅使用 operator-owned Container Broker，不引入双路径或自动回退。
- **宿主实机验证边界**：Container Broker 的完整真实 rootful Docker Engine 资格、主进程日志实机流转与探针崩溃恢复演练仍归属具备合格 Linux Docker Engine 的独立宿主 Gate。
- **已转交与历史边界**：Python 构建桥接、Flask 流式上下文与旧配置迁移提示已由 [I202](i202-cf-python-and-docs.md) 归档；Python 应用库、Rust/Wasm、跨脚本 DO/Workflow 与 64 MiB 部署限制已由 [I203](i203-worker-languages.md) 归档。`instance.env_file` 只针对 instance 配置，应用项目 dotenv 与 CLI 凭据文件继续由官方 cf（[P20](p20-cf-cli-migration.md)）负责。workerd compatibility authority 已由 [R3](r3-workerd-compatibility-authority.md) 归档，[P25 macOS 签名](../p25-macos-code-signing-notarization.md) 保持独立轨道，90% 行覆盖率门槛按 [测试说明](../references/testing.md) 执行。
