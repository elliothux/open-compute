# R6 简化哈希与重复校验

状态：**已完成（2026-12-26，`81a0f7c`、`101c6f3`）**。R6 解除 Worker 部署摘要对平台构建清单与 `bun.lock` 的耦合，并消除 R2 上传、静态资源清单、Worker 上传与周边模块的重复哈希和重复序列化。同一份不可变数据在同一次操作内只计算一次摘要；读回文件、接收外部输入或跨进程边界仍校验实际内容。

## 目标与关键决策

- **部署摘要与构建输入解耦（§1）**：新部署只对不可变部署内容与配置取摘要，不再混入平台构建清单、`bun.lock` 或 Loader 版本号；旧记录在副本上按来源版本验证后一次性转换并保留原始摘要，不覆盖旧摘要或长期维护两套加载器。
- **按需计算与单次规范字节复用（§2–§3）**：R2 普通 `PUT` 仅计算 MD5 与调用方请求的至多一种额外摘要算法；静态资源清单在单次部署、加载或请求中复用同一份已验证规范字节；Worker 内存上传由构造器直接向部署与 DO 交付 `CanonicalBundle`，省去构造后重新解析和重算。
- **保留完整性边界**：内容寻址、跨重启幂等、凭证与签名、外部协议校验、本地 envelope 落盘校验、S3 `Content-MD5`、备份恢复与接收端独立帧校验全部保留。

## 最终结果

### §1 构建与部署摘要解耦（`81a0f7c`）

- 落地解耦后的 [`WorkerCodeDescriptor`](../../crates/workers/src/descriptor.rs) v2（`LOADER_SCHEMA_VERSION = 4`），[运行时资产摘要](../../crates/runtime/src/digest.rs)排除 `manifest.json`，平台构建输入仅用于构建校验。
- 落地旧版 Loader v1/v2/v3 的[旧格式描述校验](../../crates/workers/src/descriptor/legacy.rs)与[升级转换](../../crates/workers/src/upgrade.rs)，在控制库 [V28](../../crates/storage/refinery-migrations/control/V28__decoupled_worker_digests.sql) `version_legacy_digests` 中保留原始摘要；启动时按实际依赖失效编译缓存并允许离线重建 [Python 快照](../../crates/workers/src/python_artifact.rs)。

### §2 R2 普通 PUT 与静态资源清单（`101c6f3`）

- 在 [`r2_model.rs`](../../crates/artifacts/src/r2_model.rs)、[`r2.rs`](../../crates/artifacts/src/r2.rs) 与 [`r2_backend_staging.rs`](../../crates/service/src/r2_backend_staging.rs) 中新增 `R2ChecksumKind` 与 `ExtraHasher`，`hash_file` 按需仅算 MD5 及至多一种指定 SHA，`md5_file` 仅算 MD5，并在管理端与 Worker 两条 PUT 路径透传已验证算法选择。
- 在 [`assets.rs`](../../crates/workers/src/assets.rs)、[`assets/handler.rs`](../../crates/workers/src/assets/handler.rs)、[`pipeline/controller.rs`](../../crates/workers/src/pipeline/controller.rs)、[`runtime_source/resolution.rs`](../../crates/workers/src/runtime_source/resolution.rs) 与 [`asset_backend.rs`](../../crates/service/src/asset_backend.rs) 中引入 `ValidatedAssetManifest`、`ValidatedAssetRoutingConfig`、`PreparedAssets` 与 `plan_asset_response_validated`，单次部署、加载或请求最多生成并哈希一次清单规范字节。

### §3 Worker 上传直传与静态文件去重（`101c6f3`）

- [`CanonicalBundle`](../../crates/workers/src/bundle.rs) 改由零拷贝 `Bytes` 承载，消除 [multipart 上传](../../crates/service/src/workers_http/v4/multipart.rs) 的 `build → parse` 重复摘要；[`UploadInput`](../../crates/service/src/workers_http/v4/domain/upload.rs)、[`pipeline.rs`](../../crates/workers/src/pipeline.rs) 与 [`do_lifecycle.rs`](../../crates/service/src/workers_http/v4/do_lifecycle.rs) 直接接收并复用 `CanonicalBundle::sha256()`。
- [静态文件上传](../../crates/service/src/workers_http/v4/assets.rs)按 `(内容, 扩展名)` 复用一次 Base64 编码与 BLAKE3 标识，同时保留逐路径大小校验和独立的内部 SHA-256 对象寻址。

### §4 周边模块清理（`101c6f3`）

- [本地对象写入](../../crates/artifacts/src/local/envelope.rs)将对象路径 SHA-256 提至加密分块循环外，复用于分块 AAD 与文件头。
- [D1 导入上传](../../crates/service/src/cloudflare_v4/d1_signed.rs)复用后端已核对的 `etag_md5`，删除二次全量 MD5 扫描。
- [运行配置缓存](../../crates/runtime/src/compile.rs)写 sidecar 校验文件时复用 `content_hash`，`CompiledConfig::read_bytes()` 直接返回已校验字节；[网关控制](../../crates/service/src/gateway_control.rs)写元数据与返回值共用单次 `config_sha256`。
- [Workflow 绑定](../../crates/storage/src/workflows/bindings.rs)与 [Python 身份](../../crates/workers/src/python_artifact.rs)拆分 `validate()` 与摘要计算；[Cron 构建](../../crates/workers/src/pipeline/products.rs)与[读回](../../crates/storage/src/cron.rs)共用规范编码逻辑。
- [文档解析帧](../../crates/document-parser/src/frame.rs)发送端仅对新生成不可变内容单次计算摘要，接收端继续独立验证。
- [启动流程](../../crates/service/src/run/startup.rs)与[发行信息](../../crates/service/src/capabilities.rs)复用同次生成的能力清单；[存储构建脚本](../../crates/storage/build.rs)移除仅供测试的旧 SQL 摘要常量与 `sha2` 构建依赖，保留 Refinery SQL 构建追踪。

## 已接受的限制与后续归属

- R2 分片上传继续沿用原多段流程；跨请求静态清单缓存暂不引入，视真实流量再评估。
- 与 §1 配套的 [R5](../r5-upgrade-reliability.md) 真实旧发行版二进制跨版演练留待正式发布前在 [安装生命周期](../../test/install-lifecycle/run.py) 验证。
- 与 §2–§4 同批合入的 Phase 2 热点修复与实施前后实测对照见 [R8.1](../r8-1-hot-path-and-control-cleanup.md#6-phase-2-实施前后实测对照)。
