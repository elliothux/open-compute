# 文档索引

| 内容                   | 入口                                                                                        |
| ---------------------- | ------------------------------------------------------------------------------------------- |
| 版本说明               | [Release notes](releases/README.md)                                                         |
| 威胁模型               | [安全](security.md)                                                                         |
| 当前 API 支持与偏差    | [兼容矩阵](references/cloudflare-compatibility.md)、[偏差清单](references/p1-deviations.md) |
| 开发、测试、发布、运维 | [参考文档与文档规则](references/README.md)                                                  |
| workerd fork           | [workerd 路线](workerd/README.md)；源码在 `third_party/workerd/` submodule                  |
| 外部阻塞的方案         | [blocked](blocked/README.md)                                                                |
| 已完成方案（改动历史） | [implemented](implemented/README.md)                                                        |

用户文档在 `apps/website/src/content/docs/`。

## 待实施

| 文档                                                                               | 状态                                                                                                                                                                                                                                                                                                                 |
| ---------------------------------------------------------------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| [R4 架构简化](r4-architecture-simplification.md)                                   | planned：调度库合并、按威胁模型删防御、成熟 crate 替换、删兼容负担、fork 瘦身、按产品组织代码，最后改测试和 CI                                                                                                                                                                                                       |
| [R8 运行时与数据面简化](r8-runtime-data-plane-simplification.md)                   | 待实施。先合入热点修复，再验证常驻 Hybrid 接入内置数据服务，按 R5 完成旧实例迁入演练后删除重复实现。[热点清理](r8-1-hot-path-and-control-cleanup.md) · [Hybrid 原型](r8-2-hybrid-runtime-prototype.md) · [表结构与迁移](r8-3-schema-and-data-migration.md) · [退场与边界](r8-4-code-deletion-and-surface-cleanup.md) |
| [W4 workerd fork 收薄](workerd/w4-thin-fork.md)                                    | planned：逐组复核 fork，优先替换 Service／DO 私有 RPC 和 Queue 重复路径                                                                                                                                                                                                                                              |
| [P25 macOS Developer ID 签名与 Apple 公证](p25-macos-code-signing-notarization.md) | 方案完成；待配置 Apple/GitHub 凭据、签署 `ocd`、取得 Notary `Accepted` 并完成真实 tag 验收                                                                                                                                                                                                                           |
| [P26 Windows 原生支持](p26-windows-native-support.md)                              | 待实施。[配置](p26-1-config-storage.md) · [进程通信](p26-2-process-ipc.md) · [扩展](p26-3-host-extension.md) · [系统服务](p26-4-system-services.md) · [产品](p26-5-integrations.md) · [发行](p26-6-distribution.md) · [本机传输](p26-7-native-ipc.md) · [宿主](p26-8-windows-host.md)                                |
| [P27 Portable 独立运行模式](p27-portable.md)                                       | 待 P26 完成后实施。单个前台实例独占私有目录，无需全局服务、登记或安装                                                                                                                                                                                                                                                |
| [P28 平台后续能力](p28-platform-follow-ups.md)                                     | planned：instance `.env`、operator logger、lazy Worker startup、Container 日志采集和恢复                                                                                                                                                                                                                             |

## GitHub 议题实施顺序

下列方案均待实施。先处理升级、重复校验与当前文档，再切换工具链，最后接入新界面和部署流程。

| 方案                                                                      | GitHub 议题                                                                                                                                                                              | 交付顺序与依赖                                                        |
| ------------------------------------------------------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | --------------------------------------------------------------------- |
| [R5 升级可靠性与同机数据迁移](r5-upgrade-reliability.md)                  | [#159](https://github.com/elliothux/open-compute/issues/159)                                                                                                                             | 先覆盖停机预检与直接启动，再交付保留数据的迁移、切换和恢复            |
| [R6 简化哈希与重复校验](r6-hash-simplification.md)                        | 配合 R5                                                                                                                                                                                  | 与 R5 一起解除部署对平台构建的依赖，再简化 R2、静态资源和 Worker 上传 |
| [I202 官方构建工具链与双语文档](i202-cf-python-and-docs.md)               | [#211](https://github.com/elliothux/open-compute/issues/211)、[#212](https://github.com/elliothux/open-compute/issues/212)、[#213](https://github.com/elliothux/open-compute/issues/213) | 当前文档与 R5 并行修复。cf、Vite 与 Python 构建一同切换               |
| [I203 Python、Rust 与 Worker 部署限制](i203-worker-languages.md)          | [#128](https://github.com/elliothux/open-compute/issues/128)、[#218](https://github.com/elliothux/open-compute/issues/218)                                                               | 沿用 I202，先对齐官方 64 MiB，再验证语言工具、应用库与跨脚本绑定      |
| [R7 整体替换内嵌 Dashboard](r7-dashboard-replacement.md)                  | [#214](https://github.com/elliothux/open-compute/issues/214)                                                                                                                             | 以 I202 的 API 为基础，一次交付新应用并删除旧前端                     |
| [P29 从 Git 仓库部署、持续构建与模板目录](p29-deploy-builds-templates.md) | [#216](https://github.com/elliothux/open-compute/issues/216)、[#215](https://github.com/elliothux/open-compute/issues/215)、[#217](https://github.com/elliothux/open-compute/issues/217) | 先交付 CLI 和 Git 构建，向导接 R7，模板复用部署流程                   |
