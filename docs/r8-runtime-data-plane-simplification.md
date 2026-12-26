# R8 运行时与数据面简化

**R8.1 已在 `dev` 完成（`101c6f3`）；R8.2 已完成隔离原型验证并决策 GO（采用常驻 `Hybrid`，2026-12-26）；R8.3–R8.4 待实施。** `ocd` 将把重复实现的绑定数据面迁回 `workerd` 内置服务，同时保留现有产品接口、资源标识和升级恢复边界。团队已合入零迁移风险的 R8.1 热点修复与 R6 去重复哈希，并在隔离环境验证了常驻 `Hybrid` 原型与三组同场对照；后续将按 [R5](r5-upgrade-reliability.md) 在旧实例副本上逐产品完成迁入演练（R8.3），再删除旧协议、存储引擎与无调用补丁（R8.4）。

## 1. 阶段划分与子文档

四个阶段按先后顺序推进。前一步未通过验收时，下一步不应进入主干。

| 阶段 | 子文档                                                                      | 交付边界                                                                                                                                                                                     |
| ---- | --------------------------------------------------------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| R8.1 | [热点修复与控制面清理](r8-1-hot-path-and-control-cleanup.md)                | **已在 `dev` 完成（`101c6f3`）**：修复 D1 重复开库与 127 参数上限、DO 就绪写锁、公开 ID 全表扫描、HTTP 假可选字段与契约测试门控，合入 [R6](implemented/r6-hash-simplification.md) 去重复哈希 |
| R8.2 | [常驻 Hybrid 原型与内置服务接线](r8-2-hybrid-runtime-prototype.md)          | **已完成原型验证（GO，2026-12-26）**：隔离验证“常驻 `workerd` + `WorkerLoader` 计算层 + 同进程内置数据服务”全链路 6/6 验收与三组同场压测，无需启用 `PerWorker` 原型，已登记 R8.3/W4 缺口     |
| R8.3 | [目标表结构与存量数据迁移](r8-3-schema-and-data-migration.md)               | 定型控制库 `STRICT` 表结构与事务约束，在真实 `v0.4` 旧实例副本上按产品完成离线迁入、中断恢复与免重编回滚演练                                                                                 |
| R8.4 | [旧实现退场、测试收敛与边界决策](r8-4-code-deletion-and-surface-cleanup.md) | 按实际已接管范围整块删除无调用协议、存储后端与 Fork 补丁；将多实例、Windows、扩展产品、SDK 与站点作为独立议题分别决策                                                                        |

## 2. 仓库现状与上游基线（2026-12-26）

当前代码库的主要维护成本集中在跨进程绑定代理、自研存储引擎与自校验清单。2026 年 12 月 26 日对主仓 `cd6a85027` 与 [workerd.lock.json](../packages/runtime/workerd.lock.json) 的初始统计如下：

