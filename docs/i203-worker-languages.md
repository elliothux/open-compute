# I203 Python、Rust 与 Worker 部署限制

**待实施。** [#128](https://github.com/elliothux/open-compute/issues/128) 补齐 Python 应用验证，[#218](https://github.com/elliothux/open-compute/issues/218) 对齐官方 Worker 大小、Rust 工具链与跨语言绑定。依赖 [I202](implemented/i202-cf-python-and-docs.md) 选定的构建和上传接口。先交付通用大小限制，再按语言验证，跨脚本引用和动态加载各自收尾。

## 1. 与官方 Worker 大小一致

按[官方限制](https://developers.cloudflare.com/workers/platform/limits/)和[未压缩体积规则](https://developers.cloudflare.com/changelog/post/2026-09-04-increased-worker-size-limit/)计入应用最终上传的模块。原始模块合计默认 **64 MiB（67,108,864 字节）**，所有语言相同。单个模块可用完剩余预算。[#195](https://github.com/elliothux/open-compute/issues/195) 已移除 8 MiB 单模块限制。

| 边界       | 改动                                                                                                                                                                                                                                                                                                              |
| ---------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| 官方计量   | 用当前 cf 的输出和真实上传核对 JS、Wasm、Python 依赖、数据模块及 source map 的归类。区分应用模块、静态资源、请求封装和 OCD 生成的内部文件。压缩后大小不参与判定                                                                                                                                                   |
| 实例策略   | [WorkersConfig](../crates/core/src/config/product_limits.rs) 的 `max_bundle_bytes` 当前限制整个内部产物。拟改用 `workers.max_total_module_bytes` 限制原始模块合计，只允许调低。预检遇到旧键时提示删除以采用官方默认值，或显式选择较低预算。能力 API 同时报告官方上限和实例有效值                                  |
| 内部产物   | [BundleLimits](../crates/workers/src/bundle.rs) 由模块预算加 manifest 上限和头部推导内部上界。manifest 最多 1 MiB，头部 12 字节，累加时检查溢出。保留模块数量和 manifest 结构检查，明确记录与官方仍有的偏差                                                                                                       |
| 入口与存量 | 统一 [multipart](../crates/service/src/workers_http/v4/multipart.rs)、版本 POST、脚本 PUT、[离线编码](../crates/service/src/worker_cli.rs)和[服务装配](../crates/service/src/run/execution/composition.rs)。JSON/base64 和 multipart 各自计算传输上限。收紧准入只影响新上传，已发布内容按持久格式读取、重启与回滚 |

**内存与磁盘。** 现有上传会保留分片，构造完整产物时再分配一份，[运行时装载](../crates/workers/src/runtime_source/resolution.rs)也会复制模块。先用相同主机和并发度测量旧版与候选的 ocd、workerd 峰值内存、暂存空间、部署耗时和首请求。针对同时上传大包的网络客户端，在分配前限制累计字节和并发，优先复用暂存文件和流式校验。中断、空间不足和超时要回收暂存文件及配额。

**边界回归。** 覆盖 32 MiB 两侧、64 MiB 减一字节、恰好等于及超出一字节，另测高压缩率、不可压缩、单个大 Wasm 加入口、多模块、较低实例预算。有效样例完成上传、执行、重启和回滚。拒绝样例不得改变当前流量、残留对象或阻塞相邻 Worker。保持静态单文件 25 MiB、isolate 128 MiB 和启动 CPU 1 秒的独立约束。

## 2. 官方构建入口与 Rust

- 依据[官方 Rust 工具](https://developers.cloudflare.com/workers/languages/rust/)和[Python 工具](https://developers.cloudflare.com/workers/languages/python/)识别 Cargo、pyproject 和各自的锁文件。先用上游工具提供的构建和监听能力。工作区有多个入口时显式选择，缺少工具时给出安装提示。只在开发端或 [P29 隔离构建](p29-deploy-builds-templates.md)运行构建命令。
- 使用原生项目从空目录构建、改源码重载、停止、重新构建并通过官方预构建接口部署。核对 Wasm 入口、JS 胶水、模块名、依赖和静态资源。无需用户额外维护一份包装工程。上游未提供的开发能力单列限制。
- 在 `test/applications/` 增加可复现的 workers-rs 应用，实施时固定当前稳定的 worker crate、worker-build 和 Rust 目标。先跑 HTTP、Axum 路由、流和 WebSocket，再测 D1 空值与 blob、R2 定长流、Queue 编解码、DO SQLite 事务、alarm、休眠和 JS RPC。
- 用 trap、panic、超时和错误返回验证调用者收到的错误、日志与后续可用性。核对 Wasm 名称和堆栈在 Live Tail 的呈现。Container 主进程日志由 [P28](p28-platform-follow-ups.md) 跟进。

## 3. Python 应用验证

以[普通部署现有范围](implemented/p21-python-workers.md)为基线，沿用 FastAPI、Django、Flask、requests 与 httpx 的真实用例。新增用例复用同一 ocd、Gate 和受控服务，记录解释器、SDK、驱动、wheel 与兼容标志。

| 批次         | 可观察的结果                                                                                                                                                                                                         |
| ------------ | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| 绑定与 RPC   | Python ↔ JS 双向调用、具名入口、嵌套值、bytes、异常传播。KV、D1、R2、Queue 字典及不支持的值分别断言。验证 Python 自有 DO、Workflow 和 Cron 重启后的恢复                                                              |
| 应用库       | django-cf 验证 D1、DO 存储和 R2。受控 HTTP 服务验证一个上层 AI 客户端及 HTTP MCP 的请求、流、取消、预算和清理，测试不依赖付费凭据                                                                                    |
| 数据库与 TLS | PostgreSQL、MySQL 各选兼容驱动，运行参数查询、事务提交与回滚、拒绝连接、超时和取消。分别验证可信证书、错误主机名与不可信证书，检查连接释放和下次调用                                                                 |
| 权限         | 沿用[宿主出站策略](security.md)和已有 socket 桥。验证未授权子 Worker、缺失绑定、配额耗尽、委托上限和相邻 Worker 的隔离。按 [#117](https://github.com/elliothux/open-compute/issues/117) 的决定划清宿主过滤与平台能力 |

## 4. 独立处理跨脚本与 Dynamic Python

**跨脚本 DO 和 Workflow。** 先捕获当前 cf 与 SDK 的绑定请求。只解析同一实例内已声明的目标，校验目标脚本、导出、资源身份和版本引用，再沿用现有发布与引用计数。覆盖生产者升级、引用方回滚、目标删除后同名重建、跨实例拒绝与恢复。引用仍存在时不得误删资源。

**Dynamic Python。** 区分普通部署的应用快照、首次 `load()`、首次和重复 `get()`、重启后的首次调用。失败后重复同一键不计作热启动。先核对正式 workerd 的原生初始化能力。若需改 fork，按 [W4](workerd/w4-thin-fork.md) 记录差异、移除条件和隔离回归，保留官方启动上限。只有真实冷启动、隔离和重启均通过后才更新支持声明。

每批运行受影响的 `workers`、`contract`、Python 和相关产品目标。#128 按应用库、RPC、网络与数据库结果收尾，#218 分项记录大小、构建、Rust 和跨脚本能力。将已验证范围与剩余限制同步到[偏差清单](references/p1-deviations.md)和双语指南。
