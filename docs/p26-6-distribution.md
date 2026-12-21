# P26-6 原生构建、安装升级与发行

Windows x64 的交付物是单个 `ocd-vX.Y.Z-windows-x64.exe`。待 [P26](p26-windows-native-support.md) 的全部产品通过后开放正式发行。

## 1. 目标从源码贯通到打包

| 位置                                                                                            | 修改与验证                                                                                                                                                                                                                                                                                                                                                                                                                  |
| ----------------------------------------------------------------------------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| workspace、各 crate 的 `Cargo.toml`、`build.rs`                                                 | Windows x64 原生 runner 使用 `x86_64-pc-windows-msvc`、MSVC C++ 工具链和 Windows SDK。按[构建输入](references/single-binary.md)记录 Rust、Bun、LFS、CMake、汇编工具、Go、Bazel 和目标 CPU。逐项构建 SQLite、SHA2、AWS-LC、Xberg、Tesseract、Leptonica。排除仅 Unix 的依赖和链接参数，验证等价实现                                                                                                                           |
| `third_party/workerd` 与 `third_party/caddy`                                                    | 原生构建各自固定源码及必要补丁，先通过各自测试。验证 workerd 的 serve、二进制配置、CPU、Provider、Docker 通道，以及定制 Caddy 的 DNS 模块和三种本机连接。分别记录可执行文件版本、目标、构建身份与摘要                                                                                                                                                                                                                       |
| `scripts/{build-workerd,workerd-archive,caddy-archive}.ts`                                      | `win32/x64` 统一映射 `windows-x64`，识别 `workerd.exe`、`caddy.exe`。在授权更新两份 runtime lock 后校验目标、来源、归档及解压字节。拒绝错误平台、缺失或损坏输入。保留 macOS Intel 手动输入范围                                                                                                                                                                                                                              |
| runtime 资源加载与 [process.rs](../crates/runtime/src/process.rs)                               | 复用 digest 缓存和 [P26-1](p26-1-config-storage.md) 的发布操作，物化到受保护目录。校验 PE 架构、实际长度和内容，按 [P26-2](p26-2-process-ipc.md) 固定执行身份。并发启动只发布一次，已运行代次不受清理影响                                                                                                                                                                                                                   |
| [package-release.ts](../scripts/package-release.ts) 与 `verify-release-{package,executable}.ts` | 增加 Rust 映射，取 `<target>/release/ocd.exe`。按目标选用 PE 校验和依赖清单，拒绝错误架构、调试构建、额外运行库缺失、资源摘要漂移。如启用 Authenticode，在最终摘要前签名并加时间戳，用 [WinVerifyTrust](https://learn.microsoft.com/en-us/windows/win32/api/wintrust/nf-wintrust-winverifytrust) 核对信任结果与预期签名者，测试篡改与错误签名者。验签策略在安装和升级一致，生产启动保持离线。用同一份最终字节运行测试和组装 |

在无开发工具、无网络的干净系统上，只复制最终 exe 与用户配置，清空 PATH，按绝对路径调用。冷启动、正常重启、两实例并发、缓存被替换和被占用都要测。断言不下载、不解析 PATH、不要求 Node 或编译器，受损内容在执行前被拒绝，恢复后摘要正确。另验 `licenses`、`docs`、系统 Worker、Pyodide 和三份 OCR 语言数据。可选的外置 Chrome、Provider 和 Docker 环境沿用各自的安装约定。

## 2. 安装与项目 cf

安装器只落程序和收据，`ocd setup` 创建配置、登记和服务。离线手动安装可把已核验的发行文件放到 [P26-4](p26-4-system-services.md) 对应目录并命名为 `ocd.exe`，直接运行 setup。服务使用 `current_binary_path()` 的稳定绝对路径。系统模式拒绝用户可写的程序目录，不能把下载目录或更新暂存件注册成服务。缺收据不冒认程序所有权，沿用自管升级和卸载的收据检查。

1. 增加 `scripts/install.ps1`，与 `scripts/install.sh` 对照实现目标选择、稳定版本解析、预演和错误退出。显式请求系统安装时先验提权，目标目录见 [P26-4](p26-4-system-services.md)。精确匹配 tag、`release.json`、`SHA256SUMS`、文件名和字节数。先验证摘要，再运行暂存 exe 核对版本。拒绝降级、错误架构、同名异主文件及重解析点。
2. 在 [install_receipt.rs](../crates/service/src/install_receipt.rs) 扩展 `SELF_MANAGED_METHODS` 及对应测试，Windows 安装器写 `install.ps1`，保留 `manual` 和现有方法。沿用 schema，记录绝对安装路径、目标、来源、版本和时间。安装和收据各自原子发布，后者失败回收本次新增文件。重复安装不得接管另一种方法或包管理器路径。
3. [cf_launcher.rs](../crates/service/src/cf_launcher.rs) 用卷身份替代 `MetadataExt::dev`，从当前项目向上定位既定 npm 包的 JS 入口。仍核对版本、能力、实例或远端 target。直接给 Node 传参数数组、项目 cwd 和清理后的环境，避开 `.cmd` 和 shell。诊断、参数与错误不得包含令牌。
4. 将 `cli.rs` 的 `launch.exec` 和随后 `unreachable!` 改为可返回退出结果的接口。Unix 继续 exec，Windows 等待子进程并透传标准流和退出码。控制台中断只处理一次，超时回收子树。测试包含中文空格路径、字面引号、尾反斜杠、`&`、非零退出、Ctrl+C 和远端选择，核对实际子进程收到的参数与环境键。

## 3. 运行中升级与卸载

先在目标 NTFS 上用两份不同版本的测试 exe 做原型。验证[同卷替换并保留已打开句柄](https://learn.microsoft.com/en-us/windows-hardware/drivers/ddi/ntifs/ns-ntifs-_file_rename_information)对运行中映像、杀毒软件占用和当前 ACL 的实际行为。必须证明旧进程继续执行旧映像，新打开路径得到新版本。普通 rename 成功不能代替运行中测试。

- **准备**　在 [release_upgrade.rs](../crates/service/src/release_upgrade.rs) 与 [backups.rs](../crates/service/src/release_upgrade/backups.rs) 复用当前校验、备份和恢复入口。按安装路径串行化操作，不能持有 daemon 运行锁等待重启。验证收据、程序身份、全部注册配置、目标版本和摘要。dry-run 结束时磁盘和进程状态不变。
- **切换**　写同卷私有暂存件并刷新，运行原有 staged version 和实例预检。备份旧 exe 和收据。增加受保护的事务记录，因为 exe 与收据无法一次原子替换。只记阶段、相对文件名、摘要、原运行状态和安装身份。每次替换前持久化意图，完成后核验实际文件与 ACL，再推进阶段。恢复按两份文件实际摘要判定，未知组合保留现场并报错。
- **运行状态**　先替换 exe，再更新收据。原来运行且未指定 `--no-restart` 时调用相应 ServiceManager 重启，确认 daemon、原活动实例和流量恢复。已停实例保持停止。`--no-restart` 保持旧进程及启动 ID，后续正常重启使用新版本。不可把该参数解释为先停机再不启动。
- **回滚**　收据、重启或探活失败时停止本次新进程，恢复旧程序与收据，按原状态恢复并验证。失败返回非零，恢复失败保留备份和恢复入口。若新版本已执行不可逆数据迁移，禁止旧程序盲开新库，须在升级前验证可恢复的快照及恢复步骤。不得修改已发布迁移。
- **占用与自删除**　若平台无法直接替换当前 CLI，使用校验过的同版本私有副本执行收尾。通过继承控制端交付受限操作和原进程句柄，只接受匹配收据的安装位置。优先让原 CLI 等待副本完成并传播退出码。若必须等原 CLI 退出或重启系统才能切换，阻断发行。
- **卸载**　复用 `run_uninstall` 对已登记实例、purge 确认、package manager 和 dry-run 的检查。按 [服务停止顺序](p26-4-system-services.md) 删除本安装定义，再删除自管 exe 与收据。用额外进程核对安装文件确实消失。中途失败应可重试，不能残留可自启动的失效服务。

## 4. Gate、CI 和发行恢复

按 [P26-8](p26-8-windows-host.md) 增加应用清单、服务身份及无桌面环境测试。安装 CLI 与 daemon 可使用不同 cwd 和 PATH。另测版本更新后系统定义仍指向原安装路径，离线重启无需脚本。

1. 在 [gate.py](../test/gate.py) 隔离 `resource.getrusage`、`/dev/null` 和 Unix 临时目录假设。Windows 采集子进程 CPU 与清理结果，独立设置 TMP、TEMP、TMPDIR，使用 Cargo 报告的实际 exe 路径。保留超时、独占屏障、重复策略和失败退出码。同步 `test/test_gate.py`、`gate_cases.py`、`ci_scope.py` 与测试。
2. 调整 test-support 和 `test/install-lifecycle`，把假 shell 可执行文件换成可控原生 fixture。以真实性能停顿、进程被终止、锁占用、拒绝访问等触发同一产品断言。记录实际 discovery，比较 Unix 与 Windows 的产品用例集合。平台专用测试须给出对应关系，缺失或零用例视为失败。
3. 在 `.github/workflows/ci.yml` 增加受影响范围的 Windows 作业。服务、跨账号、Docker 和重启测试用隔离 runner。将 `release.yml`、`release-recovery.yml` 的 Windows 打包与包级 Gate 接入同一发布依赖，失败禁止 publish。恢复只复用符合相同 revision、锁和最终摘要的产物。
4. 同步 `assemble-release.ts`、`release-test-report.ts`、`release_upgrade.rs`、网站下载映射、`test/release-dry-run`、`test/release-tools.test.mjs` 和 [P25](p25-macos-code-signing-notarization.md) 涉及的数量断言。按[当前发行结构](references/releasing.md)扩成四个原生文件，连同清单、两份报告和校验和共八项。逐项回读核对，报告列出 Windows 实际测试与缺失项。

验收运行 `single-binary cf-cli daemon dashboard`，另跑收据、安装、升级、Gate 自测与发行 dry-run。覆盖首次安装、并发升级、每次写入前后强杀、校验失败、重启失败、恢复失败、活动与停止状态混合、禁重启和卸载。核对退出码、文件摘要、收据版本、服务定义、实例启动 ID 与已写入数据。成功后无多余备份或任务，失败后可按记录恢复。
