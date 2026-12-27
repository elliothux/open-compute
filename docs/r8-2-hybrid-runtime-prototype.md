# R8.2 常驻 Hybrid 原型与内置服务接线

**已完成隔离原型验证，架构决策为 GO（采用常驻 `Hybrid`，无需启动 `PerWorker` 原型，2026-12-26）。** 本阶段在隔离目录（`.temp/r8-2-prototype/` 与 `.temp/r8-2-bench/`，不接生产数据目录、不改动源码树）基于正式锁定 `workerd 2026-12-01` 跑通了常驻单进程 `Hybrid`（常驻 `workerd` + `WorkerLoader` 计算层 + 同进程内置数据服务）全链路 6 项验收与三组同场压测。实测确认进程启动后可零重启新建资源、改绑定、轮换密钥、唤醒锁定旧版本的休眠 Workflow 且不打断同实例其他 Worker 的长连接，同时明确了移交 R8.3 与 W4 处理的 5 项边界缺口。

## 1. 计算与数据拓扑选型依据

2026 年 12 月 26 日在本机（macOS arm64，使用与上游基线同系列的 `@cloudflare/workerd-darwin-arm64@1.20261129.1`）对三种候选拓扑完成了初步隔离实验：

- **单进程全静态整代重启（已排除为默认方案）**：50 个静态 Worker 配齐内置 KV、D1、R2、Queues、Cache 与 Assets 时，进程到 `--control-fd` `listen` 耗时 `111.9–142.0` 毫秒。但当实例内存在一个 1.5 秒在途请求时，三次“发 `SIGTERM` 等排空 → 启动新进程 → 新 HTTP 请求成功”总耗时分别为 `1,534.3`、`1,532.5`、`1,534.2` 毫秒（其中新进程启动占 `16.9–21.6` 毫秒）。发版单个 Worker 会连带阻塞无关 Worker 并中断其长连接。
- **常驻数据进程 + 每 Worker 独立蓝绿进程（已验证无需启用）**：数据进程启动 `136.8` 毫秒（RSS `62.4 MiB`），裸租户进程启动 `18.7–19.5` 毫秒（RSS `54.2 MiB`）。蓝绿拉起新版本不会打断 1.5 秒在途请求与邻居请求，但跨 Unix Socket 桥接使单次 KV `get` 与 D1 `SELECT` 耗时升至 `613.3` 与 `423.3` 微秒。多进程方案还需配懒启动与空闲回收（[P28](implemented/p28-platform-follow-ups.md)），并单独证明蓝绿重叠与缩零期间 DO 的单一执行者语义。
- **常驻单进程 `Hybrid`（已验证通过，正式选定）**：初步实验测得同进程内静态父 Worker 与动态子 Worker 串行 500 条 D1 `SELECT` 耗时分别为 `113.37` 与 `131.71` 微秒/条；后续在 Linux x86_64 同机正式锁定 Fork 上完成全链路 6 项验收与三组同场对照（见第 5–6 节），未出现不可接受的事件循环阻塞或内存失控，因此不启动 `PerWorker` 原型。

## 2. 运行期动态资源、原生绑定与版本密钥交付

常驻 `workerd` 启动后不因新建资源、改绑定、换密钥或发版而重启。因此，原型不依赖仅在启动期读取的静态租户配置或 `fromEnvironment` 环境变量。

原型按以下三步把动态资源交给租户 Worker：

1. **保留宿主构造通道**：原版 `kv.c++`（第 140 行）与 `r2-bucket.c++`（第 792 行）拒绝经 `WorkerCode.env` 序列化。原型沿用正式 Fork [worker-loader.c++](../third_party/workerd/src/workerd/api/worker-loader.c++) 第 799 行的 `openComputeBindings` 与 [native-construction.ts](../packages/runtime/src/bindings/native-construction.ts)，从宿主 `Fetcher` 构造原生绑定；`/workerd/ratelimit.js` 则可直接作为标准 `Fetcher` 随 `WorkerCode.env` 传递。
2. **按请求取入口并传参**：`WorkerStubChannel` 属于请求级 I/O 对象，不存入全局 `Map` 跨请求复用。`loader-host` 每次请求向 `LOADER.get()` 取入口，并用 `ctx.exports` 附带 `{ namespace }`、`{ database }`、`{ limit, period }` 等动态 `props`。
3. **按版本下发快照与密钥**：复用 [runtime_source.rs](../crates/workers/src/runtime_source.rs) 第 207 行通路，经 `0700` 目录下的 `source.sock` 按 `version_id` 下发模块、绑定与解密后的版本密钥。每次密钥或绑定变更生成新 `version_id` 与新 `worker_code_sha256`、`route_generation`，隔离体缓存按版本键控、无陈旧闭包；已删除版本的引用在权限边界失效。

