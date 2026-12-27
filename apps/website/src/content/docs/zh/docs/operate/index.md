---
title: "运行与运维"
description: "配置、监控、备份、升级和恢复一台 open-compute 主机。"
---

一个作用域内的 `ocd run` 进程可管理多个显式登记的实例。每个实例独占配置指定的数据目录、SQLite、对象权威和受监督的固定 workerd child；数据目录不得重叠。

## 日常操作

```sh
ocd instances
ocd status
ocd logs --follow
ocd restart
```

`ocd logs` 输出 daemon 最后 100 行日志，`--follow` 持续输出新行。Linux 读取作用域 unit 的 systemd journal。macOS 上 launchd 把 daemon 输出写入作用域根目录（`~/.open-compute` 或 `/var/lib/open-compute`）下的 `ocd.log`，目前不配置轮转。Windows 上 `ocd logs` 读取作用域根目录（`%LOCALAPPDATA%\OpenCompute` 或 `%ProgramData%\OpenCompute`）下的 `ocd.log`。

`ocd status` 报告所选 user/system 作用域的 daemon 存活状态。`ocd instances` 从控制 socket 读取实时实例状态；daemon 离线时才把显式清单项显示为 stopped。作用域锁仍被占用而控制 socket 不可用时会报错，不会误报 stopped。

使用 `ocd instance start|stop|restart <id-or-name>` 独立管理已登记实例，不改变其 `autostart` 意图。`status` 与 `instances` 只选择当前用户或显式 `--system` 作用域，不接受 `--instance` 或 `--config`。

登记多个实例后，实例级命令必须显式选择目标。例如用 `ocd --instance <id-or-name> dashboard` 打开 Dashboard。详见[实例](/zh/docs/ocd/instances/)和 [Dashboard](/zh/docs/ocd/dashboard/)。

`GET /health/live` 表示 daemon 进程存活，`GET /health/ready` 仅表示共享 daemon 入口已就绪，不汇总各实例健康状态。查看单个实例的就绪状态和组件详情，请使用 `ocd instances` 或带认证 Bearer 的实例端点 `GET /health/status`（位于 `<instance_id>.localhost`，见[健康检查](/zh/docs/ocd/health/)）。实例异常时先诊断再重启：

```sh
ocd doctor
ocd doctor --full
ocd capabilities --json
```

无参数 `ocd capabilities --json` 只在当前作用域恰好登记了一个实例时生效；未登记实例或登记了多个实例时，需显式传入 `--config <绝对路径>` 或 `--instance <id-or-name>`。`doctor --full` 会发生显式 mutation：执行 object-storage canary，并临时编译、启动和停止 runtime。

## 配置与数据

