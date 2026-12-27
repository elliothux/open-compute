# R8 运行时与数据面简化

**R8.1（`101c6f3`）、R8.2（GO，2026-12-26）、R8.3（`cf63938`、`e4d6f6a`、`d35fe10`）与 R8.4（`bc04c3c`）均已在 `dev` 完成。** `ocd` 已将 Cache、Service Binding、KV、Static Assets 与 D1 数据面迁回常驻 `workerd` 内置服务并删除对应旧执行器（净减 `6,768` 行），同时在隔离副本上按 [R5](r5-upgrade-reliability.md) 完成离线迁入、重启恢复、版本回滚与切换中断演练；R2（SSE-C / `>64 MiB`）、Queues/Cron（动态运行期派发）、Workflows（锁定历史 `version_id`）与 `DoHost`（旧字符串 ID / Facets）按现网合同显式保留。

## 1. 阶段划分与子文档

四个阶段按先后顺序推进。前一步未通过验收时，下一步不应进入主干。

| 阶段 | 子文档                                                                      | 交付边界                                                                                                                                                                                                                                                             |
| ---- | --------------------------------------------------------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| R8.1 | [热点修复与控制面清理](r8-1-hot-path-and-control-cleanup.md)                | **已在 `dev` 完成（`101c6f3`）**：修复 D1 重复开库与 127 参数上限、DO 就绪写锁、公开 ID 全表扫描、HTTP 假可选字段与契约测试门控，合入 [R6](implemented/r6-hash-simplification.md) 去重复哈希                                                                         |
| R8.2 | [常驻 Hybrid 原型与内置服务接线](r8-2-hybrid-runtime-prototype.md)          | **已完成原型验证（GO，2026-12-26）**：隔离验证“常驻 `workerd` + `WorkerLoader` 计算层 + 同进程内置数据服务”全链路 6/6 验收与三组同场压测，无需启用 `PerWorker` 原型，已登记 R8.3/W4 缺口                                                                             |
| R8.3 | [目标表结构与存量数据迁移](r8-3-schema-and-data-migration.md)               | **已在 `dev` 完成（`cf63938`、`e4d6f6a`、`d35fe10`）**：落地单一原子发布/清理事务与 D1 `COMPOUND_SELECT = 5` 预检，完成 Cache、Service Binding、KV、Static Assets 与 D1 切流及离线 DO 迁移与 R8.3 §4 全四类边界验证；显式保留 R2、Queues/Cron、Workflows 与 `DoHost` |
| R8.4 | [旧实现退场、测试收敛与边界决策](r8-4-code-deletion-and-surface-cleanup.md) | **已在 `dev` 完成（`bc04c3c`）**：净减 `6,768` 行（`crates/storage` `-7,661` 行、build-time lock、替换手写 tar/HTTP/1.1、删无用 `hyper-rustls`），扩展便携契约，完成 W4.2 零调用核验、大夹具审计、Crate 合并实测（NO-GO）与 8 项独立产品维护成本量化                 |

## 2. 仓库现状与上游基线（2026-12-26）

当前代码库的主要维护成本集中在跨进程绑定代理、自研存储引擎与自校验清单。2026 年 12 月 26 日对主仓 `cd6a85027` 与 [workerd.lock.json](../packages/runtime/workerd.lock.json) 的初始统计如下：

