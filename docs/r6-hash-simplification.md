# R6 简化哈希与重复校验

**§1 已在 `dev` 交付（`81a0f7c`）；§2–§4 留待 Phase 2 实施。** §1 已落地解耦后的 [`WorkerCodeDescriptor` v2](../crates/workers/src/descriptor.rs)（`LOADER_SCHEMA_VERSION = 4`）、[运行时资产摘要](../crates/runtime/src/digest.rs)排除 `manifest.json`，以及旧版 Loader v1/v2/v3 的[校验与转换](../crates/workers/src/upgrade.rs)。§2–§4 继续减少 R2 上传、静态资源请求、Worker 上传与周边模块的重复计算；同一份不可变数据在同一次操作里算一次即可，读回文件、接收外部输入或切换进程后仍校验实际内容。

## 1. 升级为什么会影响用户的程序

用户没有改代码，平台换了依赖锁文件，旧 Worker 也可能加载失败。历史实现中有三道各自独立的检查。

1. [Refinery](../crates/storage/src/schema_migrations.rs) 核对平台 SQL 迁移历史。已发布 SQL 保持不变，租户 [D1 业务迁移](../crates/storage/src/d1/execution.rs) 另行管理。
2. [控制库](../crates/storage/src/migrations.rs) 在迁移后检查所有 staging、validating、ready 版本。Loader 格式与目标版本不同就拒绝启动，包括已下线但保留的版本。当前 [Worker 包格式](../crates/workers/src/bundle.rs) 是 1，[Loader 格式](../crates/storage/src/worker_repository/model.rs) 已随 §1 由 3 升至 4，两者独立。
3. 解耦前，[加载器](../crates/workers/src/runtime_source.rs)会重建[部署描述](../crates/workers/src/descriptor.rs)，与[部署时保存](../crates/workers/src/pipeline/controller.rs)的 `worker_code_sha256` 和调用方预期值比较；计算时混入了 Loader 格式和整份[平台构建清单](../packages/runtime/build.ts)的摘要，清单把根目录的 `bun.lock`、构建脚本和编译结果放在一起。

