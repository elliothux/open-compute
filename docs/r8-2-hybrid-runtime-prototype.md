# R8.2 常驻 Hybrid 原型与内置服务接线

**待实施。** 本阶段在隔离目录构建并验证常驻 `Hybrid` 原型（常驻单 `workerd` 进程 + `WorkerLoader` 计算层 + 同进程内置数据服务）。原型不接生产数据目录。原型用于证明进程启动后可新建资源、改绑定、换密钥、唤醒旧版本任务且不打断同实例其他 Worker，再与现网架构同场对比性能与内存。

## 1. 计算与数据拓扑选型依据

2026 年 12 月 26 日在本机（macOS arm64，使用与上游基线同系列的 `@cloudflare/workerd-darwin-arm64@1.20261129.1`）对三种候选拓扑完成了初步隔离实验：

- **单进程全静态整代重启（已排除为默认方案）**：50 个静态 Worker 配齐内置 KV、D1、R2、Queues、Cache 与 Assets 时，进程到 `--control-fd` `listen` 耗时 `111.9–142.0` 毫秒。但当实例内存在一个 1.5 秒在途请求时，三次“发 `SIGTERM` 等排空 → 启动新进程 → 新 HTTP 请求成功”总耗时分别为 `1,534.3`、`1,532.5`、`1,534.2` 毫秒（其中新进程启动占 `16.9–21.6` 毫秒）。发版单个 Worker 会连带阻塞无关 Worker 并中断其长连接。
- **常驻数据进程 + 每 Worker 独立蓝绿进程（作为备选）**：数据进程启动 `136.8` 毫秒（RSS `62.4 MiB`），裸租户进程启动 `18.7–19.5` 毫秒（RSS `54.2 MiB`）。蓝绿拉起新版本不会打断 1.5 秒在途请求与邻居请求，但跨 Unix Socket 桥接使单次 KV `get` 与 D1 `SELECT` 耗时升至 `613.3` 与 `423.3` 微秒。多进程方案还需配懒启动与空闲回收（[P28](p28-platform-follow-ups.md)），并单独证明蓝绿重叠与缩零期间 DO 的单一执行者语义。
- **常驻单进程 `Hybrid`（首选验证方向）**：同一进程内静态父 Worker 与动态子 Worker 访问同一内置 D1（串行 500 条 `SELECT`，交替 7 轮取中位数），耗时分别为 `113.37` 与 `131.71` 微秒/条。访问第 1 个子 Worker 后 RSS 为 `47.6 MiB`，访问 50 个不同子 Worker 后为 `142.9 MiB`，二轮连续查询后时点读数为 `276.5 MiB`。

基于上述数据，R8.2 优先在正式锁定 Fork 上打通完整 `Hybrid` 原型。只有当 `Hybrid` 在隔离压测中暴露出无法接受的事件循环阻塞或内存增长时，才启动 `PerWorker` 原型对照。

## 2. 运行期动态资源、原生绑定与版本密钥交付

常驻 `workerd` 启动后不因新建资源、改绑定、换密钥或发版而重启。因此，原型不应依赖仅在启动期读取的静态租户配置或 `fromEnvironment` 环境变量。

原型按以下三步把动态资源交给租户 Worker：

1. **保留宿主构造通道**：原版 `kv.c++`（第 140 行）与 `r2-bucket.c++`（第 792 行）拒绝经 `WorkerCode.env` 序列化。原型沿用正式 Fork [worker-loader.c++](../third_party/workerd/src/workerd/api/worker-loader.c++) 第 799 行的 `openComputeBindings` 与 [native-construction.ts](../packages/runtime/src/bindings/native-construction.ts)，从宿主 `Fetcher` 构造原生绑定。
2. **按请求取入口并传参**：`WorkerStubChannel` 属于请求级 I/O 对象，不应存入全局 `Map` 跨请求复用。`loader-host` 每次请求向 `LOADER.get()` 取入口，并用 `ctx.exports` 附带 `{ namespace }`、`{ database }` 等动态 `props`。
3. **按版本下发快照与密钥**：复用 [runtime_source.rs](../crates/workers/src/runtime_source.rs) 第 207 行通路，经 `0700` 目录下的 `source.sock` 按 `version_id` 下发模块、绑定与解密后的版本密钥。已删除版本的引用在权限边界失效。