- **文本与夹具**：Git 跟踪文本增行合计 974,056 行；另有 [`.gitattributes`](../.gitattributes) 标为二进制的 11 个 `upload.multipart` 文件，共 39,510,312 字节（含 936,286 个换行符）。
- **工作区与依赖**：Rust 工作区含 13 个 Crate，`Cargo.lock` 含 806 个包；前端与测试含 24 个 `package.json` 工作区。
- **数据库与触发器**：初始活跃 Refinery 迁移共 38 个 SQL 文件；重放后控制库含 109 张业务表与 310 个触发器，独立 `scheduler` 定义另含 66 个触发器（仓库另保留 26 个旧迁移文件用于历史导入与摘要核对）。
- **运行时 Fork**：正式锁定 Fork 为 `976935249`，相对上游基线 `d37a9a309`（`workerd 2026-12-01`）修改 165 个文件，新增 19,644 行、删除 732 行。
- **Phase 2 完成态补充（`101c6f3`）**：相对 Phase 1 基线（`7bd8132`），`crates/*` Rust 总行数由 `484,670` 变为 `487,234`（含新增测试），Refinery 迁移由 `39` 增至 `40`（控制库新增 `V29__resource_public_id.sql`，索引 `75 → 76`，`0` 新增触发器），默认 `recorded_contracts`（无 `test-support`）由 `0` 项跳过变为 `1` 项通过（9/9 录制夹具），热缓存 `cargo check --workspace` 为 `2.249 s → 2.528 s`、4 核心 crate `cargo test --no-run --lib` 为 `0.942 s → 0.915 s`；完整对照见 [R8.1 §6](r8-1-hot-path-and-control-cleanup.md#6-phase-2-实施前后实测对照)。

上游 `d37a9a309` 已在 `third_party/workerd/src/workerd/server/` 内置多项核心服务。下表列出核实结果与接管状态：

| 上游能力                                 | 上游源码位置（相对 `third_party/workerd/src/workerd/`） | 接管状态与前提                                                                                       |
| ---------------------------------------- | ------------------------------------------------------- | ---------------------------------------------------------------------------------------------------- |
| 静态 `Worker` 与 `Service` 绑定          | `server/workerd.capnp`                                  | **Phase 6 已切流（`cf63938`）**：标准可传递 `Fetcher` + `DynamicServiceDispatcher`                   |
| KV（`/workerd/kv.js`）                   | `server/kv/kv.js`（797 行）                             | **Phase 6 已切流（`e4d6f6a`）**：固定 `uniqueKey`、离线 DO 迁入含 TTL/大值/WAL 验收通过              |
| D1（`/workerd/d1.js`）                   | `server/d1/d1.js`（293 行）                             | **Phase 6 已切流（`d35fe10`）**：在线备份合并 WAL、`COMPOUND_SELECT = 5` 预检与 Time Travel 桥接通过 |
| 静态资源（`AssetsService`）              | `server/workerd.capnp`、`server/server/services/`       | **Phase 6 已切流（`e4d6f6a`）**：同进程资产宿主，本地/S3 物化、路由与回滚验收通过                    |
| Cache API（`CacheDirectory`）            | `server/server/services/cache.rs`                       | **Phase 6 已切流（`cf63938`）**：按 `CacheIdentity` 隔离每 Worker 缓存目录                           |
| 原生 DO 与 `AlarmScheduler`              | `api/actor.c++`、`server/alarm-scheduler.c++`           | **显式保留 `DoHost`**：保留旧字符串 ID、代际、租户 Facet 与 Alarm 语义，与内置 KV/D1 DO 共存         |
| Queues 与 Cron                           | `server/queues/queues.js`、`server/cron/cron.js`        | **显式保留现网调度**：保留动态运行期消费者/Cron 派发、暂停、重试租约、DLQ 与在途状态语义             |
| Workflows（`/workerd/workflows.js`）     | `server/workflows/workflows.js`（1,974 行）             | **显式保留现网运行器**：保留按运行实例锁定历史 `version_id`、旧密钥唤醒与补偿语义                    |
| R2（`/workerd/r2.js` + `ClusterBucket`） | `server/r2/r2.js`、`server/server/services/bucket.rs`   | **显式保留现网后端**：上游忽略 SSE-C 且本地单片上限 `64 MiB`，继续由现有本地/S3 后端承载             |
| 容器引擎（`localDocker`）                | `server/container-client.c++`                           | 独立核对镜像管理、存储配额、快照和恢复语义后再评估替换 Broker                                        |
| Rate Limiting（`/workerd/ratelimit.js`） | `server/ratelimit/ratelimit.js`（121 行）               | 验证配置接线后可作为新增标准绑定交付                                                                 |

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
- **Hybrid 延迟与可靠性（Arm C vs Arm B）**：`kv_get` `p50` `144.29 → 11.67 ms`、`d1_select_serial` `9.05 → 1.57 ms`、`service_http` `100.84 → 8.56 ms`、`service_rpc` `91.83 → 8.25 ms`、`do_fetch` `163.25 → 52.76 ms`；50 租户稳态混合负载 `1,110 → 14,988 reqs / 15 s`（`13.5×`）；8 路并发 `cache_miss` 错误由 `11 / 27` 次（Arm A / B）降至 `0 / 600`。（注：以上为端到端实测值；Arm C 直接将 HTTP 送达 `workerd`，省去了 `ocd` 反向代理跳——在 `http_echo` 中约 `28–30 ms`——且使用轻量 Bun 原型控制进程。不以固定 `30 ms` 差值外推统一加速区间，同入口基准下的加速倍数需另行实测。）
- **内存与零断连切流**：`workerd` 自身 RSS 在三个阶段均低于 Arm B（`T0 79.5 vs 83.3`、`T1 204.0 vs 253.7`、`T2 671.0 vs 684.9 MiB`；Arm C 合计 RSS `728.6 MiB` 另含 Bun 轻量原型控制进程 `57.6 MiB`，不可直接等同完整内嵌 `ocd` `238.2 MiB`）。发版切流至首个有效 `v2` 200 为 `46.1 ms`（Arm B `160.0 ms`），三组在途 `v1` 排空及邻居慢请求 / SSE / WebSocket 均为 `0` 断连、`0` 序号缺口。

## 4. 与现有待实施方案的协同

- **[R5 升级可靠性](r5-upgrade-reliability.md)**：Phase 6（R8.3）已复用 R5 只读预检、副本准备、停写同步、切换与故障恢复流程，实测验证存量 KV/D1/Assets Worker 无需重建即可读写原资源、崩溃恢复并回滚。
- **[R6 简化哈希](implemented/r6-hash-simplification.md)**：已随 Phase 1（`81a0f7c`）与 Phase 2（`101c6f3`）全部完成并归档，解除版本摘要对根目录 `bun.lock` 等构建输入的依赖，并消除 R2、静态清单与 Worker 上传的重复哈希。
- **[R7 替换 Dashboard](implemented/r7-dashboard-replacement.md)**：已随 Phase 8（`2749b34`）完成并归档；继续通过 OCD 同源会话与 `/client/v4` 管理面提供资源发现、鉴权与操作路由。
- **[W4 workerd fork 收薄](workerd/w4-thin-fork.md)**：Phase 4 与 Phase 7 核验已证实 W1/W2/`openComputeBindings`/`openComputeCache`/Python 快照接线需保留，主仓已无 Service-only 策略调用方（精确待删清单与 `DoHost` 共享符号见 [W4 §9](workerd/w4-thin-fork.md#9-phase-7r84w42-调用方核验与下一版正式-fork-pin-待删清单)）；正式 `workerd.lock.json` pin 变更按 `AGENTS.md` 等待显式授权。
- **[I202](implemented/i202-cf-python-and-docs.md) 与 [I203](implemented/i203-worker-languages.md)**：应用构建与官方 `cf` 单一入口保持不变，不与数据面替换捆绑；Phase 4 与 Phase 5（`952c3cf`，I202/I203 已归档）一致证实 Dynamic Python 在 1 s 启动限制下必须走专用快照 prepare/restore。

## 5. 过度设计审查项处置索引

审查识别出的问题按风险与收益分为四类处置：`先做` 归入 R8.1 独立交付（已在 `101c6f3` 完成）；`原型` 已在 R8.2 完成同输入对照验证（GO）；`迁移` 已在 R8.3（`cf63938`、`e4d6f6a`、`d35fe10`）完成已接管产品切流并明确保留边界；`决策` 归入 R8.4 量化维护成本并维持现状。

| 类别与审查项                                                            | 源码落点                                                                                   | 处置                                             | 对应章节             |
| ----------------------------------------------------------------------- | ------------------------------------------------------------------------------------------ | ------------------------------------------------ | -------------------- |
| D1 单次查询 5 次开库与参数上限 `32`                                     | `crates/service/src/d1_coordinator.rs`、`crates/storage/src/d1/hardening.rs`               | 已完成（`101c6f3`）                              | R8.1 §1              |
| D1 复合 `SELECT` 上限 `100 → 5` 收紧                                    | `crates/storage/src/d1/hardening.rs`、`crates/storage/src/upgrade_preflight/products.rs`   | 已完成（`cf63938`、`d35fe10`）                   | R8.1 §1、R8.3 §3     |
| DO 已就绪对象每次调用两次全局写锁                                       | `crates/storage/src/durable_objects/{namespaces,objects}.rs`                               | 已完成（`101c6f3`）                              | R8.1 §2              |
| 公开资源 ID 每次请求枚举算 SHA-256                                      | `crates/storage/refinery-migrations/control/V29__resource_public_id.sql`、`cloudflare_v4/` | 已完成（`101c6f3`）                              | R8.1 §3              |
| `HttpState` 12 项必选字段包在 `Option` 中                               | `crates/service/src/http/state.rs`                                                         | 已完成（`101c6f3`）                              | R8.1 §4              |
| Handler 手写错误展开与随机 `request_id` 假幂等                          | `crates/service/src/cloudflare_v4/extract.rs`、`cloudflare_v4/`                            | 已完成（`101c6f3`）                              | R8.1 §4              |
| R2 五重哈希、静态清单重复序列化、构建清单耦合                           | `crates/artifacts/src/r2.rs`、`crates/workers/src/`                                        | 已完成（`81a0f7c`、`101c6f3`）                   | R8.1 §5（同 R6）     |
| 录制契约测试受 `test-support` 特性门控                                  | `crates/service/tests/recorded_contracts.rs`、`Cargo.toml`                                 | 已完成（`101c6f3`）                              | R8.1 §5              |
| 计算加载拓扑（常驻 `Hybrid` vs `PerWorker`）                            | `packages/runtime/`、`crates/runtime/`                                                     | 已验证（GO：`Hybrid`）                           | R8.2 §1、§5–§6       |
| 动态 Worker 原生绑定构造与运行期密钥下发                                | `third_party/workerd/src/workerd/api/worker-loader.c++`、`runtime_source.rs`               | 已完成（Phase 4 / Phase 6）                      | R8.2 §2、§5          |
| KV、D1、Cache、Assets、Service 绑定双重代理                             | `packages/runtime/src/`、`crates/storage/src/`、`crates/service/src/`                      | 已完成切流（`cf63938`、`e4d6f6a`、`d35fe10`）    | R8.2 §3、R8.3 §3、§5 |
| Queues、Cron、Workflows 跨进程调度与历史版本                            | `crates/storage/src/scheduler/`、`crates/service/src/scheduler/`                           | 显式保留现网（动态派发与历史 `version_id` 锁定） | R8.3 §3、§5          |
| R2 SSE-C、超过 64 MiB 分片与本地缓存配置                                | `crates/service/src/r2_backend*`、`run/startup.rs`                                         | 显式保留现网（SSE-C 与 `>64 MiB` 分片合同）      | R8.3 §3、§5          |
| `DoHost`、旧 64 位 DO ID、Alarm 表与事务外发                            | `packages/runtime/src/durable-objects/`、`crates/storage/src/durable_objects/`             | 显式保留现网（旧 ID/Facets，与内置 DO 共存）     | R8.3 §3、§5          |
| 控制库发布/清理事务约束与跨库备份边界                                   | `crates/storage/src/worker_repository/{lifecycle,retention}.rs`、`upgrade_migrate/`        | 已完成（`cf63938`、`e4d6f6a`、`d35fe10`）        | R8.3 §1–§5           |
| 静态配置编译缓存、内嵌包重验、手写 tar/HTTP                             | `crates/runtime/build.rs`、`crates/service/src/{gateway_control,support_bundle}.rs`        | 已完成（`bc04c3c`）                              | R8.4 §1、§5          |
| `gate.py`、自校验能力 JSON、二进制大夹具、Crate 合并                    | `test/`、`openapi/`、`share/`、`crates/`                                                   | 已完成评估（夹具审计 + Crate 合并 NO-GO）        | R8.4 §3.4–§3.5       |
| 多实例、Windows、HostExtension、OCR、AI Search、Artifacts、SDK、Website | 各对应模块与子仓库                                                                         | 决策（已量化 8 项维护成本，现阶段全部保留不变）  | R8.4 §4              |