- **文本与夹具**：Git 跟踪文本增行合计 974,056 行；另有 [`.gitattributes`](../.gitattributes) 标为二进制的 11 个 `upload.multipart` 文件，共 39,510,312 字节（含 936,286 个换行符）。
- **工作区与依赖**：Rust 工作区含 13 个 Crate，`Cargo.lock` 含 806 个包；前端与测试含 24 个 `package.json` 工作区。
- **数据库与触发器**：初始活跃 Refinery 迁移共 38 个 SQL 文件；重放后控制库含 109 张业务表与 310 个触发器，独立 `scheduler` 定义另含 66 个触发器（仓库另保留 26 个旧迁移文件用于历史导入与摘要核对）。
- **运行时 Fork**：正式锁定 Fork 为 `976935249`，相对上游基线 `d37a9a309`（`workerd 2026-12-01`）修改 165 个文件，新增 19,644 行、删除 732 行。
- **Phase 2 完成态补充（`101c6f3`）**：相对 Phase 1 基线（`7bd8132`），`crates/*` Rust 总行数由 `484,670` 变为 `487,234`（含新增测试），Refinery 迁移由 `39` 增至 `40`（控制库新增 `V29__resource_public_id.sql`，索引 `75 → 76`，`0` 新增触发器），默认 `recorded_contracts`（无 `test-support`）由 `0` 项跳过变为 `1` 项通过（9/9 录制夹具），热缓存 `cargo check --workspace` 为 `2.249 s → 2.528 s`、4 核心 crate `cargo test --no-run --lib` 为 `0.942 s → 0.915 s`；完整对照见 [R8.1 §6](r8-1-hot-path-and-control-cleanup.md#6-phase-2-实施前后实测对照)。

上游 `d37a9a309` 已在 `third_party/workerd/src/workerd/server/` 内置多项核心服务。下表列出核实结果与接管前提：

| 上游能力                                 | 上游源码位置（相对 `third_party/workerd/src/workerd/`） | 接管前提                                                                    |
| ---------------------------------------- | ------------------------------------------------------- | --------------------------------------------------------------------------- |
| 静态 `Worker` 与 `Service` 绑定          | `server/workerd.capnp`                                  | 验证跨脚本 HTTP、JS RPC、异常传播、流取消与活动版本路由                     |
| KV（`/workerd/kv.js`）                   | `server/kv/kv.js`（797 行）                             | 验证 `KVNamespace` DO 的 `uniqueKey` 稳定、TTL 与外置大值迁入               |
| D1（`/workerd/d1.js`）                   | `server/d1/d1.js`（293 行）                             | 验证 WAL 一致迁入、复合查询上限预检与历史恢复点（Time Travel）              |
| 静态资源（`AssetsService`）              | `server/workerd.capnp`、`server/server/services/`       | 验证本地 envelope 解包与 S3 对象物化、路由规则和回滚                        |
| Cache API（`CacheDirectory`）            | `server/server/services/cache.rs`                       | 对照现有 `CacheIdentity` 明确每 Worker 缓存目录或键前缀隔离                 |
| 原生 DO 与 `AlarmScheduler`              | `api/actor.c++`、`server/alarm-scheduler.c++`           | `Hybrid` 第一阶段先保留 `DoHost`；迁原生 DO 前须解决旧 ID 与 Facet 数据转换 |
| Queues 与 Cron                           | `server/queues/queues.js`、`server/cron/cron.js`        | 补齐动态消费者更新、暂停、重试租约、DLQ、去重及在途消息迁入                 |
| Workflows（`/workerd/workflows.js`）     | `server/workflows/workflows.js`（1,974 行）             | 补齐按运行实例锁定历史 `version_id`、旧密钥、补偿逻辑与防回收引用           |
| R2（`/workerd/r2.js` + `ClusterBucket`） | `server/r2/r2.js`、`server/server/services/bucket.rs`   | 上游忽略 SSE-C 且本地单片上限 64 MiB；未通过原生流式后端验收前保留现网实现  |
| 容器引擎（`localDocker`）                | `server/container-client.c++`                           | 独立核对镜像管理、存储配额、快照和恢复语义后再评估替换 Broker               |
| Rate Limiting（`/workerd/ratelimit.js`） | `server/ratelimit/ratelimit.js`（121 行）               | 验证配置接线后可作为新增标准绑定交付                                        |

## 3. 三组同场性能与可靠性验收方法

所有架构取舍应以同环境实测数据为依据，不预设删行倍数或固定内存上限作为删减功能的理由。测试固定同一台主机、同一 `workerd` 版本与同一组多租户负载，对比以下三组实现：

1. **基线组（Arm A）**：R8.1 之前的 `ocd` 实现（`7bd8132`）。
2. **热点修复组（Arm B）**：已合入 [R8.1](r8-1-hot-path-and-control-cleanup.md) 局部修复的 `ocd`（`6f4241a`）。
3. **原型组（Arm C）**：接入内置数据服务的 [R8.2](r8-2-hybrid-runtime-prototype.md) `Hybrid` 原型。

每轮对比采集以下指标：

- 请求延迟的 `p50`、`p95`、`p99`、总吞吐与错误计数；
- 进程冷启动后、50 个租户 Worker 激活后及连续压测稳定期的峰值与常驻内存；
- 从调用管理端发布接口到新版本返回首个正确响应的切流耗时，以及旧版本后台排空耗时；
- 单个 Worker 发版期间，同实例其余 Worker 的 1.5 秒慢请求、SSE 流与 WebSocket 连接的中断次数、消息缺口与 `p99` 变化（目标为零意外断连）。

**Phase 4 同场实测摘要（2026-12-26，4 vCPU / 16 GiB RAM，同份锁定 `workerd 2026-12-01`，完整明细与方法学说明见 [R8.2 §6](r8-2-hybrid-runtime-prototype.md#6-三组同场基准对照baseline-vs-r81-vs-hybrid)）：**

- **R8.1 热路径收益（Arm B vs Arm A）**：`d1_select_serial` `p50` `12.11 → 9.05 ms`（`-25.3%`）、`d1_select_concurrent` `96.16 → 62.18 ms`（吞吐 `+51.6%`）、`d1_insert_serial` `40.90 → 31.26 ms`（吞吐 `+58.2%`）、`kv_get` `247.04 → 144.29 ms`（`p99` `4,212.9 → 469.6 ms`）。
- **Hybrid 延迟与可靠性（Arm C vs Arm B）**：`kv_get` `p50` `144.29 → 11.67 ms`、`d1_select_serial` `9.05 → 1.57 ms`、`service_http` `100.84 → 8.56 ms`、`service_rpc` `91.83 → 8.25 ms`、`do_fetch` `163.25 → 52.76 ms`；50 租户稳态混合负载 `1,110 → 14,988 reqs / 15 s`（`13.5×`）；8 路并发 `cache_miss` 错误由 `11 / 27` 次（Arm A / B）降至 `0 / 600`。（注：Arm C 省去了 `ocd` 反向代理跳约 `28–30 ms`；扣除该跳差值后同进程数据面仍快 `3×–15×`。）
- **内存与零断连切流**：`workerd` 自身 RSS 在三个阶段均低于 Arm B（`T0 79.5 vs 83.3`、`T1 204.0 vs 253.7`、`T2 671.0 vs 684.9 MiB`；Arm C 合计 RSS `728.6 MiB` 另含 Bun 轻量原型控制进程 `57.6 MiB`，不可直接等同完整内嵌 `ocd` `238.2 MiB`）。发版切流至首个有效 `v2` 200 为 `46.1 ms`（Arm B `160.0 ms`），三组在途 `v1` 排空及邻居慢请求 / SSE / WebSocket 均为 `0` 断连、`0` 序号缺口。

## 4. 与现有待实施方案的协同

- **[R5 升级可靠性](r5-upgrade-reliability.md)**：R8.3 直接复用 R5 的只读预检、副本准备、停写同步、切换与故障恢复流程，目标是让存量 Worker 不经重新构建即可在新平台上读写原资源并回滚。
- **[R6 简化哈希](implemented/r6-hash-simplification.md)**：已随 Phase 1（`81a0f7c`）与 Phase 2（`101c6f3`）全部完成并归档，解除版本摘要对根目录 `bun.lock` 等构建输入的依赖，并消除 R2、静态清单与 Worker 上传的重复哈希。
- **[R7 替换 Dashboard](r7-dashboard-replacement.md)**：内置存储服务不能自动提供资源发现、会话鉴权和操作路由；R7 继续按自身功能清单验收后一次性切换。
- **[W4 workerd fork 收薄](workerd/w4-thin-fork.md)**：Phase 4 已证实 W1/W2/`openComputeBindings`/`openComputeCache`/Python 快照接线需保留，`open-compute-service.c++` 的 Service 策略 hook 可在 R8.4/W4.2 删除；`DoHost`、R2、W3 与 Containers 维持现状至对应阶段。
- **[I202](implemented/i202-cf-python-and-docs.md) 与 [I203](implemented/i203-worker-languages.md)**：应用构建与官方 `cf` 单一入口保持不变，不与数据面替换捆绑；Phase 4 与 Phase 5（`952c3cf`，I202/I203 已归档）一致证实 Dynamic Python 在 1 s 启动限制下必须走专用快照 prepare/restore。

## 5. 过度设计审查项处置索引

审查识别出的问题按风险与收益分为四类处置：`先做` 归入 R8.1 独立交付（已在 `101c6f3` 完成）；`原型` 已在 R8.2 完成同输入对照验证（GO）；`迁移` 归入 R8.3 随存量转换验收；`决策` 归入 R8.4 维持现状并独立评估。

| 类别与审查项                                                            | 源码落点                                                                                   | 处置                           | 对应章节             |
| ----------------------------------------------------------------------- | ------------------------------------------------------------------------------------------ | ------------------------------ | -------------------- |
| D1 单次查询 5 次开库与参数上限 `32`                                     | `crates/service/src/d1_coordinator.rs`、`crates/storage/src/d1/hardening.rs`               | 已完成（`101c6f3`）            | R8.1 §1              |
| D1 复合 `SELECT` 上限 `100 → 5` 收紧                                    | `crates/storage/src/d1/hardening.rs`、`d1_coordinator.rs`                                  | 迁移                           | R8.1 §1、R8.3 §3     |
| DO 已就绪对象每次调用两次全局写锁                                       | `crates/storage/src/durable_objects/{namespaces,objects}.rs`                               | 已完成（`101c6f3`）            | R8.1 §2              |
| 公开资源 ID 每次请求枚举算 SHA-256                                      | `crates/storage/refinery-migrations/control/V29__resource_public_id.sql`、`cloudflare_v4/` | 已完成（`101c6f3`）            | R8.1 §3              |
| `HttpState` 12 项必选字段包在 `Option` 中                               | `crates/service/src/http/state.rs`                                                         | 已完成（`101c6f3`）            | R8.1 §4              |
| Handler 手写错误展开与随机 `request_id` 假幂等                          | `crates/service/src/cloudflare_v4/extract.rs`、`cloudflare_v4/`                            | 已完成（`101c6f3`）            | R8.1 §4              |
| R2 五重哈希、静态清单重复序列化、构建清单耦合                           | `crates/artifacts/src/r2.rs`、`crates/workers/src/`                                        | 已完成（`81a0f7c`、`101c6f3`） | R8.1 §5（同 R6）     |
| 录制契约测试受 `test-support` 特性门控                                  | `crates/service/tests/recorded_contracts.rs`、`Cargo.toml`                                 | 已完成（`101c6f3`）            | R8.1 §5              |
| 计算加载拓扑（常驻 `Hybrid` vs `PerWorker`）                            | `packages/runtime/`、`crates/runtime/`                                                     | 已验证（GO：`Hybrid`）         | R8.2 §1、§5–§6       |
| 动态 Worker 原生绑定构造与运行期密钥下发                                | `third_party/workerd/src/workerd/api/worker-loader.c++`、`runtime_source.rs`               | 原型已验证                     | R8.2 §2、§5          |
| KV、D1、Cache、Assets、Service 绑定双重代理                             | `packages/runtime/src/`、`crates/storage/src/`、`crates/service/src/`                      | 原型已验证 → 迁移              | R8.2 §3、§5、R8.3 §3 |
| Queues、Cron、Workflows 跨进程调度与历史版本                            | `crates/storage/src/scheduler/`、`crates/service/src/scheduler/`                           | 原型已验证（登记缺口） → 迁移  | R8.2 §3、§5、R8.3 §3 |
| R2 SSE-C、超过 64 MiB 分片与本地缓存配置                                | `crates/service/src/r2_backend*`、`run/startup.rs`                                         | 原型暂留现网 → 迁移            | R8.2 §3、§5、R8.3 §3 |
| `DoHost`、旧 64 位 DO ID、Alarm 表与事务外发                            | `packages/runtime/src/durable-objects/`、`crates/storage/src/durable_objects/`             | 原型保留 → 独立演练            | R8.2 §3、§5、R8.3 §3 |
| 控制库 310 个触发器、表结构与跨库备份边界                               | `crates/storage/refinery-migrations/`、`platform_snapshot.rs`                              | 迁移                           | R8.3 §1–§4           |
| 静态配置编译缓存、内嵌包重验、手写 tar/HTTP                             | `crates/runtime/src/{compile,verify,lock}.rs`、`gateway_control.rs`、`support_bundle.rs`   | 局部清理                       | R8.4 §1              |
| `gate.py`、自校验能力 JSON、二进制大夹具、Crate 合并                    | `test/`、`openapi/`、`share/`、`crates/`                                                   | 收尾验证                       | R8.4 §3              |
| 多实例、Windows、HostExtension、OCR、AI Search、Artifacts、SDK、Website | 各对应模块与子仓库                                                                         | 决策（现阶段保持不变）         | R8.4 §4              |
