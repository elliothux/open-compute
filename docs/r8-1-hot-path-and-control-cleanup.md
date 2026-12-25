# R8.1 热点修复与控制面清理

**待实施。** 本阶段不改数据目录、公开资源 ID 和进程模型。`ocd` 直接消除热路径上的重复开库、冗余全局写锁、全表哈希扫描和重复摘要计算，并让录制契约测试成为默认门禁。每项改动应单独提交、单独测量收益。

## 1. D1 单次操作复用连接与函数参数上限对齐

当前 [d1_coordinator.rs](../crates/service/src/d1_coordinator.rs) 的 `execute_blocking_inner` 执行一次普通查询会打开同一 SQLite 文件 5 次。调用链依次经过 `D1Engine::from_record`（含 `migrate` 与 `verify_identity`）、前后两次 `session_version` 与 [execution.rs](../crates/storage/src/d1/execution.rs) 的 `query`。每次打开都在 [engine.rs](../crates/storage/src/d1/engine.rs) 与 [hardening.rs](../crates/storage/src/d1/hardening.rs) 中重复设置限制与 PRAGMA。

按以下边界拆分改动：

1. **单次操作内复用连接**：在 `execute_blocking_inner` 内只打开一次连接。在同一连接上完成身份校验、恢复与导入对账、前后 `session_version` 读取、语句执行与快照检查点。验证数据库恢复、文件替换、事务回滚、配额超限和历史快照与改动前一致。
2. **独立放宽函数参数上限**：将 [hardening.rs](../crates/storage/src/d1/hardening.rs) 第 130 行的 `SQLITE_LIMIT_FUNCTION_ARG` 从 `32` 改为 `127`，对齐 [Cloudflare D1 官方限制](https://developers.cloudflare.com/d1/platform/limits/) 与上游 `workerd/util/sqlite.c++`。补 33 参数 SQL 函数回归用例。

**警告：** 不要在 R8.1 中直接把 `SQLITE_LIMIT_COMPOUND_SELECT` 从 `100` 改为 `5`。如果存量数据库含有 6 项 `UNION ALL` 视图，在限制 `5` 下冷启动解析 `sqlite_schema` 会返回 `SQLITE_CORRUPT`，导致同库无关普通表也无法读取。`d1_coordinator.rs` 第 623 行的 `persist_corruption` 还会将完好的数据库持久标为 `ResourceAvailability::Unavailable`（`D1_DATABASE_CORRUPT`）。该项收紧应随 [R8.3](r8-3-schema-and-data-migration.md) 的升级预检一起交付。

## 2. 已就绪 Durable Object 改走只读快路径

当前每次成功的 DO 请求在调用前后各访问一次控制库：调用前 [namespaces.rs](../crates/storage/src/durable_objects/namespaces.rs) 第 254 行 `authorize_dispatch` 进入 `with_immediate` 写事务；调用后 [objects.rs](../crates/storage/src/durable_objects/objects.rs) 第 12 行 `finish_object_create` 再次获取 `with_immediate` 写锁，读出 `current.state == DurableObjectState::Ready` 后无写入直接返回。同实例的所有 DO 调用因此串行争用同一把 SQLite 写锁。

缩小写事务范围的步骤：

1. 在 `authorize_dispatch` 中先用 `with_read` 查询对象当前代际与状态；若记录已存在且为当前有效代际的 `Ready` 状态，直接返回授权结果，不开启写事务。
2. 在 `finish_object_create` 中先用 `with_read` 检查目标 `(namespace_id, object_id, generation)`；若状态已为 `Ready`，直接返回记录，仅当状态仍为 `Creating` 时才进入 `with_immediate` 执行条件更新。
3. 保留首次并发创建同一对象、删除对象后同名重建及旧 `generation` 请求拒绝三组回归测试，确认代际围栏不退化。

## 3. 公开资源 ID 原地回填与唯一索引

当前 [accounts.rs](../crates/service/src/cloudflare_v4/accounts.rs) 第 83 行按实例、资源类型与内部 UUID 派生 32 位十六进制公开 ID。[storage.rs](../crates/service/src/cloudflare_v4/storage.rs) 第 34 行 `resolve_resource_id`、[kv.rs](../crates/service/src/cloudflare_v4/kv.rs) 第 484 行与 [d1.rs](../crates/service/src/cloudflare_v4/d1.rs) 第 680 行每次查询都会加载同类全部记录并逐条重算 SHA-256。

在不改变既有公开 ID 与存储目录的前提下消除线性扫描：

1. 追加控制库 SQL 迁移，在 `resources` 表新增 `public_id TEXT` 列。
2. 迁移后按原派生函数一次性回填既有行的 `public_id`。新行在插入时直接写入 `public_id`，并建立作用域唯一索引。
3. 将 `resolve_resource_id` 与各产品查询改为按唯一索引查单行，并用 `EXPLAIN QUERY PLAN` 单测验证命中索引。

## 4. HTTP 状态收紧、提取器试点与无效幂等清理

### 收紧必选组件类型

[http/state.rs](../crates/service/src/http/state.rs) 第 108 行 `validate_composed` 已要求 `v4_instance_context`、`platform_storage`、`worker_api`、`kv_api`、`r2_api`、`d1_api`、`artifact_api`、`queue_api`、`workflow_api`、`scheduler`、`cache_images_api` 和 `search_api` 共 12 项全部存在，只有 Browser Run 与 Containers 属于可选能力。将这 12 项从 `Option<Arc<...>>` 改为直接持有 `Arc<...>`，提供统一的测试构造辅助函数，并删除管理端 Handler 中对应的 `Unavailable` 空分支。

### 统一请求提取器与错误返回

以一个 KV 管理接口为首批试点，用 Axum `FromRequestParts` 提取器集中完成鉴权、角色检查、严格查询参数校验与 Account 解析，让 Handler 直接返回 `Result<..., ApiError>` 并用 `?` 传播错误。对比试点前后的 HTTP 状态码、Cloudflare 错误码、请求标识与响应头完全一致后，再按模块逐步替换其余手写 `match` 展开。

### 区分真实幂等与随机请求 ID

[kv.rs](../crates/service/src/cloudflare_v4/kv.rs) 第 157 行、[d1.rs](../crates/service/src/cloudflare_v4/d1.rs) 第 168 行、[queues.rs](../crates/service/src/cloudflare_v4/queues.rs) 第 175 行、`vectorize/indexes.rs` 第 103 行与 `ai_search/namespaces.rs` 第 71 行把当次随机生成的 `request_id.to_string()` 传作 `idempotency_key`，跨请求重试永远无法命中。清理这类无效参数与永远不可达的 `Replay` 分支。

**注意：** 保留接收确定性幂等键的入口，不应将同键重试与同名冲突合并为 409。应保留的幂等路径包括：

- [vendor/backups.rs](../crates/service/src/cloudflare_v4/vendor/backups.rs) 第 392 行从请求读取的显式幂等键；
- [kv_backup.rs](../crates/service/src/kv_backup.rs) 第 243、322 行与 [d1_backup.rs](../crates/service/src/d1_backup.rs) 第 285、360 行的备份恢复重放；
- [r2.rs](../crates/service/src/cloudflare_v4/r2.rs) 第 189 行按桶名 `PUT` 的 `put_idempotency_key`。

## 5. 合入 R6 单次哈希与解耦录制契约门禁

- **去重复哈希**：按 [R6](r6-hash-simplification.md) 交付 R2 普通 `PUT` 按需摘要计算、静态资源清单单次规范字节复用、Worker 上传包直传及部署身份与根目录 `bun.lock` 解耦。另核查 [run/startup.rs](../crates/service/src/run/startup.rs) 第 475 行 `ArtifactCache::open` 在本地对象后端下的实际调用者，确认 R2 走 `ObjectBackend` 时无多余缓存双写，静态缓存仅在需要的路径启用。
- **解耦 `recorded_contracts`**：当前 [crates/service/Cargo.toml](../crates/service/Cargo.toml) 默认 `features = []`，而 [recorded_contracts.rs](../crates/service/tests/recorded_contracts.rs) 第 2 行带有 `#![cfg(feature = "test-support")]` 并引用 `open_compute_artifacts::MockS3`，导致直接运行 `cargo test` 会静默跳过全部 9 项真实 Cloudflare 录制契约。将 `MockS3` 移入测试专用支持包或 `dev-dependencies`，去掉 `recorded_contracts.rs` 上的 `test-support` 条件编译，并在测试结束时断言实际执行的录制夹具数量不低于基线（9 项）。
