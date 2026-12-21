# P26-3 原生扩展与 Provider 协议

Windows 保留普通 Service Binding、隔离的 JS 入口、[HostExtension RPC](../third_party/workerd/src/workerd/io/host-extension.capnp) 和 workerd 到 Provider 的直接数据流。依赖 [P26-1](p26-1-config-storage.md) 的已验证文件和 [P26-2](p26-2-process-ipc.md) 的进程句柄。下文的 Windows 帧、参数和发布清单是拟新增合同。

## 1. 配置和版本

[实例配置](../crates/core/src/config/extensions.rs) 继续使用 `[extensions.local-files]` 和 `path = "./extensions/files"`。`extension.toml` 的 `[worker].main` 与 `[native].executable` 继续支持单平台原生程序，Windows 示例为 `executable = "native/files-provider.exe"`。原有单平台修订算法保持不变。

需要同一部署跨系统恢复时，运维方显式选择一份包含多平台摘要的扩展包。下例为格式示意，测试时从实际文件生成全部摘要，不可将占位符作为有效值。

```toml
[worker]
main = "worker/index.js"

[native.targets.windows-x64]
executable = "native/windows-x64/files-provider.exe"
sha256 = "<64 位小写十六进制>"

[native.targets.linux-x64]
executable = "native/linux-x64/files-provider"
sha256 = "<64 位小写十六进制>"
```

1. [local_extensions.rs](../crates/service/src/local_extensions.rs) 的 `Manifest` 严格区分单程序与目标表，必须且只能给一种。目标表非空，键来自构建目标清单，未知字段、重复键、缺本机项均拒绝。跨平台路径用 UTF-8、正斜杠和普通分量，不允许大小写别名、绝对路径、空段、点段或重解析点。单平台清单不自动升级。
2. 从已验证目录打开文件，分别限制 manifest 64 KiB、入口 64 MiB、程序 256 MiB。入口必须是 UTF-8，本机程序与声明的摘要相符。Windows 校验普通文件、可执行映像类型、执行权限和写权限，固定已打开映像。实例重启才重新加载。失败拒绝该实例启动，错误不带内容或私有目录。
3. 多平台修订采用确定性编码。以 ASCII `open-compute/extension-release/v1` 加一个 NUL 起头，顺次写入入口相对路径、入口内容 SHA-256 原始 32 字节、目标数，再按目标键的 UTF-8 字节升序写入每项的键、相对路径和程序摘要原始 32 字节。字符串均以大端 u32 字节长度开头，目标数用大端 u32。结果取 SHA-256 小写十六进制。绝对安装路径、TOML 排版和当前系统不参与修订。
4. 继续写入 [version_services.target_policy_revision](../crates/storage/src/services.rs)，[registry.rs](../crates/service/src/service_invocations/registry.rs) 在 `target_payload` 校验修订。新旧版本及回滚点分别校验，不重写既有部署。迁移工具列出不匹配的版本和绑定名，由运维方先发布新版本，缺少适配程序时明确拒绝，禁止改接同名 Worker。
5. 同步 [扩展文档](../apps/website/src/content/docs/zh/docs/extension/api.md) 及英文版、示例和 [参考 Provider](../crates/service/src/bin/host_extension_test_provider/main.rs)。校正现有架构页中 OCH1 的方向。原生 Provider 由运维方提供，测试程序只在 test-support 构建。

[transport.ts](../packages/runtime/src/services/transport.ts) 继续用 `extension.sessionIdentity` 取得工厂会话。只给扩展入口注入 `HOST`，保留 `globalOutbound: null` 与每个绑定的 `ctx.props`。普通 Worker 只能用获准的服务接口。

## 2. 从启动到取得会话

| 修改点                                                                                     | 具体工作                                                                                                                                                                                                                                                                                                                                          |
| ------------------------------------------------------------------------------------------ | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `runtime/src/supervisor/{host_extensions,actor,attempt,spawn}.rs`                          | 将 pending 中的 UnixStream 换成有所有权的控制端。Windows 在创建进程前建立本机双向命名管道，子端经继承白名单交付。进程已归入 Job 后才发布父端、代次以及用于复制句柄的进程引用。取消或失败关闭未取走的端点                                                                                                                                          |
| `service/src/run/execution/{composition,bound}.rs`、`runtime_bridge/python_preparation.rs` | 两种启动路径共享实例的 Provider 池，各自独立绑定控制端、目标进程与终止通知。准备进程不能替换主进程的 pending 项。保留两处 `HOST_EXTENSION_FACTORY`                                                                                                                                                                                                |
| `third_party/workerd/src/workerd/server/cli/{args,lib}.rs`、`server/{run,bridge}.rs`       | Windows 私有参数 `--host-extension-handle` 只接收继承的管道编号。拒绝空值、无效类型、与控制日志端重复以及混用 Unix fd 选项。Rust 接管后只转移所有权一次。`RunOptions` 持有 OwnedHandle，`factory_install_host_extension` 为 Windows 提供无截断入口，安装失败释放资源，保留 `factory_watch_host_extension`                                         |
| `factory/{worker-factory,host-extension}.c++` 和 `worker-factory-impl.h` 等头文件          | 将 `!_WIN32` 缩到传输适配。替换 install、watch、createHostExtensionSession 的 Windows 拒绝分支，绑定编译时从已安装 Broker 设置 `hasHostExtensionFactory`。保留 `acquireForCaller` 排队、`HostExtensionSession`、流读取与取消、断开监控。Windows 端将接管的管道接入 KJ AsyncIoStream，实测异步读写、取消、背压、EOF。CLI 与 session 均须有原生测试 |
| [扩展 Broker](../crates/service/src/host_extension_broker.rs)                              | `serve_generation` 显式持有目标进程和代次，`open_session` 保留按扩展名复用及串行交接。`start_provider` 使用私有 cwd、HOME、缓存和临时目录，Windows 从 `GetStdHandle(STD_INPUT_HANDLE)` 接管双向管道，禁用 CRT 文本转换。独立日志不承载协议                                                                                                        |