默认 setup 归当前用户所有，配置位于 `~/.open-compute/instances/default/compute.toml`（Windows：`%LOCALAPPDATA%\OpenCompute\instances\default\compute.toml`，注册为 per-user Task Scheduler 任务），并由显式 `[data].path` 指向旁边的 `data`。`ocd setup --system --yes` 是显式的 system 方案，配置位于 `/var/lib/open-compute/instances/default/compute.toml`（Windows：`%ProgramData%\OpenCompute\instances\default\compute.toml`，注册为 Windows SCM 服务 `NT SERVICE\OpenCompute`）。两者都把精确 config 登记进对应作用域的 `ocd.toml`；`instances/` 不是发现机制。root 未传 `--system` 会被拒绝。如需在不注册 OS 服务、不访问全局 registry 的前提下运行单个独立前台实例，见 [CLI Portable 独立模式](/zh/docs/cli/#portable-独立模式)。

secret 必须引用环境变量或 owner-only 文件，不能内联。Local object storage 是默认值；S3 是显式选择的替代 authority，不是 runtime fallback。

暴露 listener 或选择 S3 前阅读[平台配置](/zh/docs/ocd/configuration/)。公网 HTTPS 路由可由共享托管 [Gateway](/zh/docs/gateway/) 负责，或由自建[外部反向代理](/zh/docs/gateway/external-proxy/)转发至独立的纯租户 `[external_ingress]` 监听端口。本地原生扩展按实例登记，说明见[扩展](/zh/docs/extension/)。

## 备份、升级与恢复

备份是离线、经过认证的全平台 snapshot。停止实例后创建并验证 snapshot，并在全新 data directory 中演练恢复。**同版本快照恢复**与由 receipt 管理的 `ocd upgrade` 是两条不同路径：快照恢复始终要求使用同一正式版本的已验证二进制和全新数据目录。参见[备份与保留](/zh/docs/ocd/backup/)和[故障手册](/zh/docs/ocd/incidents/)。

### 升级前必读（v0.4.0 → v0.4.1）

运行 `ocd upgrade` 前先备份各实例的持久数据目录，并阅读 [v0.4.1 发布说明](https://github.com/elliothux/open-compute/blob/main/docs/releases/0.4.1.md#before-you-upgrade)：

1. **移除旧版 Durable Object 百分比键：** 检查每个活动实例 `compute.toml` 的 `[durable_objects]`，若存在 `disk_high_watermark_percent` 或 `disk_stop_writes_percent` 则先移除（v0.4.0 `ocd setup` 默认会写入这两个键；v0.4.1 拒绝它们，改用默认 10 GiB 降级 / 2 GiB 停止写入的可用空间预留，升级后可通过 `disk_degraded_free_bytes` 和 `disk_stop_writes_free_bytes` 按字节调整，见 [Durable Object 磁盘预留空间](/zh/docs/ocd/configuration/#durable-object-磁盘预留空间)）。移除旧键是存在时的必要步骤，**但不会让保留的可执行 Worker 版本兼容 v0.4.1**。
2. **保留 Worker 版本阻塞：** v0.4.1 变更了不可变 Worker loader schema（Loader 格式 2 → 3）。没有不兼容保留可执行 Worker 版本的实例（例如仅含 D1/KV 数据而无旧版保留 Worker 版本的实例）在预检通过后可原地升级；仅当 daemon 处于**运行中**时，v0.4.0 的 `ocd upgrade` 调用端才会在替换已安装二进制前拒绝保留的 v0.4.0（或更早如 0.3.0 / 0.2.x）可执行 Worker 版本。若 daemon 处于**已停止**状态，已发布的 v0.4.0 调用端会跳过目标兼容性预检：其 `--dry-run` 会在不替换二进制的情况下直接返回（因此可能误报成功），而随后的正式 `ocd upgrade` 仍可能在存在不兼容保留版本的情况下继续替换二进制（该问题仅在后续版本调用端修复，不影响已发布的 v0.4.0）。升级前请勿将停止态 v0.4.0 的 `--dry-run` 当作安全证明：应保持 daemon 运行以执行预检，或在替换二进制前先使用目标二进制对每个已登记实例执行目标端校验。
3. **预检拒绝后的保留与恢复：** 预检拒绝时保留原安装、配置和数据不动，不要为绕过检查而重置或删除旧数据。另行安装独立的全新 v0.4.1 实例，转移应用数据、重新部署 Worker 并验证后再切换流量。覆盖所有旧版本的同机保数据迁移流程计划在 [R5](https://github.com/elliothux/open-compute/blob/main/docs/r5-upgrade-reliability.md)（[#159](https://github.com/elliothux/open-compute/issues/159)）中交付。

确认满足上述条件后，对由 receipt 管理的安装先预览再执行升级：

```sh
ocd upgrade --dry-run
ocd upgrade
```

upgrade 会先下载并验证目标，再让 staged target binary 校验所有 active 已登记 config，并在只读 SQLite snapshot 上试跑 migration，之后才替换已安装 binary。binary 与 receipt 的 backup 会保留到 restart/readiness 成功；正常 restart 失败时自动恢复旧 release。如果中断留下 backup，后续 upgrade 会 fail closed，直到 operator 执行 `ocd upgrade --restore`。

upgrade 与 uninstall 处理所选 daemon 作用域中全部显式登记。已登记 config 缺失或无效会使 `ocd.toml` fail closed，并在替换 binary 前停止；清单故意不保存可供 fallback 的身份或数据副本。`ocd uninstall` 注销这些实例后删除 receipt-owned program；未显式 purge 时保留 config 与 data。

删除数据始终需要显式、不可逆的 purge：

```sh
ocd purge --instance <id> --dry-run
ocd purge --instance <id> --yes
ocd --config /exact/path/config.toml purge --yes
ocd uninstall --purge --yes
```

purge 只在所选作用域 daemon 离线时打印并验证完整计划；配置已变化、symlink、filesystem root/home、hard link 或特殊文件、daemon 仍持有作用域、与其他已登记实例共享或重叠的数据根都会被拒绝。Local objects 固定在实例数据根内，随该根删除；S3 authority 始终保留并提示手工处理。

在 Linux x86_64 同机 1 GiB cgroup 限额、约 4 小时 10 分钟稀疏流量（251 次请求）的对照测试中，v0.4.1（`workerd` R27）私有脏页由 96 MiB 变至 101 MiB（峰值 103 MiB）且无重启，而 v0.4.0 触及限额并使用 swap（[#201](https://github.com/elliothux/open-compute/issues/201)）；不声称已完成 8–16 小时压测。可选 Browser 配置见 [Browser Run](/zh/docs/browser-run/)。
