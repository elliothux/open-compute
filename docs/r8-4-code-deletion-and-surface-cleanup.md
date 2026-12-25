# R8.4 旧实现退场、测试收敛与边界决策

**待实施。** 某个产品在旧实例副本上通过免重编接管、双向读写、重启、回滚和中断恢复验收后，`ocd` 才删除对应的旧协议、存储后端、调度分支与无调用 Fork 补丁。多实例、Windows、原生扩展、OCR、AI Search、Cloudflare Artifacts、SDK 与文档站保持现有状态，作为独立议题分别决策。

## 1. 旧代码与 Fork 补丁退场规则

每次删除旧实现应保持单一权威路径：主干不长期保留新旧双套存储开关，也不留无调用者的协议和表操作代码。

| 待退场模块                                                                    | 允许删除的前置条件                                                                                                                      | 同批保留项                                                                                        |
| ----------------------------------------------------------------------------- | --------------------------------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------- |
| KV / D1 的 JS 私有帧（`native-adapter.ts`、`transport.ts`）与 Rust 存储执行器 | 内置 `kv.js` / `d1.js` 通过录制契约、`cf` CLI / 官方 SDK 读写导出及 [R8.3](r8-3-schema-and-data-migration.md) 存量 WAL/TTL/大值迁入验收 | `/client/v4` 鉴权、信封包装、D1 升级预检与恢复演练测试                                            |
| 静态资源清单多层路由与 Rust Cache 后端                                        | 原生 `AssetsService` 与作用域隔离后的 `CacheDirectory` 通过本地解包、S3 物化、路由规则、跨版本共享与回滚测试                            | 上传边界路径与大小校验（威胁模型要求）                                                            |
| Rust 侧 Queue / Cron / Workflow 调度循环与 `V21` 读写代码                     | 内置服务动态管理接线完成，且在途消息、DLQ、错过触发、休眠 Workflow 旧 `version_id` 唤醒及补偿全部通过迁移验收                           | `version_holds` 未完结版本引用保护与崩溃恢复测试                                                  |
| R2 旧暂存与元数据对账后端                                                     | 承接原生 `CF-R2-Request` 的流式后端在本地与 S3 上通过 SSE-C（含 `ssecKeyMd5`）、超过 `64 MiB` 分片、Range 读取与断点续传验收            | `object_store` / S3 凭据刷新与敏感信息脱敏测试                                                    |
| 无调用的 `workerd` Fork 策略补丁                                              | 与 [W4](workerd/w4-thin-fork.md) 逐组核对：确认平台侧已无任何调用方，且正式锁定二进制更新后通过全部运行时与安全隔离测试                 | `openComputeBindings` 宿主绑定构造、`W2` 资源限额执行器、内存生命周期安全修复及 `DoHost` 所需接口 |

此外，可在不影响外部合同的前提下独立完成三处小型代码清理：

- 将构建期已固定的 `workerd.lock.json` 结构解析移入构建脚本。运行时解压仍检查原子发布与目录完整，并保留 [supervisor/probe.rs](../crates/runtime/src/supervisor/probe.rs) 功能探活；
- 用工作区已有的 `tar` Crate 替换 `support_bundle.rs` 第 570–620 行的手写 ustar 打包代码；
- 用工作区已有的 HTTP 客户端替换 [gateway_control.rs](../crates/service/src/gateway_control.rs) 第 317–490 行的手写 chunked HTTP/1.1 解析器。

## 2. 内嵌 Dashboard（R7）衔接边界

切换至 `workerd` 内置存储服务不会自动提供 Dashboard 所需的实例资源发现、同源登录码交换、CSRF 防护、服务端注销、Live Tail 订阅控制与特有产品操作接口。内嵌前端继续按 [R7](r7-dashboard-replacement.md) 第 2 节冻结的功能清单逐项接通并完成浏览器测试后，在单个可合并变更中整体替换并移除 `apps/dashboard` 旧代码。

## 3. 测试、兼容清单、夹具与构建结构收敛

测试和构建基础设施放在业务代码退场之后收尾，防止在迁移期间削弱回归保护：

1. **扩充可移植录制契约**：在 `recorded_contracts` 现有 9 项基础上，补齐 Queue 消费者与 DLQ、DO Alarm、回滚与错误形状用例。
2. **实测后再改测试运行器**：调整 [test/gate.py](../test/gate.py) 前先核清全部执行入口、隔离与总耗时，参考 [R4 第 10 节](implemented/r4-architecture-simplification.md#r410-测试与-ci) 避免漏测和超时退化。90% 覆盖率门槛待等价黑盒覆盖到位后单独决定。
3. **合并重复自校验**：合并 `test/conformance/` 与 `openapi/` 的重复比对脚本，保留类型覆盖、[偏差清单](references/p1-deviations.md) 与 `ocd capabilities` 接口。
4. **按字节治理大夹具**：清理 `test/fixtures/` 与 `share/videos/` 中不参与离线回归的字节，保留真实框架回归来源（删工作树文件不缩小既有 Git 历史）。
5. **最后评估 Crate 合并**：在旧存储与协议模块删除前不合 Crate。后续若再评估，应对照 [R4 第 9 节](implemented/r4-architecture-simplification.md#r49-结构简化) 实测增量重编译增幅不超过 `15%`。

## 4. 解绑的独立产品范围决策

下列六项议题涉及安装方式、支持平台、公开包或用户功能边界，本轮全部维持现状，后续每项单独量化成本后再决策：

| 独立议题                                        | 当前基线                                                                                                                                                                            | 后续单独评估前应具备的输入                                                                                |
| ----------------------------------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | --------------------------------------------------------------------------------------------------------- |
| 单 Daemon 多实例 vs 单目录进程                  | 保留单 Daemon 多实例（[R4 已定约束](implemented/r4-architecture-simplification.md#已定的约束)）                                                                                     | 以 [P27 Portable](p27-portable.md) 作为独立对照，实测共享端口、证书管理、系统服务托管与每实例物理内存成本 |
| Windows 支持范围                                | 区分正式发行矩阵与 [single-binary.md](references/single-binary.md#L50) 手动构建及 [P26](p26-windows-native-support.md) 进展                                                         | 核清二进制构建记录，单独评估生成文件 `workerd_capnp.rs` 的构建期生成方式与维护收益                        |
| 原生扩展通道（`HostExtension`）                 | [R4](implemented/r4-architecture-simplification.md) 明确保留 fd 4 Cap'n Proto 会话通道                                                                                              | 若评估改走标准 Unix Socket 服务，须先证明二进制流、背压、句柄传递、会话撤销与性能等价                     |
| 文档解析器离线 OCR                              | [document-parser](../crates/document-parser/src/parser.rs) 对扫描 PDF 与图片均使用内置 Tesseract OCR（构建消费 [bundled-tesseract.ts](../scripts/bundled-tesseract.ts) 离线源码包） | 单独明确扫描 PDF 与未配置外部视觉模型（VLM）环境下的产品合同；改 OCR 代码前不能先删离线源码缓存           |
| Containers、Browser Run、AI Search 与 Artifacts | 维持现有 Broker、双后端、内置搜索与 Git 仓库可用性                                                                                                                                  | 逐项列出外部调用者、真实数据搜索/容器配额回归结果以及外置后的插件安装与数据迁出成本                       |
| `@open-compute/sdk` 与网站仓库                  | SDK 已发布 `0.4.1`，中英文文档同步维护（衔接 [I202](i202-cf-python-and-docs.md)）                                                                                                   | 分开评估“减少入库的中间生成 JSON”与“是否停更公开 SDK 包”；保留双语用户文档与公开接口稳定                  |