## 3. 字节协议与所有权

控制管道采用仅本机、限制访问的双向字节模式。每次读固定长度，允许分片，不能将单次 read 当作一帧。每条控制通道同时最多一个未完成交接。下表中 u16、u64 都用大端，magic 是 4 个 ASCII 字节。

| 顺序与方向        | Windows 帧                                | 接收方检查                                                                        |
| ----------------- | ----------------------------------------- | --------------------------------------------------------------------------------- |
| 1. workerd → ocd  | `OCH1 + u16 长度 + identity`              | 与现有请求相同，无句柄。长度 1–128，UTF-8。查当前实例的已授权会话                 |
| 2. ocd → Provider | `OCPW + u8 版本 1 + nonce[16] + u64 句柄` | 29 字节，已复制到此 Provider 的管道端。接管成功才确认                             |
| 3. Provider → ocd | `u8 状态 + nonce[16]`                     | 17 字节，状态 0 且 nonce 完全相同，5 秒内完成                                     |
| 4. ocd → workerd  | `OCHW + u8 版本 1 + u8 状态 + u64 句柄`   | 14 字节。0 为成功且必须有有效端点，1 为未授权，2 为不可用。失败的句柄字段必须为零 |

Unix 继续使用 `OCH1` 请求、`OCP2` 附加和 `SCM_RIGHTS`。Windows 不能把数字当作发送进程中的可用句柄。仅由 ocd 以 [DuplicateHandle](https://learn.microsoft.com/en-us/windows/win32/api/handleapi/nf-handleapi-duplicatehandle) 将已连接管道复制到已监管进程，复制结果不可再继承。禁止将进程句柄、会话标识或平台凭据交给 Provider。

- **交接前**　验证 identity 后创建独立的一对已连接管道，支持 overlapped I/O。使用系统访问控制拒绝远程客户端。按 [P26-7](p26-7-native-ipc.md) 转交未关联完成端口的数据端。先复制 Provider 端，交接确认前另一端留在 ocd。
- **确认后**　重新核对 `extension_for_session`、名字、代次与关停标志，仍有效才复制 workerd 端。接收方负责把本端注册到自己的事件循环。发送方及时关闭本地副本，业务字节不经过 ocd。
- **失败与取消**　为整次 acquire 设置不超过调用剩余期限的上限，覆盖控制写入和响应。调用者取消时已发出的响应仍由队列读完并丢弃端点，避免串到下一次。截断、超时、版本错误或复制后通知失败使本连接失效。确认接收方已释放，否则回收对应受管进程。禁止按可能被复用的远端数字盲目关句柄。
- **恢复**　保留 `record_failure` 的 200 ms 起步、5 秒上限、连续六次失败后到实例重启才重试。成功交接重置计数。Provider 崩溃时在途业务失败，不自动重放。主代次退出走 `clear_after_child_exit`，取消并等待尚未结束的交接，Provider 可复用。准备进程退出只清自己的连接。实例停止时保留 2 秒优雅退出与 2 秒强制回收预算。

## 4. 验收

| 场景与测试位置                                          | 必须断言                                                                                                                                                                                   |
| ------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| `local_extensions.rs` 与 `service_invocations_tests.rs` | 两平台同一目标表乱序、异盘安装得到同一修订。变更任一摘要或入口内容导致修订变化，实际程序不符时拒绝。单程序历史版本仍按旧摘要校验                                                           |
| `host_extension_broker.rs` 单测与 workerd 原生测试      | 逐字节分片能重组，错误长度、过期会话、异实例、过期 ACK、启动中止、复制后断开均无错误交付。连续两次交接首个取消，第二个只能读自己的数据                                                     |
| `p3_services_product/lifecycle_matrix.rs`               | 真正启动 Windows Provider。`FILES.list()`、`FILES.read("a.txt")`、`REPORTS.read("report.txt")` 各返回预期内容。同进程不同会话，无跨目录读取。普通 Worker 取不到 HOST，扩展没有普通出站能力 |
| 真实流、限额和清理                                      | 8 MiB 请求及响应分别测等值与加一。64 KiB 单次读取、64 MiB 总量同测。空非终块拒绝，慢读不预取完整流，取消到达 Provider。1,024 个身份后新身份拒绝，已有绑定仍能复用                          |
| 轮换与负载                                              | 交接期间分别杀 Provider、主 workerd 和准备进程。核实按正确层级恢复，无重复执行。预热后连续 100 轮开关会话，排空后会话端点计数回到基线，进程句柄无持续增长                                  |

运行 `services-product services-rpc services-events services-recovery python-services isolation`。另运行扩展单元测试和 fork 原生用例。保留两端帧长度、状态与资源计数的脱敏结果，禁止记录句柄值、nonce、身份和业务内容。
