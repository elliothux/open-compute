# R8.3 目标表结构与存量数据迁移

**已在 `dev` 完成（2026-12-26，分三批提交：`cf63938`、`e4d6f6a`、`d35fe10`）。** Cache、Service Binding、KV、Static Assets 与 D1 已切流至常驻 `workerd` 内置服务，并在隔离副本上按 [R5](r5-upgrade-reliability.md) 完成离线迁入、重启恢复、版本回滚与切换中断演练。R2、Queues/Cron、Workflows 与 `DoHost` 按现网合同显式保留（见第 5 节），已发布的控制库 V1–V29 迁移文件保持未改。

## 1. 控制库目标 `STRICT` 表结构

移除已由内置服务接管的数据面表后，控制库应表达版本级密钥、纯静态资源版本、唯一活动部署、DO 迁移标签及保留的 `DoHost` 与未完结 Workflow 引用。核心 DDL 如下：

```sql
PRAGMA foreign_keys = ON;

CREATE TABLE accounts (
    id          TEXT PRIMARY KEY,
    name        TEXT NOT NULL,
    subdomain   TEXT,
    created_at  INTEGER NOT NULL
) STRICT;

CREATE TABLE api_tokens (
    id          TEXT PRIMARY KEY,
    token_hash  BLOB NOT NULL UNIQUE,
    account_id  TEXT NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    role        TEXT NOT NULL,
    created_at  INTEGER NOT NULL
) STRICT;

CREATE TABLE resources (
    id          TEXT PRIMARY KEY,
    public_id   TEXT NOT NULL,
    account_id  TEXT NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    kind        TEXT NOT NULL,
    name        TEXT NOT NULL,
    storage_key TEXT NOT NULL,
    config_json TEXT NOT NULL DEFAULT '{}',
    created_at  INTEGER NOT NULL,
    UNIQUE (account_id, kind, name),
    UNIQUE (account_id, kind, public_id)
) STRICT;

CREATE TABLE workers (
    id              TEXT PRIMARY KEY,
    account_id      TEXT NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    name            TEXT NOT NULL,
    do_storage_id   TEXT NOT NULL,
    migration_tag   TEXT,
    settings_json   TEXT NOT NULL DEFAULT '{}',
    created_at      INTEGER NOT NULL,
    updated_at      INTEGER NOT NULL,
    UNIQUE (account_id, name)
) STRICT;

CREATE TABLE worker_versions (
    id              TEXT PRIMARY KEY,
    worker_id       TEXT NOT NULL REFERENCES workers(id) ON DELETE CASCADE,
    compat_date     TEXT NOT NULL,
    compat_flags    TEXT NOT NULL DEFAULT '[]',
    main_module     TEXT,
    modules_json    TEXT NOT NULL DEFAULT '[]',
    bindings_json   TEXT NOT NULL DEFAULT '[]',
    assets_json     TEXT,
    limits_json     TEXT NOT NULL DEFAULT '{}',
    metadata_json   TEXT NOT NULL DEFAULT '{}',
    created_at      INTEGER NOT NULL,
    CHECK (main_module IS NOT NULL OR assets_json IS NOT NULL)
) STRICT;

CREATE TABLE version_secrets (
    version_id  TEXT NOT NULL REFERENCES worker_versions(id) ON DELETE CASCADE,
    name        TEXT NOT NULL,
    key_id      TEXT NOT NULL,
    ciphertext  BLOB NOT NULL,
    PRIMARY KEY (version_id, name)
) STRICT;

CREATE TABLE worker_deployments (
    id          TEXT PRIMARY KEY,
    worker_id   TEXT NOT NULL REFERENCES workers(id) ON DELETE CASCADE,
    splits_json TEXT NOT NULL,
    active      INTEGER NOT NULL DEFAULT 1 CHECK (active IN (0, 1)),
    created_at  INTEGER NOT NULL
) STRICT;

CREATE UNIQUE INDEX idx_one_active_deployment
    ON worker_deployments(worker_id) WHERE active = 1;
```

在此基础上，按实际保留范围附上 `worker_routes`、`do_namespaces`、`do_objects`、`version_holds`（登记未完结 Workflow 等持有的版本引用）、`idempotency_records`（仅服务显式幂等入口）、`vectorize_vectors` 与 `telemetry_logs`。已发布的旧 Refinery SQL 文件（V1–V29）保持原样不变；Phase 6 沿用既有控制库平滑演进路径，通过应用层集中事务收紧约束，避免正常请求携带双套表读写分支。

## 2. 用单一事务发布与清理入口取代防篡改触发器

单纯依靠 SQLite 外键无法阻止删除 `splits_json` JSON 数组中引用的 `version_id`、无法阻止原地 `UPDATE` 只读的 `worker_versions` 行，也无法阻止向纯静态资源版本（`main_module IS NULL`）插入 `version_secrets`。

