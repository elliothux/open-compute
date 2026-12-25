# 单二进制分发与部署

Open Compute 只有一种生产发行形式：按平台构建的单个 `ocd`（Windows 为 `ocd.exe`）可执行文件。正式发行包含四个原生目标：`darwin-arm64`、`linux-arm64`、`linux-x64` 和 `windows-x64`；`macOS Intel` 仅保留手动源码编译。当前 workerd 与 Caddy 的正式 pin、源码提交、archive/binary 摘要统一由 [`packages/runtime/workerd.lock.json`](../../packages/runtime/workerd.lock.json) 和 [`packages/runtime/caddy.lock.json`](../../packages/runtime/caddy.lock.json) 固定，fork 变更与 R28 发布记录见 [workerd 路线](../workerd/README.md)。

不发布 Rust crate，不提供“外部 workerd”“外部资源目录”或自动下载模式。`runtime.binary`、`runtime.lock_file`、`runtime.assets_dir` 均为未知配置项，启动前即拒绝。产品支持范围见[兼容矩阵](cloudflare-compatibility.md)。

## 内嵌内容

- 目标平台正式 pin 对应的 workerd gzip 与定制 Caddy binary（含 `dns.providers.opencompute`）；
- 平台无关 Pyodide bundle gzip（`share/pyodide/`，Git LFS）；
- 静态 Tesseract/Leptonica 与固定 `eng`、`chi_sim`、`chi_tra` tessdata 的确定性 gzip；
- 完整多平台 lock、Cap'n Proto 模板、系统 Worker JS、manifest、默认 TOML、许可证、运维手册与 SQL schema。

TS 源码、Bun、Node、Rolldown、用户 bundle、数据库、master key、S3 与凭据不打入二进制。许可证用 `ocd licenses` 查看；`ocd docs` 列出手册。可选 Browser Run 使用 operator 安装的 `chrome-headless-shell`（不嵌入 `ocd`），配置见[首次启动手册](runbooks/install-and-first-start.md)。

## 构建与打包

构建需要 Rust 1.100.1、Bun 1.3.14、Git LFS 与锁定依赖。每个目标嵌入自己的 archive，不能跨 OS/CPU 使用。macOS 文档解析保留完整功能，但解析子进程尚无可强制执行的内存硬上限；CPU、输入/输出、并发与超时继续生效。

### 正式四目标与 macOS Intel

四个正式目标（`darwin-arm64`、`linux-arm64`、`linux-x64`、`windows-x64`）由 annotated `vX.Y.Z` tag 触发 GitHub Actions 并行打包、验证并汇总 8 项资产（四个二进制、`release.json`、`test-report.html`、`test-report.json`、`SHA256SUMS`）；发布规则与失败处理见[发布流程](releasing.md)。`macOS Intel` 不进入官方 release 矩阵，维护者须在目标机按 lock 中的 `darwin-x64` 输入手动构建。

