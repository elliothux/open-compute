# P26-5 Containers、Gateway 与本机产品

Windows 保留独立 Broker、合格 Linux Docker Engine、现有应用及 sidecar 镜像。宿主程序按 [P26-2](p26-2-process-ipc.md) 运行，系统服务身份按 [P26-4](p26-4-system-services.md) 验证。优先用 Windows 原生 Broker 做通全部产品用例。

## 1. 先验证 Docker 服务端

先对候选 Engine 运行现有 Broker 的实际探测，并记录 Engine 版本、架构、存储驱动、真实限额和快照结果。按[现有条件](references/containers.md)准备不可变探测镜像、sidecar、helper 卷及摘要。Linux 客户端探测后仍需由 Windows Broker 复测。系统作用域必须在无人登录的冷启动环境验证 Engine 可用性、Broker 独立自启和迟到后的有界恢复。Broker 若作为服务安装，使用单独的 SCM 定义、账户、配置和生命周期，不能复用 daemon 的 `__windows-service-v1` 入口或由 `ocd setup` 隐式创建。

[Engine::qualify](../crates/service/src/container_broker/engine.rs) 中的 Linux 判断保留。确认 rootful、Engine API 至少 1.42、cgroup v2、seccomp、overlay2 和 XFS project quota，实测 CPU、内存、PID、文件数、可写层与目录配额。Docker Desktop 只作为候选。若默认后端不满足，列出具体失败项，换到能真实执行这些限制的运维环境。禁止降低探测条件或伪造 qualified。

## 2. 配置与路由

以下是 **Windows 拟议字段**，请分别替换[完整示例](references/containers.md)中同用途的字段。其他必填的资源、镜像、请求上限与 provider contract 摘要仍使用原值。SID 为允许访问 Broker 的 daemon 运行身份，Engine 管道名由运维方显式提供。

```toml
# 独立 broker.toml 的顶层字段，Windows 用 peer_sid 代替 peer_uid
socket = '\\.\pipe\open-compute-broker-production'
engine_socket = '\\.\pipe\docker_engine'
peer_sid = '<daemon 的实际 SID>'
spool_dir = 'D:\OpenComputeBroker\spool'
state_dir = 'D:\OpenComputeBroker\state'
relay_host = '127.0.0.1'
```

```toml
# 实例 compute.toml 的局部字段
[containers]
broker_socket = '\\.\pipe\open-compute-broker-production'
```

- 在 [config/containers.rs](../crates/core/src/config/containers.rs) 和 `container_broker/contract.rs` 解析两种不同用途的端点。Windows Broker 名只接受本机固定前缀和一个非空 ASCII slug，Engine 名只接受显式本地管道，拒绝远程主机、控制字符、空段、点段和角色重叠。Windows 拒绝 `peer_uid`，Unix 拒绝 `peer_sid`。Unix 路径的 103 字节限制不得套用到 Windows。
- `cli/container_broker.rs` 保留独立 `ocd container-broker --broker-config <文件>`、64 KiB 上限和选择器冲突。Windows 前台取消使用共享退出机制。`socket.rs`、`server.rs` 实现管道 accept 和 SID 授权。只允许指定 daemon 身份及其同身份 workerd 访问，在运行产品的身份中，仅独立 Broker 账户可接入 Engine。用户任务如与 Docker Desktop 共用有 Engine 权限的登录账号，须先隔离运行身份，验证 workerd 无直接访问权。
- `engine.rs` 的 `reqwest.unix_socket` 和 `engine/anchor.rs` 的 `UnixStream` 必须一起替换。抽取 HTTP/1 连接层，Windows 使用 [P26-7](p26-7-native-ipc.md) 的异步管道，支持普通请求、分块响应、双向 upgrade 和 EOF。保持无代理、无重定向、连接超时、字节上限及 `server/native.rs` 的升级语义。检查所有返回 `reqwest::Response` 的消费者。
- Anchor 记录已认证服务端进程与连接身份。按平台验证每次新连接仍属于同一后端。连接中断、服务端被替换或探测失败后拒绝后续变更，保留 `journal.rs` 的不确定结果记录。不得通过自动重试复制执行。
- [client.rs](../crates/service/src/container_broker/client.rs) 仍请求 `/open-compute/v1/contract`，检查版本、runtime、摘要、资源、快照与实例上限。`spool.rs` 和 `journal.rs` 采用私有 NTFS 目录和单写锁，Broker 重启后按原持久记录恢复。

## 3. workerd 和 sidecar 两条连接

**Docker 请求。** [container_provider.rs](../crates/runtime/src/container_provider.rs) 只给 `localDocker.socketPath` 注入经校验的 Broker 端点，保留 `containerEgressInterceptorImage`。Windows 内部序列化拟用 `npipe:open-compute-broker-<slug>`。在 [container-client.c++](../third_party/workerd/src/workerd/server/container-client.c++) 抽取仅供 Docker 客户端使用的连接函数，覆盖普通、binary、streamed、exec 和手写 connect 路径。不能让租户通用网络解析器获得命名管道权限。先分别验证客户端到 Broker 和 Broker 到 Engine 的半关闭。`server/native.rs`、`relay.rs` 和 KJ 的 `shutdownWrite` 需要保留输出方向。

