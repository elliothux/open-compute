# P26 Windows 原生支持

P26 在 Windows x64 上交付原生单文件 `ocd.exe`，保留既有产品、隔离、限额、恢复与 CLI 合同。核心运行时、Browser、真实 Containers、发行链路和干净 Hyper-V Windows 11 LTSC 虚拟机验收均已完成；Windows Authenticode 签名与首个正式版本后的 `install-lifecycle` 升级通道列为已接受限制。

## 目标

让同一个单文件发行模型原生运行于 Windows x64，不引入外部 runtime 目录、动态 VC++ 运行库依赖或降低威胁模型边界。普通用户与系统服务两种作用域均与 POSIX 版本共享相同的两级 TOML、SQLite、本地/S3 对象存储与 Worker API 语义。

## 关键决策

- **静态 CRT 与纯收件箱 DLL**：Rust 目标通过 `.cargo/config.toml` 与 `scripts/package-release.ts` 启用 `-C target-feature=+crt-static`，vendored `third_party/xberg-tesseract` 跟随 `crt-static` 选择 `/MT`；`workerd.exe` 在 `release_windows` 启用 `--features=static_link_msvcrt` 与 `+crt-static`。`scripts/pe-check.ts` 校验标准导入表与延迟加载表，禁止 `MSVCP140.dll`、`VCRUNTIME140.dll`、`VCRUNTIME140_1.dll` 等非收件箱依赖，仅允许 Windows 内置系统 DLL。
- **双作用域宿主与权限模型**：用户作用域数据根为 `%LOCALAPPDATA%\OpenCompute`，由按 SID 隔离的计划任务（`schtasks`，`IgnoreNew`、`PT0S`）运行；系统作用域数据根为 `%ProgramData%\OpenCompute`，由 SCM 服务 `OpenCompute` 以虚拟账户 `NT SERVICE\OpenCompute`（`UNRESTRICTED` SID）运行。`setup.rs` 在 `manager.enable` 后移交目录 ACL，仅授予 `SYSTEM`、`Administrators` 与服务 SID；控制管道通过 `CheckTokenMembership` 校验提权管理员身份。
- **内部 IPC 与最小 `unsafe` 边界**：workspace 保持 `unsafe_code = "forbid"`，`crates/win32-ipc` 作为最小受审计的 Win32 FFI 叶 crate（`unsafe_code = "deny"`）封装句柄复制、命名管道身份验证、SDDL 创建、`PIPE_REJECT_REMOTE_CLIENTS` 与 `SO_EXCLUSIVEADDRUSE` 独占套接字绑定。控制通道采用按作用域授权的命名管道，workerd 私有 HTTP 复用回环 mTLS（含 WebSocket/upgrade），Container Broker 命名管道采用 `PipeMode::Message`、4 KiB 写入分片与异步零长度 EOF 半关闭；Browser 经 `--remote-debugging-io-pipes` 双继承管道接管 `chrome-headless-shell`。
- **宿主约束与扩展协议**：`ocd.exe` 内嵌 `asInvoker` 与 `ws2:longPathAware` 清单；文件锁在专用锁文件 1 MiB 偏移处加非阻塞独占锁，避免与诊断正文冲突；子进程由 Job Object（关闭句柄即终止）和 `HANDLE_LIST` 继承白名单监管，线程 CPU 限额改用 `GetThreadTimes` 与受控线程句柄复制。HostExtension 支持单程序与多平台目标表清单，采用 `OCH1` / `OCPW` / `OCHW` 管道交接协议与 `DuplicateHandle` 复制数据端。
- **发行、CI 与运行中自删卸载**：`ci.yml` 增加 `windows-check`，`release.yml` 与 `scripts/assemble-release.ts` 扩展为四目标矩阵（新增 `windows-x64`，共 8 项资产），配套 `scripts/install.ps1`。`release_upgrade.rs` 在 Windows 检测到卸载目标是当前运行映像时，校验非重解析点后重命名为 `.ocd-old-<uuid>.exe` 并以回滚保护删除收据，再通过 `%SystemRoot%\System32\cmd.exe` 与 `PING.EXE`（零 `PATH` 查找）启动脱离进程延迟删除旧文件。

## 最终结果

- **核心运行时与产品**：Windows x64 完成 `daemon`、`single-binary`、`services-product`、`browser`（pin `chrome-headless-shell` `153.0.8010.12`）、`containers`（经 WSL2 `docker-oc` 命名管道 relay 访问 Linux Docker Engine）、`contract` 等产品 Gate 与核心 crate 单元测试。
- **workerd 补丁收口**：原基于 R27 的 Windows 补丁已合入 fork R28，覆盖命名管道 `kj-rs-io`、`Win32CpuClock`、句柄参数与扩展 Broker、静态 MSVC CRT 与 CPU 限额锁顺序修复；详情见 [workerd 路线](../workerd/README.md)。
- **干净虚拟机验收**：在无 VC++ 运行库、无开发工具、`LongPathsEnabled = 0` 的 Hyper-V Windows 11 Enterprise LTSC（`10.0.26100`）虚拟机完成验收：
  - Phase A 通过：`install.ps1 -System`、`setup --yes --system`、`NT SERVICE\OpenCompute`（`UNRESTRICTED`）、四处私有 ACL、管理命令及真实 Worker 部署调用全部成功。
  - Phase B 通过：系统重启后自动拉起服务、实例 ID 保持不变、Worker 持续可用、启停周期与离线 `doctor --system --json`（33 项检查，0 失败）通过、卸载后零残留进程。
  - Phase C 在提权 PowerShell Direct 下按预期命中用户模式提权守卫（退出码 `3`）。
- **静态检查与卸载修复**：静态 CRT 构建后 `ocd.exe`（11 个收件箱 DLL）、`workerd.exe`（10 个收件箱 DLL）和 `caddy.exe`（1 个收件箱 DLL）延迟加载表均为空；`release_upgrade::tests` 与 `contract` Gate 覆盖并验证了 Windows 运行中自删卸载与回滚逻辑。

## 已接受的限制

- **Windows Authenticode 签名**：尚未配置代码签名证书，列为 GA 前待办项；当前 release workflow 不配置占位证书秘密。
- **Windows `install-lifecycle` 升级通道**：首个 Windows 正式版本发布前不存在可对比的上一版 `ocd-vX.Y.Z-windows-x64.exe` 资产，`installEvidence` 目前仅覆盖 POSIX 五个环境；Windows 升级验证延至首个正式 Windows 版本发布后启用。
- **`F11-part2` Unix `ChildLease` 加固**：另案独立跟踪，不影响 P26 Windows 原生交付。
- **环境与上游边界**：物理机休眠/唤醒恢复未在 Hyper-V Gen2 虚拟机验证；非提权普通用户交互桌面会话的 `setup --yes` 待补验；上游 `mio-1.2.2` 的 `PipeMode::Message` `ERROR_MORE_DATA` 截断问题暂以 4 KiB 写入分片规避；`shared_ready()` 在路由表为空时返回 `200` 属于既有跨平台行为。
