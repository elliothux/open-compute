# R8.1 热点修复与控制面清理

**已在 `dev` 完成（`101c6f3`，2026-12-26）。** 本阶段保持既有数据目录、公开资源 ID 和进程模型不变，消除了 D1 重复开库、DO 就绪写锁、公开 ID 全表扫描、`HttpState` 假可选字段、随机 `request_id` 假幂等与重复哈希，并让录制契约测试脱离 `test-support` 门控成为默认检查。

## 1. D1 单次操作复用连接与函数参数上限对齐

此前 [d1_coordinator.rs](../crates/service/src/d1_coordinator.rs) 的 `execute_blocking_inner` 执行一次普通查询会打开同一 SQLite 文件 5 次，在 [engine.rs](../crates/storage/src/d1/engine.rs) 与 [hardening.rs](../crates/storage/src/d1/hardening.rs) 中重复设置限制与 PRAGMA。已在 `101c6f3` 完成两项改动：

1. **单次操作内复用连接**：`D1Engine::from_record` 在单次打开并加固 SQLite 连接后完成 `migrate` 与 `verify_identity_metadata`，通过 `with_connection` 在同一连接上复用前后 `session_version`、[execution.rs](../crates/storage/src/d1/execution.rs) 查询/批处理/迁移、导入、快照检查点与在线备份；`restore_in_place` 与崩溃恢复 `complete_ingest` 在替换文件前关闭并重置缓存连接。已覆盖查询、回滚、配额超限与恢复回归测试。
2. **放宽函数参数上限**：已将 [hardening.rs](../crates/storage/src/d1/hardening.rs) 中的 `SQLITE_LIMIT_FUNCTION_ARG` 从 `32` 提高至 `127`，对齐 [Cloudflare D1 官方限制](https://developers.cloudflare.com/d1/platform/limits/) 与上游 `workerd/util/sqlite.c++`，并补齐 33/127/128 参数回归用例。

**警告：** `SQLITE_LIMIT_COMPOUND_SELECT` 在 R8.1 中保持 `100`，未直接改为 `5`。如果存量数据库含有 6 项 `UNION ALL` 视图，在限制 `5` 下冷启动解析 `sqlite_schema` 会返回 `SQLITE_CORRUPT`，导致同库无关普通表也无法读取，并触发 `persist_corruption` 将完好数据库持久标为 `ResourceAvailability::Unavailable`（`D1_DATABASE_CORRUPT`）。该项收紧随 [R8.3](r8-3-schema-and-data-migration.md) 的升级预检一起交付。

## 2. 已就绪 Durable Object 改走只读快路径

已在 `101c6f3` 消除已就绪 DO 每次调用前后的两次全局 SQLite 写锁争用：

1. [namespaces.rs](../crates/storage/src/durable_objects/namespaces.rs) 的 `authorize_dispatch` 先用 `with_read` 查询对象当前代际与状态；若记录已存在且为当前有效代际的 `Ready` 状态，直接返回授权结果，不开启写事务。
2. [objects.rs](../crates/storage/src/durable_objects/objects.rs) 的 `finish_object_create` 先用 `with_read` 检查目标 `(namespace_id, object_id, generation)`；若状态已为 `Ready`，直接返回记录，仅当状态仍为 `Creating` 时才进入 `with_immediate` 执行条件更新。
3. 在 [durable_object_dispatch_tests.rs](../crates/storage/src/durable_object_dispatch_tests.rs) 中覆盖外部 `BEGIN IMMEDIATE` 写锁下就绪读快路径、首次并发创建、删除后同名重建与旧 `generation` 请求拒绝；同时修复 `durable_object_alarm_repair_tests.rs` 对 V27–V29 迁移回滚的兼容。

## 3. 公开资源 ID 原地回填与唯一索引

已在 `101c6f3` 保持既有 32 位十六进制公开 ID（由实例、资源类型与内部 UUID 派生）与存储目录不变的前提下消除全表 SHA-256 扫描：

1. 追加控制库迁移 [V29__resource_public_id.sql](../crates/storage/refinery-migrations/control/V29__resource_public_id.sql)，在 `resources` 表新增 `public_id TEXT` 列及局部唯一索引 `resources_public_id(kind, public_id) WHERE public_id IS NOT NULL`（不新增触发器，不修改 V1–V28）。
2. 在 [resources.rs](../crates/storage/src/resources.rs) 提供统一的 `public_resource_id` 与 `backfill_public_ids`，于 `migrations::apply`、`upgrade_preflight`、`upgrade_migrate` 一次性回填既有行，新行写入时直接落库。
3. [accounts.rs](../crates/service/src/cloudflare_v4/accounts.rs) 复用存储层派生函数，[kv.rs](../crates/service/src/cloudflare_v4/kv.rs)、[d1.rs](../crates/service/src/cloudflare_v4/d1.rs)、`vendor` 与 `containers` 改为按 `get_by_public_id` / `get_namespace_by_public_id` 索引查询，删除旧线性扫描 `storage::resolve_resource_id`，并用 `EXPLAIN QUERY PLAN` 单测验证命中 `USING INDEX resources_public_id`。

## 4. HTTP 状态收紧、提取器试点与无效幂等清理

### 收紧必选组件类型

已在 `101c6f3` 将 [http/state.rs](../crates/service/src/http/state.rs) 中的 `v4_instance_context`、`platform_storage`、`worker_api`、`kv_api`、`r2_api`、`d1_api`、`artifact_api`、`queue_api`、`workflow_api`、`scheduler`、`cache_images_api` 与 `search_api` 共 12 项全部从 `Option<Arc<...>>` 收紧为直接持有 `Arc<...>`（仅 Browser Run 与 Containers 保持 `Option`），提供统一的测试构造辅助 [http/test_builder.rs](../crates/service/src/http/test_builder.rs)，并删除管理端 Handler 中对应的 `Unavailable` 空分支。

### 统一请求提取器与错误返回

已在 [cloudflare_v4/extract.rs](../crates/service/src/cloudflare_v4/extract.rs) 落地 `ApiError`、`V4Auth<P>`、`V4Account<P>`、`V4AccountNoQuery<P>` 与 `json_body*` 提取器，并率先迁移 `kv.rs`、`kv/values.rs`、`kv/bulk.rs`、`d1.rs`、`accounts.rs` 与 `vectorize/indexes.rs` 改用 `?` 传播错误，通过单测验证 HTTP 状态码、Cloudflare 错误码、`x-open-compute-request-id` 与 `Retry-After` 头完全一致。

### 区分真实幂等与随机请求 ID

已将 [kv.rs](../crates/service/src/cloudflare_v4/kv.rs)、[d1.rs](../crates/service/src/cloudflare_v4/d1.rs)、[queues.rs](../crates/service/src/cloudflare_v4/queues.rs)、[vectorize/indexes.rs](../crates/service/src/cloudflare_v4/vectorize/indexes.rs) 与 [ai_search/namespaces.rs](../crates/service/src/cloudflare_v4/ai_search/namespaces.rs) 迁至 `create_direct`，移除以随机 `request_id.to_string()` 充当 `idempotency_key` 的假幂等路径及不可达 `Replay` 分支。

保留的确定性幂等路径：

- [vendor/backups.rs](../crates/service/src/cloudflare_v4/vendor/backups.rs) 从请求读取的显式幂等键；
- [kv_backup.rs](../crates/service/src/kv_backup.rs) 与 [d1_backup.rs](../crates/service/src/d1_backup.rs) 的备份恢复重放；
- [r2.rs](../crates/service/src/cloudflare_v4/r2.rs) 按桶名 `PUT` 的 `put_idempotency_key`。

## 5. 合入 R6 单次哈希与解耦录制契约门禁

- **去重复哈希与本地缓存核查**：[R6](implemented/r6-hash-simplification.md) 全量（§1 于 `81a0f7c`，§2–§4 于 `101c6f3`）已交付并归档，覆盖部署摘要解耦、R2 普通 `PUT` 按需摘要、静态资源清单单次规范字节复用、Worker 上传 `CanonicalBundle` 直传与周边模块清理。核查 [run/startup.rs](../crates/service/src/run/startup.rs) 确认 `R2ObjectStore` 直接走 `ObjectBackend`，无 `ArtifactCache` 双写；`ArtifactCache` 仅服务于 `CacheBindingService`、`AssetBindingService`、`RuntimeSource`、`ContainerImages`/`Containers` 与 `ocd cache clean`。
- **解耦 `recorded_contracts`**：已从 [crates/service/Cargo.toml](../crates/service/Cargo.toml) 移除 `recorded_contracts` 的 `required-features = ["test-support"]`，移除 [recorded_contracts.rs](../crates/service/tests/recorded_contracts.rs) 的 `#![cfg(feature = "test-support")]` 与 `MockS3` 依赖，改为通过 `platform_process::spawn_portable` 启动生产模式 `ocd portable`，并在结束时断言全部至少 `9` 项真实 Cloudflare 录制夹具执行通过。

## 6. Phase 2 实施前后实测对照

以下数据采自同机脚本 `.temp/phase2-baseline/{baseline-81a0f7c,after-phase2}.json`，对比 Phase 1 基线（`7bd8132`，`81a0f7c` 之后）与 Phase 2 完成态（`101c6f3`）：

| 指标                                               | Phase 1 基线（`7bd8132`）              | Phase 2 完成态（`101c6f3`）            | 变化                                         |
| -------------------------------------------------- | -------------------------------------- | -------------------------------------- | -------------------------------------------- |
| 跟踪文本文件数 / 总行数                            | `3,140` / `1,922,297`                  | `3,143` / `1,924,868`                  | `+3` 文件 / `+2,571` 行                      |
| `crates/*` Rust 总行数（12 crates / 13 members）   | `484,670`                              | `487,234`                              | `+2,564` 行（含新增回归与契约测试）          |
| `Cargo.lock` 包数                                  | `806`                                  | `806`                                  | `0`                                          |
| Refinery 迁移总数 / 控制库迁移数                   | `39` / `28`                            | `40` / `29`                            | `+1`（`V29__resource_public_id.sql`）        |
| 控制库内存重放对象（表 / 触发器 / 索引 / 视图）    | `110` / `310` / `75` / `1`             | `110` / `310` / `76` / `1`             | `+1` 索引（`resources_public_id`），0 触发器 |
| 热缓存 `cargo check --workspace`                   | `2.249 s`（`rc=0`）                    | `2.528 s`（`rc=0`）                    | `+0.279 s`                                   |
| 热缓存 `cargo test --no-run --lib`（4 核心 crate） | `0.942 s`（`rc=0`）                    | `0.915 s`（`rc=0`）                    | `-0.027 s`                                   |
| `target/debug/ocd` 体积                            | `1,663.17 MiB`                         | `1,665.49 MiB`                         | `+2.32 MiB`                                  |
| 默认 `recorded_contracts`（无 `test-support`）     | `0` 项（`rc=101`，受特性门控跳过）     | `1` 项（`rc=0`，9/9 录制夹具全部通过） | 默认契约门禁已启用                           |
| `open-compute-artifacts` `r2::`                    | `13 passed`（`101.752 s`，含首次编译） | `15 passed`（`3.327 s`，热运行）       | 按需哈希 + 2 项新测试                        |
| `open-compute-workers` `assets::`                  | `7 passed`（`41.809 s`，含首次编译）   | `8 passed`（`1.012 s`，热运行）        | 单次规范字节复用 + 1 项新测试                |
| `open-compute-storage` `durable_objects::`         | `15 passed / 1 failed`（`42.817 s`）   | `18 passed / 0 failed`（`66.203 s`）   | 修复 V27+ 回滚失败 + 2 项快路径回归测试      |
| `open-compute-storage` D1 CRUD+batch（2 项）       | `2 passed`（`0.733 s`）                | `2 passed`（`1.029 s`）                | 2/2 通过                                     |
| `open-compute-storage` `catalog_page_tests::`      | `3 passed`（`0.421 s`）                | `3 passed`（`0.458 s`）                | 3/3 通过                                     |