**sidecar 请求。** [relay.rs](../crates/service/src/container_broker/relay.rs) 把 inspect 中的 39001/tcp 改写成 workerd 所在 Windows 上可达的受控回环端口。保留每份租约的 token、反向连接、取消和并发预算。逐项验证回环访问、CA 读取、配置更新和回调，不能假设 Linux 虚拟网络与 Windows 回环等价。若现有 Linux Broker 独立部署，须先明确提供同等私有传输和回环映射，不能静默切换。

**真实验收。** 移植 `test/containers-fixture` 中依赖 UID、Unix socket、进程组和 Linux 工具的宿主准备逻辑。镜像内部的 Linux helper、PTY 和 XFS 操作保持原样。对同一镜像运行 `containers`，断言如下。

| 触发                                                                    | 通过条件                                                                              |
| ----------------------------------------------------------------------- | ------------------------------------------------------------------------------------- |
| 错误 SID、指定 Engine 管道为 Broker、摘要不符、缺 helper 或后端配额失效 | 拒绝准入。配置错误不得触发越权 Engine 操作，探测失败要回收已确认属于本次探测的资源    |
| 创建、启动、等待、停止、强制终止、命名镜像和替换                        | 应用使用当前租约授权的 sidecar 网络命名空间。旧代次不能操作新执行，容量与库存一致     |
| exec stdin、stdout/stderr、PTY resize、半关闭、慢读与取消               | 字节、退出码、帧边界正确。结束后无挂起 exec、管道或 relay 任务                        |
| HTTP、HTTPS、TCP、WebSocket、DNS 和反向回调                             | 原应用与 SDK 均无需修改。未授权控制请求被拒绝，旧 token 不可复用                      |
| 根文件系统和目录快照、跨重启恢复、owner 丢失                            | 内容、权限、限额及排除路径与 Linux 基准一致。结果未知时不重复创建，失效后端不转移租约 |

## 4. Gateway、浏览器与解析进程

| 通道                   | 开发步骤                                                                                                                                                                                                                                                                                                                              | 验收                                                                                                                   |
| ---------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ---------------------------------------------------------------------------------------------------------------------- |
| Caddy 管理             | `run/gateway.rs`、`gateway_caddyfile.rs`、`gateway_control.rs` 和 `gateway_process.rs` 分开传 admin、upstream、DNS 三个端点。Windows 在定制 Caddy 原型中验证通过 [RegisterNetwork](https://pkg.go.dev/github.com/caddyserver/caddy/v2#RegisterNetwork) 接入受限管道监听。admin HTTP 只在私有管道处理，必须实际验证 admin 的监听调用点 | `caddy status`、validate、reload、拒绝配置并恢复上一份快照、重启复用 ACME 状态。无域名时仍能正常启动                   |
| 上游与 DNS             | 为反向代理实现独立的本机管道拨号，验证 Caddy 监听扩展并不自动覆盖拨号。`challenge_dns.rs` 和 [provider.go](../third_party/caddy/provider/provider.go) 同步实现受限管道控制流，保留公开 UDP/TCP DNS。配置文件只含端点名                                                                                                                | 同 daemon 多实例、域名增删、流式响应与 WebSocket、正确增删 TXT、错误身份拒绝、签发和续期。公开 DNS/ACME 用独立授权环境 |
| Browser                | `runtime/src/browser/{installation,process,cdp}.rs` 核对完整 Windows 安装及同目录资源、版本、沙箱与私有 CDP 双向管道。保留消息分隔和上下文隔离。外部 CDP 继续使用原授权引用                                                                                                                                                           | `browser` 同测托管和外部 CDP。并发会话、下载目录、进程崩溃、超时与重启后无串用。不能关闭沙箱或改为公开调试端口         |
| OCR、Images、AI Search | `bin/ocd.rs` 的 `__document-parser-v1` 入口与 `document_parser_backend/process.rs` 同步。应用进程树预算，区分 CPU、内存、超时、退出状态及输出超限，保留输入、文件写入及临时目录约束。验证 Xberg、Tesseract 和三份语言数据                                                                                                             | `cache-images search` 加文档解析 crate 的 OCR、corpus 测试。中英文样本与已有预期一致，超限不影响下一请求               |
| Python                 | 保留 [准备进程](../crates/service/src/runtime_bridge/python_preparation.rs)、只读 Pyodide 输入和单独会话。按现有工具调用规则处理空格、Unicode 路径、取消与退出码                                                                                                                                                                      | 跑全部 `python-*` 目标。部署、服务 RPC、DO、Queue、Workflow 均用同一产品预期，无多余存储所有者                         |

按 [P26-8](p26-8-windows-host.md) 验证 Chrome 双句柄接管、解析器实际限额和 Windows 独占监听。在产品配置中分别开启、关闭和重启以上组件。不能把未配置、未运行或只用模拟端点的场景登记为真实产品通过。