## 3. 各产品接入内置服务的补齐清单

- **DO 与 Alarm（第一阶段保留 `DoHost`）**：原型保留 [config.capnp](../packages/runtime/config.capnp) 第 282 行 `DoHost`、[namespaces.rs](../crates/storage/src/durable_objects/namespaces.rs) 第 342 行 `hostKey` 与 [host.ts](../packages/runtime/src/durable-objects/host.ts) 第 406 行租户 Facet，并向 `do-router` 注入同一套同进程 KV/D1/Cache 绑定。这部分代码计入维护预算，不与原生 DO 替换混做。
- **KV 与 D1**：将 `loader-host` 的 KV 与 D1 `Fetcher` 直连同进程内置 `/workerd/kv.js`（独立 `kv-do-storage` + `kv-blobs`）与 `/workerd/d1.js`（独立 `d1-do-storage`）。内部管理入口同步暴露供 `/client/v4` 调用的读写、列举、`GET /metadata/:key`（经 `SHARD.read([key])` 跳过大值读盘）、批量读写删与 `PRAGMA miniflare_d1_export(?,?,?)` SQL 导出，省去双层私有帧和 `bindings.sock` 往返。
- **Cache API**：对照 `crates/service/src/cache_backend.rs` 第 528 行 `CacheIdentity` 与上游 `server/services/cache.rs` 第 108–121 行命名规则，通过 `ScopedCacheTransport` 接入 `openComputeCache` 重写 `CF-Cache-Namespace` 后直连同进程 `CacheDirectory`，实现异 Worker 隔离、同 Worker 跨版本共享（`default` 与具名缓存）、版本隔离（`cross_version_cache: false`）、`cf.cacheKey` 与管理端 `PURGE`。
- **Static Assets 与 Service Bindings**：验证本地解包目录交由原生 `AssetsService` 与只读 `ASSETS_DISK`（`DiskDirectory`）托管的边界差异；通过无状态 `DynamicServiceDispatcher`（标准 `Fetcher` + JS Proxy，零 `open-compute-service.c++` 策略 hook）实测 Service Binding 的 HTTP、JS RPC、异常传播、流取消与递归深度限制，并验证内置 `/workerd/ratelimit.js`。
- **Queues 与 Cron**：实测预声明队列/定时器的零重启切流与 DLQ 重试，并确认未修改的 `/workerd/queues.js` 与 `/workerd/cron.js` 在运行期动态新增队列消费者与任意 Cron 表达式上的静态限制（移交 R8.3 处理）。
- **Workflows**：保留上游 `/workerd/workflows.js` 的持久化步骤日志、休眠 Alarm 与补偿机制，在实例化时向 `meta` 写入锁定版本元数据，经静态 `LOADER_HOST` 动态加载旧 `version_id` 对应的代码、绑定、密钥和补偿函数，并保留 [workflows/integrity.rs](../crates/storage/src/workflows/integrity.rs) 第 125 行 `version_referrers` 防回收引用。
- **R2（暂留现网后端）**：上游 `r2.js` 第 61–63 行忽略 `ssecKey`（返回缺少 `ssecKeyMd5`），本地 `bucket.rs` 第 85 行限制单片 `64 MiB`。在原生 `CF-R2-Request` 流式后端通过 SSE-C、超 `64 MiB` 分片、Range 与本地/S3 验收前，保留现网后端。

## 4. 全链路原型验收步骤

在常驻 `workerd` 不重启的前提下执行以下 8 步（仅步骤 6、7 按测试意图显式重启进程），全程只验证可观察行为，不在响应、日志或断言中打印密钥明文：