Phase 6 批次 6A（`cf63938`）已在保留已发布 SQL 迁移不变的前提下，通过 [lifecycle.rs](../crates/storage/src/worker_repository/lifecycle.rs) 与 [retention.rs](../crates/storage/src/worker_repository/retention.rs) 落地以下两个集中事务入口并补齐并发竞态单测：

1. **单一发布事务**：在同一 `BEGIN IMMEDIATE` 事务内校验版本归属、可运行态、无重复且权重和为 `100%`；拒绝纯静态资源版本携带执行绑定或密钥；将旧部署置为 `active = 0` 并追加新部署。
2. **单一清理事务**：在同一 `BEGIN IMMEDIATE` 事务内阻止删除被活动部署、回滚窗口或未完结引用持有的版本、模块、静态资源和密钥，并验证并发发布与清理不破坏活动指针。

## 3. 各产品存量状态转换与升级预检清单

单个 `control.sqlite` 事务无法与多个独立 DO SQLite 文件、本地磁盘对象及 S3 原子同提交。迁移工具在源端停写后，按固定的持久切换阶段记录逐项迁入并核对：

| 状态类别                   | `v0.4` 源位置                                               | 目标位置与转换要求                                                                                                                                                                                           | Phase 6 交付与验收状态                                                                                                                                                                                                                                       |
| -------------------------- | ----------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| Worker 版本、密钥与公开 ID | `control.sqlite`、`artifacts`                               | 保留原公开 ID、版本 ID、模块与静态资源字节、部署分流与回滚历史；[version_create.rs](../crates/storage/src/worker_repository/version_create.rs) 的按版本密钥带 `key_id` 保留版本隔离                          | **已完成**（`cf63938`、`e4d6f6a`、`d35fe10`）：单一发布/清理事务落地，`v1`/`v2` 版本回滚互不污染                                                                                                                                                             |
| Cache 与 Service Binding   | `crates/service` Cache 后端、私有 Service 策略代理          | 切流至内置 `CacheDirectory`（每 Worker 目录隔离）与标准可传递 `Fetcher`（`DynamicServiceDispatcher`），删除 `cache/native-adapter.ts` 与私有 Service policy                                                  | **已完成**（`cf63938`）：`packages/runtime` 零 `OPEN_COMPUTE_SERVICE_FETCHER` 调用方                                                                                                                                                                         |
| KV 键值与大对象            | `kv/v1/<inst>/<res>/data.sqlite`                            | 经 [kv/workerd_migrate.rs](../crates/storage/src/kv/workerd_migrate.rs) 离线迁入内置 `KVNamespace` DO（`entries` + `BLOBS`），固定 `uniqueKey` 与资源 `storage_key` 映射                                     | **已完成**（`e4d6f6a`）：含未过期 TTL、已过期键、`>64 KiB` 大值与未 checkpoint WAL 读回一致（`r8_3_kv_do_migration`、`r8_3_kv_assets_migration`）                                                                                                            |
| Static Assets              | `asset_backend.rs`、本地/S3 静态清单                        | 经 [workerd_assets.rs](../crates/service/src/workerd_assets.rs) 与 [assets/host.ts](../packages/runtime/src/assets/host.ts) 接入同进程资产宿主，保留上传路径与大小校验                                       | **已完成**（`e4d6f6a`）：透明升级、跨版本资产共享、重启与 `v2 → v1` 回滚验证通过                                                                                                                                                                             |
| D1 数据库、WAL 与恢复点    | `d1/` 下各库与 `d1_snapshots`                               | 经 [d1/workerd_migrate.rs](../crates/storage/src/d1/workerd_migrate.rs) 用在线备份 API 合并未 checkpoint WAL 生成 `D1Database` DO 库，经 [d1_backup.rs](../crates/service/src/d1_backup.rs) 桥接 Time Travel | **已完成**（`cf63938`、`d35fe10`）：[d1/hardening.rs](../crates/storage/src/d1/hardening.rs) 先以 `COMPOUND_SELECT = 100` 验完整性、再以 `5` 预编译全量 `view`/`trigger`（5 项通过、6 项阻断不标库损坏），`r8_3_d1_do_migration` 与 `r8_3_d1_migration` 通过 |
| DO 对象、代际与 Alarm      | `do_namespaces`、`do_objects`、`DoHost` Facet、`V27` 修复表 | **显式保留 `DoHost`**：保持旧字符串 ID、代际、租户 Facet 存储与 Alarm 语义不变，与内置 KV/D1 DO 共存                                                                                                         | **按计划保留**：待后续原生 DO 迁移与 nested facet 上游修复后再演练                                                                                                                                                                                           |
| Queues、Cron 与 Workflows  | `control.sqlite` 中 `V21` 调度表、`output-gate` 待发记录    | **显式保留现网调度与运行器**：维持动态运行期消费者/Cron 派发、DLQ、休眠 Workflow 锁定历史 `version_id` 与旧密钥唤醒及补偿语义                                                                                | **按计划保留**：等待内置服务补齐动态管理接线与按 `version_id` 锁定后再评估迁移                                                                                                                                                                               |
| R2 对象与未完成分片        | `r2_objects`、`r2_multipart_*`、本地或 S3 后端              | **显式保留现网后端**：上游 `ClusterBucket` 忽略 SSE-C 且本地单片上限 `64 MiB`，继续由现有本地/S3 流式后端承载                                                                                                | **按计划保留**：保持 `ETag`、自定义元数据、SSE-C 与 `>64 MiB` 分片合同                                                                                                                                                                                       |