- **Linux 基线**：glibc 2.34（定义于 `scripts/glibc-baseline.ts`）。发布使用 `cargo zigbuild --target <triple>.2.34` 静态链接 libc++，打包与组装复查 `.gnu.version_r` 并禁止动态 `libstdc++.so`；`install.sh` 在下载前校验主机 glibc。
- **Windows 静态 CRT**：`.cargo/config.toml`、`scripts/package-release.ts` 与 `workerd` `release_windows` 均启用静态 MSVC CRT（`+crt-static` / `/MT`），vendored `third_party/xberg-tesseract` 跟随 `crt-static`；`ocd.exe` 内嵌 `asInvoker` 与 `ws2:longPathAware` 清单。`scripts/pe-check.ts` 拒绝任何非收件箱 VC++ 运行库导入（如 `MSVCP140.dll`、`VCRUNTIME140.dll`）与延迟加载依赖，无须预装 VC++ Redistributable。Windows 发行安装器为 `scripts/install.ps1`；Authenticode 签名与 Windows `install-lifecycle` 升级通道见 [P26 实现记录](../implemented/p26-windows-native-support.md#已接受的限制)。

### 本地准备与打包

下载与发行包装遵循根 [AGENTS.md](../../AGENTS.md#working-here) 授权规则。

```sh
git submodule update --init --depth 1 third_party/gitserver third_party/workerd
git lfs pull --include="share/pyodide/**,share/tessdata/**,share/xberg-tesseract-cache/**"
bun install --frozen-lockfile --ignore-scripts
eval "$(bun scripts/prepare-workerd.ts --dest "$PWD/.temp/runtime-inputs/workerd" --download)"
eval "$(bun scripts/prepare-caddy.ts --dest "$PWD/.temp/runtime-inputs/caddy" --download)"
bun run build && bun run check:generated
cargo build --locked --release -p open-compute-service --bin ocd
```

`prepare-{workerd,caddy}.ts` 仅在显式 `--download` 时获取 lock 固定的资产并校验摘要与版本；Cargo 要求 `OPEN_COMPUTE_BUILD_WORKERD_ARCHIVE` 与 `OPEN_COMPUTE_BUILD_CADDY` 指向同一正式 pin 的绝对路径。构建脚本核验目标、摘要、大小上限与 manifest 后将字节编入程序；生产启动不联网、不查 `PATH`。打包单文件可使用 `./scripts/package-release.sh --dest /abs/ocd --download`（Windows 上运行 `bun scripts/package-release.ts --dest <path.exe> --download`）。

## 运行契约

### 受管模式（用户 / 系统）

1. 将匹配平台的二进制安装到固定绝对路径（Unix 经 `scripts/install.sh`，Windows 经 `scripts/install.ps1`）。
2. 执行 `ocd setup --yes` 初始化用户作用域（`--system` 初始化系统作用域），生成 `ocd.toml`、监听与管理员凭据。
3. 执行 `ocd instance setup --config /abs/compute.toml --data-dir /abs/data --yes` 创建并登记实例。
4. 运行 `ocd run`（系统作用域用 `ocd --system run`）。Windows 用户作用域由按 SID 隔离的计划任务运行，系统作用域由 SCM 服务 `OpenCompute`（`NT SERVICE\OpenCompute`）运行。

`--help`、`--version`、`capabilities`、`docs`、`licenses`、`config init/check` 不物化 runtime。完整 `doctor --full` 需在服务停机时运行，持有数据目录排他锁。

### Portable 独立前台模式

`ocd portable --data-dir <abs> [--listen 127.0.0.1:0] [--lifetime-stdin]` 在 Linux、macOS 和 Windows 上以普通用户权限独占私有目录运行单个前台实例，无需安装、`setup` 或服务注册。它只绑定回环地址（`127.0.0.1` 或 `[::1]`），不启用 Gateway 或外部入站；通过直连探测后向 stdout 写出一行 JSON `ready` 事件。每次启动轮换 `run/keys/` 下的临时凭据，支持 `--lifetime-stdin` 管道 EOF 与信号统一优雅停机，详见 [P27 实现记录](../implemented/p27-portable.md)。

### 内部通信

- **Unix**：`<OCD_DIR>/run/<InstanceId>/`（0700）下使用 Unix socket：`ingress.sock`、`source.sock`、`bindings.sock`、`observability.sock`、`prepare.sock`。绝对 socket 路径不得超过 103 编码字节，超限在绑定与配置渲染前拒绝。
- **Windows**：CLI 与 daemon/实例控制采用按作用域与 SDDL 授权的命名管道（`PIPE_REJECT_REMOTE_CLIENTS`）；workerd 私有 HTTP 复用回环 mTLS（支持 WebSocket/upgrade）；Container Broker 与 HostExtension 经受限命名管道（`PipeMode::Message` 4 KiB 分片与异步零长度 EOF 半关闭）及句柄复制交接；Browser 使用双继承调试管道。

## 磁盘与进程

```text
ocd / ocd.exe
  ├─ OCD_DIR/cache/packages/<payload-sha256>/
  │    ├─ workerd / workerd.exe
  │    ├─ caddy / caddy.exe
  │    ├─ pyodide-bundle-cache/pyodide_*.capnp.bin
  │    └─ runtime/{workerd.lock.json,config.capnp,dist/...}
  ├─ INSTANCE_DIR/runtime/config.*           # 每实例编译配置、lease 与 staging
  ├─ INSTANCE_DIR/tessdata/<contract-sha256>/ # OCR 语言资产
  ├─ 每实例一个 workerd                       # 常驻、独立受监督
  ├─ 一个 caddy                              # Gateway 启用时常驻、受监督
  └─ ocd __document-parser-v1                 # 瞬时自派生解析子进程
```

共享包在持有 `OCD_DIR` 排他锁时通过同卷 staging 原子发布并复用；实例数据仍在 SQLite/DO 与 Local/S3 对象后端。Unix 子进程按 process group 监管与回收；Windows 子进程归入 Job Object（关闭句柄即终止）并通过 `HANDLE_LIST` 限制继承句柄。文档解析子进程复用同一 `ocd` 的隐藏模式，清空环境、独立工作目录并受资源预算约束；支持包不采集文档、pipe 或 stderr 正文。服务示例见 `examples/{systemd,launchd,container}`。

## 验收

`crates/service/tests/single_binary.rs`（及 `single_binary/portable.rs`）在隔离目录与空 `PATH` 下验证只读命令无物化、首启、锁、重启复用、Portable 并发隔离、孤儿恢复与损坏拒绝。设置 `OPEN_COMPUTE_TEST_OCD=/abs/ocd` 可直接验证正式发行文件；Linux 跨发行版烟测见 `test/distro-smoke/run.py`。任何平台未实际验证时，不得将其他平台的通过结果作为其证据。

相关实现记录：[P2-6 单二进制分发](../implemented/p2-6-single-binary-distribution.md)、[P26 Windows 原生支持](../implemented/p26-windows-native-support.md)、[P27 Portable 模式](../implemented/p27-portable.md)。