1. 启动隔离控制面与常驻 `Hybrid` `workerd` 进程。
2. 创建第一组 KV、D1、Queue 资源并部署绑定密钥 `S`（值 1）的版本 `v1`。
3. 触发 `v1` 执行一次 DO Alarm，并让一个 Workflow 完成第一步写入后进入等待事件休眠。
4. 不重启进程，创建第二组同名键异值的 KV、D1 资源，轮换密钥 `S` 为值 2 并切换流量至 `v2`。
5. 从 `/client/v4` 与 `v2` 入口双向读写，确认两侧均指向第二组资源且使用密钥值 2。
6. 运行版本清理并重启进程，再向步骤 3 的休眠 Workflow 发送唤醒事件。
   结果：Workflow 按 `v1` 代码、第一组资源与密钥值 1 完成后续步骤及失败补偿，第一步不重复执行。
7. 将部署回滚到 `v1` 并重启，确认恢复第一组资源与密钥值 1，且旧引用不能访问第二组资源。
8. 按 [R8 总纲第 3 节](r8-runtime-data-plane-simplification.md#3-三组同场性能与可靠性验收方法) 运行 50 Worker 压测与邻居慢请求 / SSE / WebSocket 零意外断连检查。

## 5. 隔离原型验收实测（六项全通过）

2026 年 12 月 26 日在 Linux x86_64 隔离环境使用正式锁定 `workerd 2026-12-01` 运行 `bun .temp/r8-2-prototype/tests/run-acceptance.mjs`，完整记录见 `.temp/r8-2-prototype/evidence-report.json`，6 项验收全部通过（总耗时约 29 秒，零跟踪源码改动）：

| 验收项                                        | 耗时       | 实测结果                                                                                                                                                                                                                                                                                                                                                                                                                                                                     |
| --------------------------------------------- | ---------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| 1. 核心内置服务与管理面接线                   | `1,644 ms` | `workerd` PID（`386345`）全程不变；KV（inline + `131,072 B` blob + TTL + `/client/v4` CRUD/metadata/bulk）、D1（事务回滚 + `4` 条 SQL 导出）、Cache 隔离、`ratelimit.js`、`DoHost` 与零 C++ policy hook 的 Service Binding（HTTP、JS RPC、异常、chunk 2 流取消、深度上限 8）全部通过                                                                                                                                                                                         |
| 2. 8 步生命周期、密钥轮换与 Workflows 恢复    | `2,840 ms` | 零重启完成 Group 1 → Group 2 与密钥 `S` 轮换，`v2` 与 `/client/v4` 双向一致；`DoHost` `__open_compute_do_alarm` 与 `kv.js`/`workflows.js` 原生 C++ `AlarmScheduler` 零争用共存；GC 删除未锁定版本 `ver_afee0d1db5722ba7`、保留引用版本 `v1`（`ver_e1d6ac851710618b`）；重启（`PID 386345 → 386358`）后休眠 Workflow 按 `v1` + Group 1 + 密钥值 1 完成 Step 2 及失败补偿且 `workflowStep1ExecCount === 1`；回滚 `v1` 并重启（`386358 → 386364`）后恢复 Group 1 且隔离 Group 2 |
| 3. 50 Worker 压测、邻居零断连与 64 隔离体探针 | `9,157 ms` | 激活 50 租户后 `workerd` RSS 从 `88,188 KiB` 升至 `198,560 KiB`（探针后 `229,304 KiB`）；滚动发版切流 `44.59 / 46.10 ms` 期间邻居 1.5 s 慢请求（200）、30 帧 SSE、25 帧 WS 均 `0` 断连、`0` 序号缺口；64 隔离体上限实测见下方缺口                                                                                                                                                                                                                                            |
| 4. Dynamic Python 兼容性（Phase 5 I203 输入） | `9,182 ms` | 无快照直接冷加载在 1 s 启动 CPU 限制下失败（`Worker exceeded CPU time limit.`，`1,889 ms`）；专用快照 prepare/restore 通过（快照 `31,473,456 B`，准备 `6,688 ms`，恢复 `523 ms`，直连同进程 `/workerd/kv.js` 返回 `200`）                                                                                                                                                                                                                                                    |
| 5. Queues 与 Cron 动态分发检查                | `6,120 ms` | 预声明队列经静态 `DynamicQueueDispatcher` 完成 `v1 → v2` 零重启升级并验证重试转 DLQ（`backlog: 1`）；预声明 `* * * * *` Cron 正常触发 `v2`；同时确认运行期动态新增队列/表达式的静态限制                                                                                                                                                                                                                                                                                      |
| 6. 密钥卫生扫描                               | `2 ms`     | 扫描 `workerd.log`、`control.log`、`control.sqlite` 及版本元数据接口，密钥明文泄漏 `0` 处                                                                                                                                                                                                                                                                                                                                                                                    |

### 移交 R8.3 与 W4 处理的五项实测缺口

1. **`AssetsService` 静态根目录与规则**：上游 `services/assets/mod.rs` 在启动期固定单一 `root` 与 `_headers`/`_redirects` 规则且 `AssetsChannel` 不可传递，常驻单进程 `workerd` 无法零重启新增租户 `AssetsService`。R8.3 应基于只读 `ASSETS_DISK`（`DiskDirectory`）+ [router.ts](../packages/runtime/src/assets/router.ts) 托管多租户不可变版本目录，或单独评估动态根目录宿主扩展。
2. **`queues.js` 的 `env.CONSUMERS` 静态求值**：未修改的 `/workerd/queues.js`（第 92–113 行）仅在模块加载期读取静态 `env.CONSUMERS`。实测运行期新建队列可被生产者写入，但原版 `queues.js` 不会投递消费，暂停与批量/重试/DLQ 运行期变更同样无法零重启生效；R8.3 需在持久化注册表与动态分发器上补齐。
3. **`cron.js` 的 `env.CRONS` 静态求值**：未修改的 `/workerd/cron.js`（第 273–286 行）仅在启动期读取静态 `env.CRONS`。静态分发器只能动态路由预声明表达式，不能零重启增删任意新 Cron 表达式；R8.3 需补齐动态调度表、错过触发与去重。
4. **`r2.js` 的 SSE-C 缺失与 64 MiB 分片上限**：上游 `r2.js`（第 61–63 行）忽略 `ssecKey`（缺 `ssecKeyMd5`），`services/bucket.rs`（第 85 行）硬编码单片 `64 MiB` 内存缓冲。在原生流式后端满足 SSE-C 与超 `64 MiB` 分片验收前，继续保留现网 `ocd` R2 后端。
5. **`WorkerLoader` 64 隔离体上限**：`server/loader.rs`（第 242–251 行）硬编码每个 `WorkerLoaderNamespace` 最多 64 个隔离体且仅淘汰 `Rc::strong_count == 1` 的空闲条目。实测跨请求顺序访问 75 个不同 Worker 全部正常淘汰通过（`75/75`），但 70 个并发在途不同 Worker（`64 OK / 6` 失败）或单请求扇出 75 个 Worker（`64 OK / 11` 失败）会触发 `WorkerLoader cache capacity exceeded`。若单实例需承载超过 64 个同时活跃或持长连接的 Worker，W1/W4 应将该上限改为可配置。

## 6. 三组同场基准对照（Baseline vs R8.1 vs Hybrid）

2026 年 12 月 26 日在同一台 Linux x86_64 主机（4 vCPU `Intel(R) Xeon(R) CPU @ 2.00GHz`，`16,011 MiB` 内存，Node `v22.23.5`）上，固定同一份正式锁定 `workerd 2026-12-01` 二进制与完全一致的租户 Worker JS 与 HTTP 负载，对三组实现各执行 3 轮并取中位数（原始数据见 `.temp/r8-2-bench/results.json`）：

- **Arm A（Baseline）**：R8.1 之前的 `ocd`（`7bd8132`，`--release`、`LTO=false`、`codegen-units=16`）。
- **Arm B（R8.1）**：已合入 R8.1 热点修复与 R6 的 `ocd`（`6f4241a`，相同 Cargo 编译参数）。
- **Arm C（Hybrid）**：R8.2 常驻 `Hybrid` 原型（`.temp/r8-2-prototype/server.mjs` + 同进程 `/workerd/kv.js`、`/workerd/d1.js`、`CacheDirectory`、`DynamicServiceDispatcher`、`DoHost`）。

### 6.1 延迟、吞吐与稳态混合负载（3 轮中位数）

| 负载                         | Arm A Baseline（p50 / p95 / p99，吞吐，错）        | Arm B R8.1（p50 / p95 / p99，吞吐，错）         | Arm C Hybrid（p50 / p95 / p99，吞吐，错）        | Hybrid vs R8.1 p50     |
| ---------------------------- | -------------------------------------------------- | ----------------------------------------------- | ------------------------------------------------ | ---------------------- |
| `http_echo`                  | `32.55 / 48.66 / 57.12 ms`，`476.1 rps`，`0`       | `35.15 / 54.06 / 72.02 ms`，`437.5 rps`，`0`    | `4.78 / 11.63 / 12.28 ms`，`2,755.7 rps`，`0`    | `-86.4%`               |
| `kv_put`                     | `117.61 / 184.75 / 286.59 ms`，`62.0 rps`，`0`     | `128.50 / 191.33 / 275.65 ms`，`56.4 rps`，`0`  | `55.42 / 77.78 / 86.37 ms`，`138.4 rps`，`0`     | `-56.9%`               |
| `kv_get`                     | `247.04 / 3,086.70 / 4,212.93 ms`，`28.3 rps`，`0` | `144.29 / 367.76 / 469.60 ms`，`93.0 rps`，`0`  | `11.67 / 25.04 / 31.37 ms`，`1,205.7 rps`，`0`   | `-91.9%`               |
| `kv_list`                    | `97.43 / 330.18 / 526.42 ms`，`58.6 rps`，`0`      | `85.32 / 337.07 / 678.25 ms`，`59.7 rps`，`0`   | `7.84 / 18.95 / 20.45 ms`，`903.8 rps`，`0`      | `-90.8%`               |
| `d1_select_serial`           | `12.11 / 16.71 / 32.20 ms`，`77.9 rps`，`0`        | `9.05 / 14.34 / 22.22 ms`，`99.5 rps`，`0`      | `1.57 / 2.28 / 4.47 ms`，`585.7 rps`，`0`        | `-82.7%`               |
| `d1_select_concurrent`       | `96.16 / 129.97 / 164.61 ms`，`159.7 rps`，`0`     | `62.18 / 97.29 / 159.55 ms`，`242.1 rps`，`0`   | `15.08 / 23.23 / 43.02 ms`，`944.8 rps`，`0`     | `-75.8%`               |
| `d1_insert_serial`           | `40.90 / 145.64 / 277.18 ms`，`17.1 rps`，`0`      | `31.26 / 65.29 / 140.07 ms`，`27.0 rps`，`0`    | `7.97 / 11.97 / 21.41 ms`，`112.3 rps`，`0`      | `-74.5%`               |
| `d1_insert_concurrent`       | `541.36 / 766.47 / 844.42 ms`，`28.7 rps`，`0`     | `382.83 / 579.53 / 616.52 ms`，`38.5 rps`，`0`  | `108.50 / 243.43 / 245.21 ms`，`142.4 rps`，`0`  | `-71.7%`               |
| `cache_miss`                 | `106.26 / 247.71 / 339.71 ms`，`59.6 rps`，`11`    | `121.09 / 352.45 / 459.62 ms`，`46.5 rps`，`27` | `7.39 / 9.08 / 10.81 ms`，`1,024.8 rps`，`0`     | `-93.9%`               |
| `cache_hit`                  | `40.99 / 64.95 / 92.11 ms`，`364.4 rps`，`0`       | `49.35 / 75.53 / 93.99 ms`，`310.3 rps`，`0`    | `8.25 / 10.04 / 23.10 ms`，`1,722.2 rps`，`0`    | `-83.3%`               |
| `service_http`               | `75.37 / 114.65 / 131.80 ms`，`200.8 rps`，`0`     | `100.84 / 155.73 / 207.36 ms`，`151.6 rps`，`0` | `8.56 / 11.44 / 20.16 ms`，`1,768.0 rps`，`0`    | `-91.5%`               |
| `service_rpc`                | `74.99 / 104.67 / 160.80 ms`，`204.4 rps`，`0`     | `91.83 / 135.11 / 178.27 ms`，`165.3 rps`，`0`  | `8.25 / 10.02 / 23.87 ms`，`1,826.4 rps`，`0`    | `-91.0%`               |
| `do_fetch`                   | `150.65 / 216.68 / 312.12 ms`，`49.4 rps`，`0`     | `163.25 / 239.80 / 315.47 ms`，`46.1 rps`，`0`  | `52.76 / 76.71 / 86.84 ms`，`146.0 rps`，`0`     | `-67.7%`               |
| `T2` 50 租户混合负载（15 s） | `1,424` reqs（`94.9 rps`，`p50 173.6 ms`，`0`）    | `1,110` reqs（`74.0 rps`，`p50 232.2 ms`，`0`） | `14,988` reqs（`999.2 rps`，`p50 16.5 ms`，`0`） | `-92.9%`（13.5× 吞吐） |

### 6.2 进程内存（`/proc/<pid>/status` `VmRSS` / `VmHWM`，单位 `MiB`）

| 阶段                  | Arm A Baseline（监督 / workerd / 合计 RSS；HWM） | Arm B R8.1（监督 / workerd / 合计 RSS；HWM） | Arm C Hybrid（监督 / workerd / 合计 RSS；HWM） |
| --------------------- | ------------------------------------------------ | -------------------------------------------- | ---------------------------------------------- |
| `T0` 冷启动           | `217.0 / 83.5 / 300.5`（HWM `300.5`）            | `217.3 / 83.3 / 300.6`（HWM `300.6`）        | `52.8 / 79.5 / 132.3`（HWM `132.4`）           |
| `T1` 激活 50 个租户后 | `222.6 / 250.8 / 473.4`（HWM `473.4`）           | `222.4 / 253.7 / 476.1`（HWM `476.1`）       | `58.1 / 204.0 / 262.1`（HWM `262.1`）          |
| `T2` 稳态混合压测后   | `239.7 / 706.1 / 945.9`（HWM `945.9`）           | `238.2 / 684.9 / 923.1`（HWM `931.9`）       | `57.6 / 671.0 / 728.6`（HWM `729.1`）          |

### 6.3 发版切流与邻居长连接隔离（`v1 → v2 → v1`，3 轮）

| 指标                                        | Arm A Baseline     | Arm B R8.1         | Arm C Hybrid     |
| ------------------------------------------- | ------------------ | ------------------ | ---------------- |
| 发布 API / 触发至首个有效 `v2` 200 响应     | `133.1 / 159.2 ms` | `125.1 / 160.0 ms` | `30.3 / 46.1 ms` |
| 在途 `v1` 1.5 s 请求触发后排空（全 200）    | `1,307.4 ms`       | `1,306.7 ms`       | `1,302.9 ms`     |
| 邻居 1.5 s 慢请求错误数 / `p99` 变化        | `0` / `-13.5 ms`   | `0` / `+5.0 ms`    | `0` / `+1.0 ms`  |
| 邻居 SSE 断连 / 序号缺口（共 360 事件）     | `0 / 0`            | `0 / 0`            | `0 / 0`          |
| 邻居 WebSocket 断连 / 序号缺口（共 360 帧） | `0 / 0`            | `0 / 0`            | `0 / 0`          |

### 6.4 方法学说明与公平解读

- **R8.1 增量已独立验证（Arm B vs Arm A）**：在相同完整 `ocd` 架构下，R8.1 带来明确的 D1 与 KV 热点收益：`d1_select_serial` `-25.3%`、`d1_select_concurrent` `-35.3%`（吞吐 `+51.6%`）、`d1_insert_serial` `-23.6%`（吞吐 `+58.2%`）、`d1_insert_concurrent` `-29.3%`、`kv_get` `-41.6%`（`p99` 由 `4,212.9 ms` 降至 `469.6 ms`）。
- **Arm C 入口代理与监督进程差异**：Arm C 原型将数据面 HTTP 直接送达 `workerd`（省去 `ocd` 的 Axum/mTLS 反向代理跳，该跳在 `http_echo` 中约占 `28–30 ms`），且使用轻量 Bun 原型控制进程（RSS `52.8–58.1 MiB`，对比完整内嵌 `ocd` 的 `217.0–239.7 MiB`）。上述表格与吞吐倍数均为不同入口配置下的端到端实测值，不能用固定 `30 ms` 差值外推出统一加速范围（例如 `kv_put` `p50` `128.50 → 55.42 ms` 原始比值为 `2.32×`，扣除 `30 ms` 后为 `1.78×`；`do_fetch` `163.25 → 52.76 ms` 原始比值为 `3.09×`，扣除 `30 ms` 后为 `2.53×`；而 `d1_select_serial` 基线 `9.05 ms` 本身低于 `30 ms`），代理扣除后的加速倍数需待同入口基准测试实证；同时 50 租户混合负载实测吞吐比为 `14,988 / 1,110 = 13.5×`，8 路并发 `cache_miss`（`caches.default.put`）由 Arm A/B 的 `11/600`、`27/600` 次 HTTP 500 争用错误降至 `0/600`，且 `workerd` 自身 RSS 在三个阶段均更低（`T0 79.5 vs 83.3`、`T1 204.0 vs 253.7`、`T2 671.0 vs 684.9 MiB`）。