在本地清单副本中只替换 `bun.lock` 的输入摘要，103 项输出记录全部相同，清单摘要仍然改变。这验证了输入依赖，不能单凭它认定 [#159](https://github.com/elliothux/open-compute/issues/159) 的现场失败发生在第三关。

### 与 [R5](r5-upgrade-reliability.md) 一起交付（已在 `81a0f7c` 完成）

- 已交付解耦后的 `WorkerCodeDescriptor` v2：新部署仅对不可变部署内容和配置取摘要，不含平台构建清单或 Loader 版本号；[运行时资产摘要](../crates/runtime/src/digest.rs)排除 `manifest.json`，平台构建输入留给构建校验。
- 已交付旧版 Loader v1/v2/v3 的[旧格式描述校验](../crates/workers/src/descriptor/legacy.rs)与[升级转换](../crates/workers/src/upgrade.rs)：先在副本上按来源版本验证原包、描述和引用，再一次性转换平台记录，并在控制库 [V28](../crates/storage/refinery-migrations/control/V28__decoupled_worker_digests.sql) `version_legacy_digests` 中保留原始摘要。
- 保留原包、模块、静态资源、兼容日期与开关、绑定和密钥版本、资源 ID、版本 ID、历史与流量；启动时按实际依赖失效编译缓存并允许离线重建 [Python 快照](../crates/workers/src/python_artifact.rs)，不覆盖旧摘要或长期维护两套加载器。
- 已覆盖仅构建输入变化、真实 Loader 变化、原包损坏与仅有非活动版本的测试验证。

## 2. 优先减少大文件和高频请求的工作

### R2 普通 PUT

[管理端和 Worker](../crates/service/src/r2_backend_staging.rs) 写完暂存文件后，[一次读取](../crates/artifacts/src/r2.rs)同时计算 MD5、SHA-1、SHA-256、SHA-384 和 SHA-512。[校验与返回元数据](../crates/artifacts/src/r2_model.rs)只需要 MD5 和请求指定的至多一种额外算法。默认请求的四种 SHA 结果都没有用到。

让暂存函数接收已验证的算法选择。保留长度检查、调用方指定的校验、并发限制、取消清理和后端独立的完整性检查。[本地写入](../crates/artifacts/src/local/envelope.rs)还会校验落盘内容，[S3](../crates/artifacts/src/client.rs)会计算 Content-MD5。分片上传另走原流程。分别验证默认、五种指定算法、错误值、空文件、取消及本地和 S3 读回的 ETag 与元数据。

### 静态资源请求

[资源后端](../crates/service/src/asset_backend.rs)成功进入[路由](../crates/workers/src/assets/handler.rs)时，一份清单生成 **5 次 JSON，遍历校验条目 3 次，计算 SHA-256 1 次**。[清单校验](../crates/workers/src/assets.rs)为检查长度生成一次 JSON，取规范字节又生成一次。取摘要和比对原文各生成两次，路由再生成一次。

带静态资源的新版本在写入记录前，按调用链还会生成至少 **14 次**清单 JSON。[检查资源](../crates/workers/src/pipeline/runtime_features.rs) 1 次、[幂等指纹](../crates/workers/src/pipeline/validation.rs) 2 次、[预留空间](../crates/workers/src/pipeline.rs) 2 次、部署描述 5 次、准备入库 4 次。加载时，核对数据库中的清单和重建描述又分别生成 4 次和 5 次。

复用同一份字节核对长度、摘要和原文，路由接收已验证的清单。[部署](../crates/workers/src/pipeline/controller.rs)、生成描述和[加载](../crates/workers/src/runtime_source/resolution.rs)复用这条逻辑。每次请求仍固定版本、检查访问权限和对象归属。

用损坏清单、乱序路径、超限、HEAD、304、回滚和删除验证，单次请求最多生成一次清单 JSON。再按真实流量判断是否值得跨请求缓存。

### 本机对照

macOS arm64，Rust release，预热后轮换执行 9 轮，表中为中位数。R2 按 64 KiB 分块读取已缓存的 32 MiB 文件。清单使用仓库的条目校验和序列化代码，计入 JSON 解析、摘要和原文比对。

两组均只测局部代码，未计入数据库、网络和后端存储。

| 场景               |  当前耗时 | 复用或按需计算 |
| ------------------ | --------: | -------------: |
| R2 默认 PUT        | 292.42 ms |       52.59 ms |
| R2 指定 SHA-256    | 292.42 ms |      145.30 ms |
| 静态清单 100 条    |   0.42 ms |        0.21 ms |
| 静态清单 1,000 条  |   2.32 ms |        1.20 ms |
| 静态清单 20,000 条 |  39.32 ms |       20.57 ms |

## 3. 下一批简化 Worker 上传

普通 multipart 内存上传成功时，模块和整包各算三轮摘要。暂存文件上传另算。

1. [上传解析](../crates/service/src/workers_http/v4/multipart.rs)调用 [build](../crates/workers/src/bundle.rs)，为各模块计算摘要，随后调用 parse 再验各模块并计算整包摘要，最后只留下字节。
2. [上传对象](../crates/service/src/workers_http/v4/domain/upload.rs)把字节交给[部署流程](../crates/workers/src/pipeline.rs)，复制整包、再次解析、再算模块和整包摘要。[声明式 DO 导出](../crates/service/src/workers_http/v4/do_lifecycle.rs)还可能另算一次整包摘要。
3. 入库时再复制为 Bytes，[对象存储](../crates/artifacts/src/store/backend.rs)按流收集为 Vec 并校验整包。多处调用的 `bundle.sha256()` 本身只是读取已有值。

先让刚构造好的包直接交给部署和 DO，保留模块顺序、边界、大小与类型检查。内部构造和外部解析共用规则，外部字节和通用流入口继续验证。测大包的峰值内存与处理时间，并对比原包字节、摘要、幂等重试、回滚和损坏包拒绝结果。

[静态文件上传](../crates/service/src/workers_http/v4/assets.rs)对所有匹配路径逐项做 Base64 编码和 BLAKE3。相同内容和扩展名只需算一次，仍须逐项检查大小。协议使用的文件标识和内部对象地址输入不同，不能互换。

## 4. 小改动随对应模块交付

- [本地对象写入](../crates/artifacts/src/local/envelope.rs)在加密分块循环里反复计算同一个对象路径的摘要。移到循环外，原样用于各块和文件头，保持加密格式与校验一致。
- [D1 上传](../crates/service/src/cloudflare_v4/d1_signed.rs)丢掉[后端](../crates/service/src/d1_backend_transfer.rs)已核对的 `etag_md5`，又扫一遍 SQL。直接用成功记录返回带引号的 ETag，核对重试、错误摘要及导入读回。
- [运行配置](../crates/runtime/src/compile.rs)写校验文件时复用已有摘要。启动读取直接交付同一次打开时已验过的字节，省去回卷重读。每次打开缓存仍要校验。[网关](../crates/service/src/gateway_control.rs)写元数据和返回结果共用同一份配置摘要。
- [Workflow 绑定](../crates/storage/src/workflows/bindings.rs)和 Python 身份把字段校验从摘要函数分离，调用者只需校验时停止生成随即丢弃的摘要。服务和内置绑定同理，省去无用序列化。
- [文档解析](../crates/document-parser/src/frame.rs)发送端只对自己刚生成且仍不可变的内容复用摘要，接收端独立验证。[Cron 构建](../crates/workers/src/pipeline/products.rs)和[读回](../crates/storage/src/cron.rs)共用一份规范编码逻辑，保留读回比对。
- [启动](../crates/service/src/run/startup.rs)与[发行信息](../crates/service/src/capabilities.rs)复用同次生成的能力清单。[存储构建](../crates/storage/build.rs)先核对旧 SQL 摘要常量的使用者，仅供测试的移入测试。继续追踪 Refinery SQL 构建输入。

## 5. 盘点范围与保留项

基于 `cd6a85027`，按路径与 Rust 测试属性分组，统计直接创建摘要或 MAC 的代码位置。Rust 源码候选 243 处，其中 SHA-256 198 处，另有构建 14 处、测试 245 处。源码候选含条件编译和仅测试调用的辅助函数。

另查脚本与前端，排除第三方子模块。静态命中数不能换算成调用次数或可删数量。

在内存中重放七组 Refinery 迁移，61 张表有 85 个列名匹配摘要相关词，含密钥标识等关联字段。相同摘要作为多个表的引用不代表重复计算。保留内容寻址、跨重启幂等、凭证与签名、外部协议、备份恢复和发行校验。