## 3. 各产品接入内置服务的补齐清单

- **DO 与 Alarm（第一阶段保留 `DoHost`）**：原型保留 [config.capnp](../packages/runtime/config.capnp) 第 282 行 `DoHost`、[namespaces.rs](../crates/storage/src/durable_objects/namespaces.rs) 第 342 行 `hostKey` 与 [host.ts](../packages/runtime/src/durable-objects/host.ts) 第 406 行租户 Facet。这部分代码计入维护预算，不与原生 DO 替换混做。
- **KV 与 D1**：将 `loader-host` 的 KV 与 D1 `Fetcher` 直连同进程内置 `/workerd/kv.js` 与 `/workerd/d1.js`。内部管理入口同步暴露供 `/client/v4` 调用的读写、列举、批量操作与 SQL 导出，省去双层私有帧和 `bindings.sock` 往返。
- **Cache API**：对照 [cache_backend.rs](../crates/service/src/cache_backend.rs) 第 528 行 `CacheIdentity` 与上游 `server/services/cache.rs` 第 108–121 行命名规则。明确各 Worker 作用域在 `CacheDirectory` 下的隔离映射，验证同 Worker 跨版本共享、异 Worker 隔离。
- **Static Assets 与 Service Bindings**：验证本地封装对象解包与 S3 对象物化到不可变目录后，交由原生 `AssetsService` 托管路由与纯静态部署。实测无状态 Service Binding 的 HTTP、JS RPC、流取消与深度限制，并验证内置 `/workerd/ratelimit.js`。
- **Queues 与 Cron**：上游 `queues.js` 第 90 行与 `cron.js` 第 14–26 行默认读取静态绑定。原型应补齐运行期增改消费者、暂停投递、重试转死信（DLQ）、重启租约恢复，以及 Cron 更新、错过触发与去重。
- **Workflows**：上游 `server/config.rs` 第 1217–1244 行与 `workflows.js` 第 613–620 行绑定固定入口。原型应按实例记录的 `version_id` 经 `LOADER` 动态加载旧代码、旧绑定、旧密钥和失败补偿函数，并保留 [workflows/integrity.rs](../crates/storage/src/workflows/integrity.rs) 第 125 行引用保护。
- **R2（暂留现网后端）**：上游 `r2.js` 第 61–63 行忽略 `ssecKey`（返回缺少 `ssecKeyMd5`），本地 `bucket.rs` 第 85 行限制单片 `64 MiB`。在原生 `CF-R2-Request` 流式后端通过 SSE-C、超 `64 MiB` 分片、Range 与本地/S3 验收前，保留现网后端。

## 4. 全链路原型验收步骤

在常驻 `workerd` 不重启的前提下执行以下步骤。全程只验证可观察行为，不应在响应、日志或断言中打印密钥明文：

1. 启动隔离 `ocd` 与常驻 `Hybrid` `workerd` 进程。
2. 创建第一组 KV、D1、Queue 资源并部署绑定密钥 `S`（值 1）的版本 `v1`。
3. 触发 `v1` 执行一次 DO Alarm，并让一个 Workflow 完成第一步写入后进入等待事件休眠。
4. 不重启进程，创建第二组同名键异值的 KV、D1 资源，轮换密钥 `S` 为值 2 并切换流量至 `v2`。
5. 从 `/client/v4` 与 `v2` 入口双向读写，确认两侧均指向第二组资源且使用密钥值 2。
6. 运行版本清理并重启进程，再向步骤 3 的休眠 Workflow 发送唤醒事件。
   结果：Workflow 按 `v1` 代码、第一组资源与密钥值 1 完成后续步骤及失败补偿，第一步不重复执行。
7. 将部署回滚到 `v1` 并重启，确认恢复第一组资源与密钥值 1，且旧引用不能访问第二组资源。
8. 按 [R8 总纲第 3 节](r8-runtime-data-plane-simplification.md#3-三组同场性能与可靠性验收方法) 运行 50 Worker 压测与邻居慢请求 / SSE / WebSocket 零意外断连检查。