## 4. 切换中断与两类回滚边界

**警告：** 目标实例开放外部写入后，操作员不应把数据目录直接指回旧根目录。直接切回旧根目录会静默丢弃切流后已确认的新写入数据。

按 [R5 第 3 节](r5-upgrade-reliability.md#3-不能原地升级时的同机流程)，以下四个故障与回滚边界在 [r8_3_kv_assets_migration.rs](../crates/service/tests/r8_3_kv_assets_migration.rs) 与 [r8_3_d1_migration.rs](../crates/service/tests/r8_3_d1_migration.rs) 中的现有覆盖范围如下（`d35fe10`）：

1. **切换前异常**：预检发现 6 项 `UNION ALL` 视图或身份不匹配时阻断迁移，退出后原二进制、登记表、历史快照和原数据目录保持完好可服务。
2. **切换中未开放写入前的模拟阶段恢复（真子进程重启待补）**：[r8_3_d1_migration.rs](../crates/service/tests/r8_3_d1_migration.rs) 使用非活动伪造服务管理器（`TestServiceManager::new(false)`），手动重命名目录并将操作记录改为 `Switching`，验证 `run_upgrade_recover` 能恢复原数据目录。该测试验证的是**模拟阶段恢复**而非真实子进程崩溃重启；它尚未实际终止/重启 `ocd` 进程，也未通过生产 daemon 启动路径拉起切换后的根目录，相关子进程重启资格验收仍待补充。
3. **开放写入后的 Worker 版本回滚**：在目标平台写入新的 KV / D1 记录后将 Worker 从 `v2` 回滚到 `v1`，确认 `v1` 无需重建即可正常启动并读回新写入的数据。
4. **开放写入后的平台回退护栏**：在 `run_upgrade_switch` 返回 `Completed` 后验证 `run_upgrade_recover` 返回 `UPGRADE_RECOVERY_FROZEN`，防止直接切回旧根静默丢失新增数据（该断言同样未实际启动切换后的生产 daemon 接受外部写入）；确需回退时必须先停写并保存新增数据再反向同步或向前修复。

## 5. Phase 6 三批提交与保留边界汇总

| 批次 | 提交      | 核心交付                                                                                                                                                             | 变更规模（文件 / 增删行）    |
| ---- | --------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ---------------------------- |
| 6A   | `cf63938` | Cache 切流 `CacheDirectory`、Service Binding 切流标准 `Fetcher`、D1 `COMPOUND_SELECT = 5` 升级预检、Worker 单一原子发布与清理事务                                    | 107 文件，`+5,305 / -10,392` |
| 6B   | `e4d6f6a` | KV 切流内置 `/workerd/kv.js` + 离线 DO 迁移器（[kv/workerd_migrate.rs](../crates/storage/src/kv/workerd_migrate.rs)）、Static Assets 切流同进程宿主                  | 116 文件，`+8,745 / -7,671`  |
| 6C   | `d35fe10` | D1 切流内置 `/workerd/d1.js` + WAL 合并离线迁移器（[d1/workerd_migrate.rs](../crates/storage/src/d1/workerd_migrate.rs)）+ Time Travel 桥接 + R8.3 §4 全四类边界验证 | 100 文件，`+8,799 / -5,116`  |

**显式保留的四个产品数据面（不在 R8.3/R8.4 替换）：**

- **R2**：保留现网本地/S3 后端，满足 SSE-C（含 `ssecKeyMd5`）与超过 `64 MiB` 分片上传合同。
- **Queues 与 Cron**：保留现网 `V21` 调度表与动态运行期派发，维持零重启消费者更新、暂停与 DLQ 语义。
- **Workflows**：保留现网运行器与版本锁，保证休眠实例按原 `version_id` 与旧密钥唤醒并执行补偿。
- **`DoHost`**：保留现网旧字符串 ID、代际、租户 Facet 与 Alarm 实现，与内置 KV/D1 DO 共存。
