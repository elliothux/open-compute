# R8.3 目标表结构与存量数据迁移

**待实施。** 内置数据服务正式切流前，控制库表结构、应用层事务约束与旧实例转换工具应在同一版本定型，并在无源码、无构建工具的隔离副本上按 [R5](r5-upgrade-reliability.md) 完成演练。旧版 Worker 应不经重新构建即可读写原资源、重启恢复并回滚到原版本。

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

在此基础上，按实际保留范围附上 `worker_routes`、`do_namespaces`、`do_objects`、`version_holds`（登记未完结 Workflow 等持有的版本引用）、`idempotency_records`（仅服务显式幂等入口）、`vectorize_vectors` 与 `telemetry_logs`。已发布的旧 Refinery SQL 文件保持原样不变；若启用新根转换，则以一次性转换入口生成新根，避免正常请求携带双套表读写分支。

## 2. 用单一事务发布与清理入口取代防篡改触发器

单纯依靠 SQLite 外键无法阻止删除 `splits_json` JSON 数组中引用的 `version_id`、无法阻止原地 `UPDATE` 只读的 `worker_versions` 行，也无法阻止向纯静态资源版本（`main_module IS NULL`）插入 `version_secrets`。

删减现有 310 个控制库触发器与 66 个调度触发器前，先逐条清点带写入副作用的触发器（如 [V1__init.sql](../crates/storage/refinery-migrations/control/V1__init.sql) 第 400、497 行的 `resource_referrers` 登记与回收）。随后用以下两个集中事务入口接管全部约束并补单测：

1. **单一发布事务**：在同一 `BEGIN IMMEDIATE` 事务内校验版本归属、可运行态、无重复且权重和为 `100%`；拒绝纯静态资源版本携带执行绑定或密钥；将旧部署置为 `active = 0` 并追加新部署。
2. **单一清理事务**：在同一 `BEGIN IMMEDIATE` 事务内阻止删除被活动部署、回滚窗口或 `version_holds` 引用的版本、模块、静态资源和密钥。补并发发布与清理的竞态测试。

## 3. 各产品存量状态转换与升级预检清单

单个 `control.sqlite` 事务无法与多个独立 DO SQLite 文件、本地磁盘对象及 S3 原子同提交。迁移工具应在源端停写后，按固定的持久切换阶段记录逐项迁入并核对：

| 状态类别                   | `v0.4` 源位置                                               | 目标位置与转换要求                                                                                                                                                                            | 最小验收条件                                                                                                                                   |
| -------------------------- | ----------------------------------------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------- |
| Worker 版本、密钥与公开 ID | `control.sqlite`、`artifacts`                               | 保留原公开 ID、版本 ID、模块与静态资源字节、部署分流与回滚历史；[version_create.rs](../crates/storage/src/worker_repository/version_create.rs) 的按版本密钥带 `key_id` 迁入 `version_secrets` | `v1` 与 `v2` 绑定同名不同值密钥，迁入后切换与回滚互不污染                                                                                      |
| KV 键值与大对象            | `kv/v1/<inst>/<res>/data.sqlite`                            | 迁入内置 `KVNamespace` DO 的 `entries` 表与外置 `BLOBS` 目录，固定 `uniqueKey` 与资源 `storage_key` 映射                                                                                      | 含未过期 TTL、已过期键与超过 `64 KiB` 大值的命名空间读回一致                                                                                   |
| D1 数据库、WAL 与恢复点    | `d1/` 下各库与 `d1_snapshots`                               | 用 SQLite 在线备份 API 合入尚未 checkpoint 的 WAL 生成目标 `D1Database` DO 库；验证 [history.rs](../crates/storage/src/d1/history.rs) 恢复点与目标 Time Travel 恢复能力                       | 先在副本上以 `COMPOUND_SELECT = 100` 验证完整性，再以 `5` 预编译全部 `view`/`trigger`（保留 5 项通过、6 项明确报错阻断且不标库损坏的回归样例） |
| DO 对象、代际与 Alarm      | `do_namespaces`、`do_objects`、`DoHost` Facet、`V27` 修复表 | `Hybrid` 第一阶段原样保留 `hostKey`、代际与租户 Facet 存储；若后续迁原生 DO，须先验证按名与随机旧字符串 ID、子 Facet、同名删除再建不复活及待触发 Alarm 转换                                   | 旧客户端保存的字符串 ID 读回原 SQL/KV/子 Facet，待触发 Alarm 准时执行，已删除对象状态不复活                                                    |
| Queues、Cron 与 Workflows  | `control.sqlite` 中 `V21` 调度表、`output-gate` 待发记录    | 逐项规定在途批次、待重试消息、待转死信、Cron 上次运行记录与休眠 Workflow 步骤/事件是迁入新 DO 还是在切流前排空；存在无法等价转换的运行中任务时阻止自动切换                                    | `v1` 完成有外部副作用的第一步后休眠，发布 `v2` 并迁入后唤醒 `v1`，确认第一步不重复执行且后续按 `v1` 完成                                       |
| R2 对象与未完成分片        | `r2_objects`、`r2_multipart_*`、本地或 S3 后端              | 保持现有后端期间只迁移控制表引用；未来切换新流式后端前须覆盖未完成分片上传的续传或显式中止规则                                                                                                | 本地与 S3 对象内容、`ETag`、自定义元数据、SSE-C 对象及断点分片行为一致                                                                         |

## 4. 切换中断与两类回滚边界

**警告：** 目标实例开放外部写入后，操作员不应把数据目录直接指回旧根目录。直接切回旧根目录会静默丢弃切流后已确认的新写入数据。

按 [R5 第 3 节](r5-upgrade-reliability.md#3-不能原地升级时的同机流程) 在演练中覆盖以下四个故障与回滚边界：

1. **切换前异常**：模拟磁盘空间不足、大文件复制中断或预检发现 6 项 `UNION ALL` 视图；确认迁移工具退出后原二进制、登记表和原数据目录保持完好可服务。
2. **切换中未开放写入前崩溃**：在写完持久切换阶段记录但尚未开放外部流量时终止进程；确认重启后可按阶段记录幂等继续完成切换或安全恢复旧根。
3. **开放写入后的 Worker 版本回滚**：在目标平台写入一条新的 KV / D1 记录，随后将 Worker 从 `v2` 回滚到 `v1`；确认 `v1` 代码正常启动且能读到这条新写入的数据。
4. **开放写入后的平台回退**：如果开放写入后仍要退回旧平台，先停写并保存新增数据，再执行反向同步或向前修复。
