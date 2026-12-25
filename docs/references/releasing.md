# 版本与发布流程

本页定义正式发布和恢复流程；构建输入、单文件布局与平台限制见[单二进制分发](single-binary.md)。
执行授权遵循根 [AGENTS.md](../../AGENTS.md#working-here)：先完成已授权的本地准备，
尚未授权的打包、上传、发布或部署再请求确认。说明 source revision、目标平台、精确 workerd pin、
目标位置、网络/权限影响和排除的无关改动；同一范围的已有授权不重复询问。
发布前按 [Day1 迁移规则](../../AGENTS.md#invariants)核对已发布 SQL 的文件名、顺序与字节，资格检查拒绝漂移。

open-compute 只发布标准稳定版本和四个正式平台的原生单文件 `ocd`。版本使用不带预发布或构建后缀的
SemVer：Cargo 版本写作 `X.Y.Z`，Git tag 写作 `vX.Y.Z`。不使用 `alpha`、`beta`、`rc`、
`alpha.1` 或浮动的 nightly 版本。

GitHub Releases 是公开二进制的唯一权威来源。每个 release 固定包含：

- `ocd-vX.Y.Z-darwin-arm64`；
- `ocd-vX.Y.Z-linux-arm64`；
- `ocd-vX.Y.Z-linux-x64`；
- `ocd-vX.Y.Z-windows-x64.exe`；
- `release.json`：版本、Git revision、正式 workerd pin/lock 摘要和逐目标文件身份；
- `test-report.html` 与 `test-report.json`：带 open-compute 品牌的详细资格报告与机器可读指标；
- `SHA256SUMS`：四个二进制、`release.json` 和两份测试报告的 SHA-256。

macOS Intel 不提供官方二进制、CI package 或 GitHub Release asset。需要在目标机器上使用自己的
Rust/Bun/Bazel 工具链，从源码手动编译，并显式提供与正式 lock 匹配的 workerd 输入；该路径不属于正式发布资格。
Windows Authenticode 签名仍为 GA 前待办项（见 [P26](../implemented/p26-windows-native-support.md)），当前 workflow 不配置占位证书秘密。

不发布 Rust crate、sidecar 布局、外部 workerd、安装器或自动更新通道。npm 发布仅限
`@open-compute/sdk` 一个 public scoped package，且只使用 `NPM_ACCESS_TOKEN` secret
作为 registry 凭据；该 token 存放于 GitHub Actions secrets，不进入仓库、镜像或本机文件。
npm provenance（OIDC trusted publishing）在当前 token 流程下不可用，这是接受的限制；
切换到 trusted publishing 是后续工作。
`open-compute.dev` 可以提供人类可读的下载入口，但必须链接到上述不可变 GitHub Release assets，
不能维护第二套可独立替换的二进制镜像。

构建 job 的 `lfs: true` 只检出 Pyodide/OCR 等保留输入。setup action 从 workerd 与 Caddy lock 指定的 GitHub Release
显式下载宿主 asset，校验 archive/binary digest、版本与 Caddy module；不下载 stock runtime。更新任一原生依赖须先在其独立
submodule 仓库构建并发布四目标 Release，再同步 gitlink、lock 和验证证据。生产分发仍只包含每个平台的 `ocd`。
两个依赖仓库均由手动 `workflow_dispatch` 输入不可变 release tag；workflow 在同一次 run 中测试、构建四目标、生成
`SHA256SUMS` 并发布。workerd 不再保留 daily 或 push 自动构建，避免重复的长时间编译。

## 三条工作流

`.github/workflows/ci.yml` 只在 `main` push 和以 `main` 为 base 的 pull request 上执行静态资格：
所有变更先在同一个只读 `failfast` job 中完成路径分类、`sourceDigest` 和 release-tool contracts；通过后再按路径选择
runtime/tooling build 与 typecheck、快速 JS/Python 测试、format、clippy、no-default-features、
Rust 1.100.1 workspace/all-targets check、production hygiene、metadata 和依赖边界。普通 CI 不执行完整
workspace Gate、coverage 或发行打包。
full scope 将 core checks、Clippy 与 production executable hygiene 分成三个并行 matrix leg；每个 Cargo leg
都先执行完整 `bun run build`，汇总 `ci` 只有在三者全部成功后才通过。
只修改 release/recovery workflow、本地 Docker release 诊断、release assembler/test 和随附文档时使用 `release-tooling`
scope，只执行 TypeScript、format、文档与 release contract；修改 `ci.yml`、共享 setup action、Rust/runtime
或未明确归属的路径仍执行 full scope。baseline 只有 `sourceDigest` 字段变化时是随附身份更新，不会单独扩大
owning change 的 scope；若它作为修复提交单独 push，分类器会回溯到上一次 baseline revision，并对期间所有
owning files 重新分类。baseline 任何其他字段变化或无法证明来源时仍 fail closed 到 full scope。文档与 frontend
混合时执行对应 frontend build 和文档检查，不为此启动 Rust。
release PR 复用其 main head 已通过的 push check，不再重复执行相同检查；tag 触发的 release workflow
会校验 release merge commit 对应的 main source commit 已通过该 pre-check。各 PR 与分支使用独立
concurrency group，取消过期运行；汇总 job `ci` 是 `release` 分支的 required check。
`main` 是无分支保护的开发分支，`release` 是受保护的版本发布分支；默认分支仍为 `main`。

`.github/workflows/release.yml` 的手动入口验证指定完整 commit 的 Linux x64、macOS ARM64 或 Windows x64 候选。
Linux x64 和 Windows x64 入口复用同 commit 的 main CI 中已成功构建的 amd64 镜像。
macOS 入口先在 `container-images.yml` 的手动入口为同一候选构建原生 ARM64 镜像。
两个手动 run 使用同一工作流 revision，并逐项核对候选 commit、Git tree、镜像来源和 OCI 图。
工作流执行原生 package 和对应 OS 安装；Linux x64 另执行完整压力测试。
候选源码与工作流各自的 revision 均保留。
该入口不执行 SDK 发布、覆盖率、完整 workspace Gate、assemble 或 publish，不能替代正式 tag 资格。

`v*` tag push 仍执行全部正式发布资格。工作流首先拒绝不满足以下全部条件的 tag：

1. tag 是严格的 `vX.Y.Z`，且没有前导零或预发布/构建后缀；
2. tag 是 annotated tag；
3. tag、checkout 和 `GITHUB_SHA` 指向同一个 commit；
4. 该 commit 精确等于 tag workflow 拉取到的当前 `origin/release` HEAD；较早的 `main` 或 `release` ancestor 都会被拒绝；
5. tag 版本等于根 `Cargo.toml` 的 `[workspace.package].version`；
6. checkout 干净；
7. release merge commit 对应的 main source commit 已通过 `main` push 的 `ci.yml` pre-check。
8. `docs/releases/X.Y.Z.md` 存在且是已提交的普通文件，至少包含 1000 bytes，并完整包含
   What's new、Workerd、Fixed、Before you upgrade、Install or upgrade、Downloads、Security、Known limitations、
   Verification 和 Thanks 章节（从 P16 起 `## SDK` 也是必填章节：记录 `@open-compute/sdk`
   package/version、official SDK/OpenAPI pins、surface 变化、安装命令与 npm version link）；
   不得保留 TODO、TBD 或 PLACEHOLDER。Workerd 与 Thanks 的内容要求见下文。

上述规则由唯一的 `failfast` job 持有，所有 coverage、package 和 SDK package job 都只在它
成功后启动。该 job 绑定 `release` environment，并只做秒级检查：tag/release/source identity、版本与干净
checkout、main CI 证据、release notes 章节和占位符、Workerd 章节的精确 gitlink 或
`submodule revision is unchanged` 句子、Thanks、`sourceDigest`、release-tool 单元契约、
`NPM_ACCESS_TOKEN`/`npm whoami` 以及目标 npm 版本尚未发布。SDK report 由 packaging 与 assembler 共用同一个
parser，producer 在写报告前即调用 consumer parser；schema 漂移不再等到四平台产物完成后才发现。
`failfast` 不拉取 LFS、不构建 Rust/workerd、不跑 coverage 或完整 Gate。

四个正式平台在校验后并行打包。`package-linux-x64` 构建 Linux x64，`package-other` 用同一步骤构建 Darwin ARM64 和 Linux ARM64，`package-windows-x64` 在 `windows-2025` 上通过 `bun scripts/package-release.ts --download` 构建 Windows x64。
打包任务以 `release-<target>` 上传结束。`upgrade-driver` 在 `failfast` 后独立构建四平台测试驱动（Windows 为 `install-upgrade-fixture.exe`）；候选 dispatch 只构建所选平台。
`package-gate-linux-x64` 等待 `package-linux-x64`，`package-gate-other` 等待 `package-other`，`package-gate-windows-x64` 等待 `package-windows-x64`，再下载对应包执行 `single-binary`；Linux ARM64 另执行 Dashboard e2e。
`install-lifecycle` 等待 `package` 和 `upgrade-driver`（当前仅覆盖 POSIX 五个环境；由于首个 Windows 正式发行前不存在上一个官方 `ocd-vX.Y.Z-windows-x64.exe` 资产，且 `test/install-lifecycle/run.py` 仍为 POSIX 实现，Windows `install-lifecycle` 升级验证将在首个 Windows 版本发布后加入 `installEvidence`）。`stress` 只等待 `package`；`assemble` 应等待全部包、全部 package Gate、安装、stress、coverage 和现有 provider/SDK 检查，`publish` 等待 `assemble` 与现有检查。
`package` 在 tag push 时等待四个平台，候选 dispatch 时只等待所选平台。
六个 coverage shard 与 package 并行，只依赖 `failfast` 和 `fixture-images`；候选 dispatch 在各片下载前独立验证 fixture run 来源。
只有含 `containers` 的第二片在 coverage 环境与 target 目录中先执行 Gate 的完整 workspace `cargo test --no-run` 构建，得到本提交的 test-support Broker，再进入 Linux engine；四片都在受控 egress 中执行 workspace 子集。
`coverage` 合并六片的原始 profile 和各片的精确 object 集合，再检查 90.00% 行覆盖率；release report 要求六片各有一份成功的 Gate 报告。
静态资格直接复用 release source commit 已通过的 main `ci`，不在 tag workflow 重跑。
四个正式目标在对应原生 runner 上使用正式 workerd lock 打包各自的 `ocd`，并以 `OPEN_COMPUTE_TEST_OCD` 跑单文件隔离、
首启、重启和损坏拒绝测试。Linux ARM64 package 还对 production binary 执行精确的 embedded Dashboard
smoke：未认证 shell、admin session、account discovery、顶层 reload 和真实 Worker 创建/删除。完整 Dashboard
E2E 依赖专用多实例与可选产品 fixture，不在干净的 production package scope 中冒充发行资格。

安装资格使用候选版本的原始 installer 验证 user/system 首装；停止后以实际非 root 服务用户运行只读 doctor。
上一个正式版本的 system 基线使用手动 setup 路径：只移除本次 fixture installer 创建的空 `tmp` 目录，
不改变 binary、receipt、配置或持久数据。0.2.3 的 sudo setup 会拒绝 installer 交给服务用户的临时目录；
该已复现的历史问题不能通过修改旧二进制掩盖，候选版本的原始 installer 首装仍必须无 workaround 通过。

`publish` 等待 source 检查、合并后的 coverage、gateway/provider 测试、SDK、安装、stress 和 assemble；
任何一项未通过均不得公开发布。构建保留编译耗时和必要失败证据；当前 Cargo 缓存策略见 [CI 构建性能](ci-build-performance.md#缓存与证据)。

npm 发布以 `npm publish` 成功退出为完成信号，成功后不轮询 registry，也不等待 eventual-consistency read-back。
只有 `npm publish` 返回失败时才做一次只读身份查询：若同版本已经存在且 tarball shasum/integrity 与已验证
artifact 完全一致，则把它视为此前调用结果未知但发布已完成；否则立即失败并交给 `release-recovery`，不自动重发。

只读 `assemble` job 只接受四个精确命名的二进制和对应 package report；它重新核对版本、revision、workerd pin、
lock SHA-256、文件大小与文件 SHA-256。组装还必须等待 coverage、gateway、AI/S3 provider、安装生命周期和 stress 全部成功，读取各 job 的同提交证据生成品牌 HTML 与 JSON 报告，将报告摘要和大小写入 `release.json`，并加入 `SHA256SUMS`。

`stress` 使用已打包的 Linux x64 候选，在独立 Compose project 中实际限制 2 CPU / 4 GiB，在 40 分钟预算内依次执行 smoke、P0、scenario、P1 peak 和恢复 soak。每个峰值负载档持续 60 秒，原并发、速率和 SLO 保持。soak 固定以 600 秒为目标，轮换上限 60 秒、重启间隔 150 秒，完成 3 次重启和恢复核验。轮换包含 readiness 耗时，并为剩余 stack 分配重启开销；每个 stack 都必须有样本。
600 秒结束时若还缺恢复核验，继续轮换至三次完成；整个 soak 在 suite deadline 前 60 秒强制结束，保留 drain 时间。

预算从部署完成后开始；CI 另留 15 分钟用于准备、清理和上传。阶段耗时和总耗时应写入报告。超时、缩减负载档、零样本、超出错误率或延迟 SLO、缺失 stack、重启失败或恢复未验证均阻止发布。报告包含 Gate case、耗时、覆盖率、安装/升级步骤、逐 stack 样本和 p50/p95/p99、阈值以及恢复重启次数；只输出选定字段，不包含凭据、原始日志、API payload 或主机路径。

工作流的默认权限
是只读，只有 `release` environment 中的最后一个 job 获得 `contents: write`。该 job 只使用随 tag 提交并通过上述结构
校验的版本说明，不使用 GitHub 自动生成的 PR 标题列表。它先创建 Draft
GitHub Release，上传八个公开 assets，再全部下载回来逐字节比较并执行 `sha256sum --check`；全部通过
后才把 Draft 变成正式 latest release。任一目标或回读校验失败时，不会出现部分公开 release。

`./scripts/release-dry-run.sh` 是本地 Docker 隔离的 Linux ARM64 package 诊断，不是第二套远端发布资格。
它只接受干净的当前 `HEAD`，在保留的 detached worktree 中准备锁定依赖，然后断网执行 source/release-tool
fail-fast、正式 `package-release.sh`、一次 `single-binary` Gate 和与正式 Linux ARM64 package job 相同的
Dashboard smoke。工具链镜像固定 Rust 1.100.1、Bun 1.3.14、Node 26.8.1、Playwright 1.63.0、zig 0.14.1 和 cargo-zigbuild 0.24.1；容器不挂载
宿主 HOME、凭据、SSH agent 或 Docker socket。
根构建包含 Containers fixture，所以运行前须把 `OPEN_COMPUTE_TEST_CONTAINERS_INPUT` 设为已准备的 P23 镜像输入；
输入文件所在目录须包含它引用的 OCI 镜像，脚本把该目录只读挂载到同一路径。准备方法见 [Containers 运维](containers.md#ci-夹具输入)。候选二进制、package report、runtime 和 Dashboard server
日志保留在 `.temp/release-dry-run/output/`；Gate 与 Playwright 的详细失败树保留在 retained
worktree 的 `.temp/release-dry-run/source/.temp/` 和 `apps/dashboard/test-results/`。

远端 `release-dry-run` workflow 已删除：它耗时接近正式 release，产物和缓存又不被正式 release 消费。
本地诊断不创建 GitHub Release、不发布 npm、不创建或移动 tag，也不替代正式 tag workflow 的 Linux
workspace Gate、coverage、Linux x64/Darwin package、受控 egress、SDK tarball、artifact 组装和公开资产回读。

CI 和 release 都使用 `bun run test:js:ci` 的平台工具/runtime 测试集合。第三方应用 qualification
独立执行，不属于 workspace Gate 或此次原生二进制发行资格。当前 `test:js` 额外包含的 vinext
冻结输入检查存在 `root lock digest drift`；旧应用报告不证明当前源码，不能因此声称当前版本通过
vinext/Next.js 端到端或 hosted Cloudflare differential。其冻结摘要和历史报告保持原样。

## 发布一个版本

`main` 是开发和版本准备的唯一来源，`release` 是唯一的长期发布分支；不要创建
`release/0.1.1` 这类按版本命名的分支。版本候选应从最新 `main` 推进到 `release`，而不是从
旧的 `release` 反向开发：

1. 在最新 `main` 修改根 `Cargo.toml` 的 workspace 版本为新的 `X.Y.Z`，并在同一个 version PR 中把
   `packages/sdk/package.json` 的 `version` 改为同一 `X.Y.Z`（`@open-compute/sdk` 与 `ocd` 共享同一
   stable 版本，没有独立 SDK tag；release workflow 的 `failfast` job 会拒绝 SDK 与 workspace 版本不一致
   的 tag）；
2. 通过 `cargo` 更新 `Cargo.lock` 的 workspace package 版本，不手改 lockfile；
3. 检查并上传 Git LFS 实体，不能只把 pointer 推到 Git：

   ```sh
   git lfs fsck
   git lfs push origin --all
   ```

4. 按[测试说明](testing.md#按输入选择测试)刷新 baseline 的 `sourceDigest` 并核对身份。完成
   [完整静态检查、coverage 和最终单轮 Gate](testing.md#完整检查与最终验收)后才能 push/tag；
   冻结源码已有同输入成功证据时直接复用。需要额外验证 Linux ARM64 package 路径时，经授权运行一次
   `./scripts/release-dry-run.sh`；本地诊断不替代 tag workflow 的独立 runner 资格。
5. 新建 `docs/releases/X.Y.Z.md` 并加入 `docs/releases/README.md`。该文件是 GitHub Release 的正文片段，
   不写 `# open-compute X.Y.Z` 或其他一级标题；workflow 的 `--title "open-compute X.Y.Z"` 是唯一页面标题。
   写法参考成熟自托管项目的 operator-first release notes：开头用一段话说明这版解决什么问题、适合谁；随后按 What's new 和 Fixed 归纳用户可感知的变化；
   Before you upgrade 必须明确数据/配置兼容性、是否需要停机或人工动作，即使答案是“无”；Install or upgrade 给出可直接执行的
   版本固定命令；Downloads 列出支持平台和精确资产名；Security 明确安全公告或“无已知公告”；Known limitations 只列会影响部署决策的
   现实边界；Verification 只能陈述这个 revision 实际完成的资格。最后附完整 diff 链接，PR/commit 列表只能作为补充，不能替代上述内容。

   `## Workerd` 必须单独成章，不能只在父仓库摘要里写“升级了 runtime”。比较上一个正式 tag 与本版本的
   `third_party/workerd` gitlink：若 revision 变化，写出旧 revision、新 revision 和正式 pin，并列出这段
   submodule range 上的每一个提交（至少 12 位 hash 和提交说明）；内容按运维可观察的行为写，不要只贴父仓库
   pin 字符串。若 gitlink 未变化，本章必须写明 submodule revision 未变化，并引用当前正式 pin。`--version`
   日期字符串不是 pin 身份；日期未变时要明确说出来，避免运维把未变化的版本输出当成升级失败。

   `## Thanks` 必须单独成章。从上一个正式 tag 的提交时间起，到本版本为止，每一个以 completed 关闭、且提出者
   不是仓库 owner、也不是 bot 的 issue，都要在本章点名提出者的 GitHub login、链接该 issue，并明确致谢。
   维护者自己提出的 issue 写进 Fixed 或 What's new 即可，不要感谢自己。若这段时间没有外部提出者的已完成 issue，
   本章必须写精确句子 `No external issue reports were closed in this release.`，不能省略章节或留空。

6. 提交版本变更与 release notes 到 `main`，等待 main 的静态 `ci` 通过。main CI 先完成 `sourceDigest` 与
   release-tool contract fail-fast，再完成 build、快速
   JS/Python、fmt、clippy、no-default-features、Rust 1.100.1 workspace check、production hygiene、metadata
   和边界检查；coverage、完整 workspace Gate、Linux egress、四个正式平台打包和发布验证由 tag
   触发的 release workflow 负责；
7. 以 `main` 为 head、`release` 为 base 创建并合并一个 version PR。`release` 受保护，不能直接
   推送，也不能通过按版本创建临时分支绕过 PR；
8. 确认 PR 合并产生的精确 `release` commit 已包含通过的 main pre-check，再在干净的本地 `release`
   上创建 annotated tag。tag workflow 只重验秒级 release identity/environment contracts，不重复 Clippy、
   MSRV 或其他 main 静态检查。

不要让 GitHub Actions 自动决定版本、修改文件、创建 tag 或把任意 branch HEAD 发布出去。版本是一次
需要 review 的源码变更，tag 是 maintainer 对已经合入 `release` 的精确 commit 做出的发布决定。

合并并确认 main pre-check 已通过后，由 maintainer 在干净的最新 `release` 上创建 annotated tag：

```sh
git switch release
git pull --ff-only origin release
test -z "$(git status --porcelain --untracked-files=all)"
git tag -a vX.Y.Z -m "open-compute vX.Y.Z"
git push origin vX.Y.Z
```

每个 coverage shard 显式构建资产并准备锁定依赖，与 package 独立运行。Broker 来自本提交的完整插桩构建，Gate 复用相同 feature graph、普通二进制与测试产物，只重复 Cargo 的 fresh 检查；包仍由自己的 `single-binary` Gate、安装生命周期和 stress 验证。
原始 profile 与精确 object 使用 `zstd -T0` 归档，上传关闭二次压缩，merge 解包后保持相同输入集合。
merge 等待所有 shard；publish 等待四个正式平台包与完整成功证据。任务依赖见 [CI 构建性能](ci-build-performance.md#当前执行分工)。

push tag 是唯一发布触发器。随后在 GitHub Actions 的 `release` workflow 中确认所有 qualification、
四个正式目标 package、package Gate 和 `publish` job 成功，并在 GitHub Release 页面核对八个 assets。仓库已配置以下设置（2026-09-06 按用户要求迁移）：

- main 分支不启用分支保护；版本从 main 推进到唯一的 release 分支；release 分支要求 PR、最新 required `ci` 成功和讨论解决，禁止强推/删除；管理员同样受检查约束；
- `Release tags` ruleset 限制 `v*` tag 创建/更新/删除，仅 repository admin maintainer 可 bypass；
- `release` environment 仅允许 `v*` tag，发布入口由上述 maintainer tag 规则控制；
- 启用 GitHub immutable releases，使已发布 tag 和 assets 不能被修改或删除；
- Actions 默认 token 权限保持 read-only，由 workflow 仅给 `publish` job 提升 `contents: write`。

已发布版本的说明与 GitHub Release 入口见 [Release notes](../releases/README.md)。

## 安装与校验

优先下载并审阅仓库正式 [`scripts/install.sh`](../../scripts/install.sh)，再以普通用户执行 `sh install.sh`。脚本从公开
GitHub Releases 安装匹配 OS/CPU 的 `ocd` 到 `$HOME/.local/bin/ocd`，并在同一 prefix 写入不含 secret 的 receipt；
root 调用才默认使用 `/usr/local`。脚本在联网前检查两个目标目录，显式 prefix/destination/receipt override 始终优先。
也可手工下载资产与 `SHA256SUMS` 后安装。例如 Linux x64 system-wide 手工路径：

```sh
curl -fLO https://github.com/elliothux/open-compute/releases/download/v0.1.0/ocd-v0.1.0-linux-x64
curl -fLO https://github.com/elliothux/open-compute/releases/download/v0.1.0/SHA256SUMS
grep '  ocd-v0.1.0-linux-x64$' SHA256SUMS | sha256sum --check
sudo install -m 0755 ocd-v0.1.0-linux-x64 /usr/local/bin/ocd
/usr/local/bin/ocd --version
```

macOS 使用 `shasum -a 256 -c` 校验筛选后的对应行。校验后仍应按
[单二进制分发与部署](single-binary.md)与[安装与首次启动](runbooks/install-and-first-start.md)完成配置、
`config check` 和首次启动。运维命令面见 [P11 实现](../implemented/p11-ocd-operator-experience.md)。

## 失败、重跑与修复版本

- qualification 或 package 暴露源码/产物缺陷：一次明确的 stable release 请求即持续授权 maintainer
  在保留失败 run 证据、确认尚未创建任何 GitHub Release（包括 Draft）并让修复重新通过完整
  `main` → `release` 流程后，直接用修复后的同版本 release commit 重建该 tag，不再逐次请求确认；
  已公开的 Release 和 tag 仍不可移动，后续修复必须走新的 patch version PR。
- runner、网络或 GitHub 服务的瞬时失败：输入未变化时可以对同一 tag rerun failed jobs；不得借重跑替换
  tag、源码或任何 package 输入。
- Draft 已创建但上传/回读失败：Draft 保持非公开。publish 与
  [`release-recovery`](../../.github/workflows/release-recovery.yml) 都先确认已有 Draft 是否仍为同一
  tag，再下载并逐字节校验，不覆盖已有 asset；qualification 成功而 assemble/publish 失败时，使用
  recovery 的 `tag + source_run_id` 复用成功 artifact，不重跑测试。
- release 已公开：视为不可变。发现缺陷时发布新的 patch 版本，例如 `v0.1.1`；不要替换二进制、移动
  tag 或删除旧版本来伪装相同版本。
- 本地与远端存在同名 tag 但指向不同对象时，先保留远端正式 tag，不要 force push 或替换远端 tag；
  只删除/重建本地副本，确认当前版本输入后使用新的 patch 版本继续发布。
- 某个平台没有成功产物：整个版本不发布，不能先公开其余平台。

workflow 配置存在只说明流程已定义；只有某个 tag 的 workflow 实际成功且 GitHub Release 已公开，
才能声称该版本完成跨平台发行资格。长时 soak、签名、公证或其他尚未接入 workflow 的资格继续按
所属活动方案记录，不能由 tag 发布成功替代。
