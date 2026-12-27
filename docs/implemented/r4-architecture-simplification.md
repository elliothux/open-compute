# R4：架构简化

状态：**已完成（2026-11-02）**。R4 在保持 Cloudflare 兼容面、单 daemon 多实例模型与平滑升级边界不变的前提下，合并调度库、按威胁模型删除冗余防御、引入成熟 crate、收敛兼容清单与 Gate 目标；实测未达“净删行且重编译退化 ≤ 15%”的大型重构已还原并记录结论。

## 已定的约束

- **兼容面只对齐 Cloudflare 当前行为**：以当前文档、`cf` 与官方 SDK 实际发出的请求为准，不保留旧客户端（如 Wrangler）专用路径或废弃字段。
- **保留单 daemon 多实例**：一个实例对应一个 account，共用 daemon、监听与 Gateway，只简化 registry 内部实现。
- **数据库平滑升级**：已发布 SQL 迁移不改，只追加；从上一正式版升级保留数据（后续升级阻塞转入 [#159](https://github.com/elliothux/open-compute/issues/159) / [R5](../r5-upgrade-reliability.md)）。
- **代码与质量边界**：Rust 生产文件 ≤ 1500 行、函数 ≤ 600 行（测试 2000/800）；Rust 行覆盖率 90% 为发布门槛。
- **保留原生执行与扩展通道**：Standard limits 原生执行器与 `HostExtension` fd 4 Cap'n Proto 会话通道继续作为 fork 补丁维护，补丁删除条件登记在 [workerd 路线](../workerd/README.md#补丁账本)。

## 最终结果

- **R4.0 规则与配置收尾（2026-10-31）**：删除 `missing_docs`、`missing_debug_implementations` 及 121 个无用 lint 属性，`too_many_arguments` 与 `type_complexity` 改为 `allow`。
- **R4.1 机械清理（2026-10-31）**：typed ID 统一实现 `ToSql`/`FromSql`，以错误码判断 SQLite busy，清理阶段号文件名（如 `promotion.rs`、`p3_3_test_support.rs` 改名）。
- **R4.2 删除缺陷设计（2026-10-31）**：Dashboard 改为 axum 直接提供内嵌静态资源（控制库 V19 清理旧 system Worker，修复 [#168](https://github.com/elliothux/open-compute/issues/168)）；幂等表不再缓存失败结果（V20）；测试 fake 全部移入 `cfg(test)`/`test-support`。
- **R4.3 调度库并入 `control.sqlite`（2026-10-31–11-01）**：调度表经 V21 并入 `control.sqlite` 并支持启动时一次性导入旧 `scheduler.sqlite`；promotion/rollback/quarantine 在单事务内原子替换 Queue consumer 与 Cron（V22）；Alarm/Queue/Cron 改按行 ID 与 `claimed` 状态管理，删除 `claim_token` 与持久化 lease（V23），仅保留 Workflow `run_token` 拦截重启后的旧代际回调。
- **R4.4 按威胁模型删防御（2026-11-01）**：依据 [威胁模型](../security.md) 删除启动重算 workerd 摘要、发信号前进程摘要校验、数据目录 symlink/owner 校验与 update cache 本地复检；`ocd` 与 `workerd` 内部通道迁至 `0700` 目录 Unix socket 并移除 generation credential；Workflow 保留期下限与真实 Cloudflare 对比差异同步修正（V24）。
- **R4.5 资源限制平台侧简化（2026-11-01）**：limits 仅在上传解码与 Settings PATCH 入口校验并物化，持久化读取与 Loader 直接复用类型值；补全 W2 补丁删除条件。
- **R4.6 成熟 crate 替换（2026-11-01）**：改用 `semver` 与 `croner`（沿用已有 `reqwest`）。`service-manager`、`self-replace`、`persist_noclobber` 与未稳定的 `UnixStream::peer_cred()` 经核实不减少代码或无法满足 launchd/独占/fsync 语义，保持现有实现。
- **R4.7 删除兼容负担（2026-11-01）**：移除未协商使用的逐对象 Assets 上传端点与 Service/DO 已拒绝的 `environment` 字段接线；兼容面元数据统一维护在 [`openapi/p6-capability-source.json`](../../openapi/p6-capability-source.json) 并生成 [`openapi/p6-capability.json`](../../openapi/p6-capability.json)。
- **R4.8 fork 瘦身（2026-11-02）**：补全 [workerd 补丁账本](../workerd/README.md#补丁账本)。按 2026-11-02 决策保留私有 dynamic binding forwarding（stock Loader 无法转发 KV/R2/Queue）与定制 Caddy（已超出 TLS/ACME/Host 路由且 Container sidecar 仍需 Go），`HostExtension` 接线收窄延期至后续上游 rebase，进一步收薄由 [W4](../workerd/w4-thin-fork.md) 跟进。

### R4.9 结构简化

2026-11-01–11-02 完成三项小清理并收敛边界：移除 `search → core` 未用依赖与 `check-boundaries.sh` 未用计算，修正 DO schema 定义位置，vendor `/open-compute/**` HTTP schema 改为经 `schemars` 从 Rust 模型生成。

两项大重构经实测未达标并已还原，作为后续 [R8.4](../r8-4-code-deletion-and-surface-cleanup.md) 评估基线：

- **Crate 合并**（`core`/`storage`/`artifacts`）：净增 142 行，修改 `storage`/`artifacts`/测试后增量重编译分别变慢 `+21%`、`+39%`、`+105%`，超过 15% 红线。
- **按产品布局与每产品 cargo feature**：KV feature 试点净增 173 行且破坏原子事务与 `check-boundaries.sh` 边界表达，不采用。

### R4.10 测试与 CI

2026-11-02 删除 compile IPC/source-digest 握手与 `--final` 冻结策略，Python 矩阵耗时由 2,465 s 降至 1,365 s，R2 分片测试缩至 3 片，新增录制契约测试并将 Gate 目标改为领域名；PR 仅跑受影响产品测试，发布前跑单轮全量 Gate 与 90% coverage。

两项运行器重构经实测未达标并已还原：

- **`cargo nextest` 替换 `gate.py`**：第二轮耗时 `+7.0%`（247.0 s → 264.3 s），保留隔离/金丝雀/覆盖率登记后净增 140 行。
- **测试共享 daemon**：三目标合计耗时 `+10.1%`（`python-services` `+37.6%`），净增 231 行。

## 已接受的限制与后续归属

- `containers` 与 90% Linux 行覆盖率不在纯本地简化提交中阻断，按发布前完整测试流程验证。
- CR 评审中不在 R4 范围内的四项问题（[#189](https://github.com/elliothux/open-compute/issues/189)、[#190](https://github.com/elliothux/open-compute/issues/190)、[#191](https://github.com/elliothux/open-compute/issues/191)、[#192](https://github.com/elliothux/open-compute/issues/192)）已独立交付并归档于 [I139–I196](i139-196-github-issues.md)。
