# P26-2 进程监管、私有通信与 workerd 配置

Windows 由 `ocd` 持有子进程和私有端点。只有验证启动事件、对端身份和实际探活都成功，当前实例才发布可接流量的 workerd。先读 [P26](p26-windows-native-support.md) 和 [目录合同](p26-1-config-storage.md)。

## 1. 按调用方向改类型

下表中的类型名为建议新增的内部类型。先把 Unix 调用方接到新类型并运行原测试，再加 Windows 后端。按编译目标选择具体实现，不让 Windows 代码伪造路径、PID 组或 fd。

| 持有者                                                               | 迁移点                                                                                                                                                          | 生命周期                                                                |
| -------------------------------------------------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------- | ----------------------------------------------------------------------- |
| `crates/host`                                                        | `ChildTree` 封装 Unix 进程组或 Windows Job、主进程句柄与完成通知。`LocalControl` 提供本机控制流的监听、连接与对端验证                                           | 句柄单一所有者，关闭幂等，等待均传入截止时间                            |
| `runtime/src/compile.rs`、`digest.rs`                                | 将静态监听规格和实际绑定结果分开。Unix 仍渲染路径，Windows 按 P26-7 选择模板                                                                                    | 编译缓存可跨重启复用，不能携带临时密钥                                  |
| `runtime/src/supervisor/{mod,spawn,state,actor}.rs`                  | `ExternalServiceAddress` 用带类型端点。`LiveRuntime.socket_path`、`SupervisorSnapshot.ingress_socket` 改为可发布的入口引用。`DirectoryServicePath` 仍为真实目录 | 公开快照只含非敏感信息，实际连接器由当前启动代次持有                    |
| `service/src/run/{startup,execution/composition,execution/bound}.rs` | 由实例持有三类回调监听器，`http.rs` 中的 `PrivateUnixListener` 拆出平台接入层，复用原路由、限额和错误脱敏                                                       | 先 bind 再提供地址，实例停机时关闭监听器。重启 workerd 时撤销旧代次连接 |
| `service/src/runtime_bridge.rs` 及子模块                             | `transport.rs` 统一连接。dispatch、browser_actions、custom_events、worker_loaders、workflow、websocket 和 Python 不再自行从路径构造连接                         | 按实例和 `StartupId` 取得端点与授权的同一份快照，禁止跨代次复用连接池   |

## 2. 创建进程与回收

1. 改 [process.rs](../crates/runtime/src/process.rs)、`process/execution.rs`、`persistent_process.rs`、`launch_resources.rs`、`lease.rs` 和 `supervisor/owner.rs`。对短任务、常驻 Provider、workerd 都执行已验证映像，使用绝对路径、私有工作目录和显式环境。系统所需变量按用途列入允许列表，禁止继承父进程整份环境。
2. 创建 Job，设置最后一个句柄关闭时终止，禁止子进程继承 Job。用 [JOB_LIST 和 HANDLE_LIST](https://learn.microsoft.com/en-us/windows/win32/api/processthreadsapi/nf-processthreadsapi-updateprocthreadattribute) 在创建时完成归组和句柄筛选。若采用挂起创建，先通过 [P26-8](p26-8-windows-host.md) 的父进程中途退出测试。CI 运行在已有 Job 中也要验收归组结果。
3. `spawn.rs` 按角色建通道。stdin 只传 `serve --binary -` 的配置，stdout/stderr 分开有界收集。listen 事件走单独的管道，[扩展 Broker](p26-3-host-extension.md)走独立双向管道。父进程创建子进程后立即释放自己不使用的子端，否则 EOF 永不到达。
4. [CLI](../third_party/workerd/src/workerd/server/cli/socket_fd/windows.rs) 的 `--control-fd=3` 读取 CRT 表，单纯继承 HANDLE 不会生成 fd 3。原型先证明启动库能够传递 CRT 描述符。若不能，在 fork 的 Windows serve 入口增加私有 `--control-handle`，读取已继承的写端，与 `--control-fd` 互斥，仅传进程内句柄编号。验证成功后只保留一种 Windows 启动方式。记录上游替代条件。
5. [actor.rs](../crates/runtime/src/supervisor/actor.rs) 的 `begin_attempt` 创建代次，`attempt.rs` 负责直到 ready 的全部子资源。任一步失败先撤销授权、关闭端点、回收进程树、收完输出，再交给原退避逻辑。迟到的事件按 `StartupId` 丢弃。禁止通过 PID 数字重开并终止未知进程。
6. 正常停机停止分发，在 `drain_timeout_ms` 内排空。Windows workerd 另继承单向管道读端，拟用 `--drain-handle` 传入，父进程独占写端。父端关闭后，子端将 EOF 转成 [run_serving](../third_party/workerd/src/workerd/server/server/run.rs) 的一个 drain 事件，随后保持 pending，避免重复触发。拒绝与其他句柄重用。扩展 Broker 意外断开仍算异常。沿用 `shutdown_grace_ms`，超时终止 Job，在 `kill_timeout_ms` 内确认树已退出。收尾失败时保持不可用，不能发布新代次。进程异常结束靠 Job 回收，重启仅清理可证归属的临时映像与租约。

[默认预算](../crates/core/src/config/runtime_products.rs)为启动 20 秒、排空 15 秒、优雅退出 10 秒、强制回收 5 秒。重启预算为 60 秒内 5 次，退避从 200 ms 到 30 秒。测试用虚拟时钟核对边界，再以真实拒绝退出子进程验证 Job 回收。父层截止时间不能被各阶段重试延长。

## 3. Windows 私有 HTTP 与 RPC

[config.capnp](../packages/runtime/config.capnp) 中 `config` 与 `prepareConfig` 都需覆盖。先按 [P26-7](p26-7-native-ipc.md) 验证传输。以下为复用上游 HTTPS 的路径，Unix 保留 Unix socket。绝不把回环地址、随机端口或 Host 头当认证。

| 发起端 → 接收端        | 配置及验证                                                                                                                                                              |
| ---------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| ocd → 主 workerd       | `sockets[name=http]` 监听 `127.0.0.1:0`，用 `https.options` 保留 `capnpConnectHost = "do-router"`。仅信任本代次允许的客户端                                             |
| 主进程及准备进程 → ocd | `runtime-source`、`binding-backend`、`observability-backend` 用 `external.https`，显式设置各自的 `certificateHost` 与信任根，地址取自实际绑定端口。三者路由和权限不混用 |
| ocd → 准备进程         | 准备进程使用独立入口、进程树、客户端身份和扩展控制管道。`/internal/prepare-python` 仍受原请求剩余时间约束                                                               |
| 准备进程 → 主进程      | `prepareConfig` 的 `do-router` 保留外部 HTTPS CONNECT，使用主代次授予的专用客户端身份。保持现有 DO 委派范围，准备进程不挂载 DO 目录，退出或主代次变化即撤销             |

**内存注入。** 在构建期从固定 workerd schema 生成所需绑定。`compile_static_config` 仍缓存无密钥模板，缓存键区分平台、配置角色、模板和注入格式。校验 `CompiledConfig::read_bytes` 后，按 schema 复制出内存消息，按 socket 和服务名逐个定位并校验唯一性，修改有类型的字段，禁止按字节搜索替换。把结果用同一 [schema](../third_party/workerd/src/workerd/server/workerd.capnp) 解码断言 `https.options`、`tlsOptions.keypair`、信任根、服务指向和 CONNECT 主机，确认两份模板的其他字段保持不变。

用成熟 TLS 库生成临时证书和密钥。按方向和主代次隔离信任根，服务端 `requireClientCerts=true`、`trustBrowserCas=false`，只配置本用途的 `trustedCertificates`。客户端验证指定服务器名，不能复用租户出站 TLS 设置。配置只经 stdin 传递，写完关闭和清理临时缓冲区。不得落入配置文件、编译目录、Debug、日志或支持包。

**换代。** 主进程预置信任本代次专用的准备客户端 CA。每次准备签发独立短期证书，仅交给该子进程。退出时确认子树和连接已清空，禁用跨进程 TLS 会话复用。回调按代次、用途和活动证书授权。主进程换代先撤销旧授权并断开连接，再发布新代次。撤销时取消已接入的连接和会话恢复凭据，不能只替换证书。用可控时钟验证到期前轮换与失败。

## 4. 发布入口与故障定位

[control.rs](../crates/runtime/src/supervisor/control.rs) 继续接受分片及 CRLF，单行最多 4 KiB，总计最多 16 KiB。实际 [listen 消息](../third_party/workerd/src/workerd/server/server/run.rs) 可以没有 address。回环 HTTPS 要求唯一的 `{"event":"listen","socket":"http","port":49152}` 形式，端口取 1–65535。管道仅接受当前子进程控制端的 http 事件和端口 0，并核对实际端点。Unix 仍验证端口 0 和 Unix 路径。

收到事件后用相同连接器请求 `/internal/ready`，仅空正文 204 成功。`probe.rs` 与 `watchdog.rs` 共用传输，`/internal/live` 保留失败计数和恢复预算。握手、读写、等待事件与清理必须受所在阶段的截止时间约束，不在每次重试时重置预算。

| 用例                                                                                                     | 通过条件                                                                                       |
| -------------------------------------------------------------------------------------------------------- | ---------------------------------------------------------------------------------------------- |
| `spawn_tests.rs` 与 supervisor fixture 分片写、重复事件、错误 socket、控制端 EOF、端口越界、仅打印伪日志 | 仅匹配当前子进程的合法控制消息加成功探活可进入 Running，其他路径有界失败，进程树和端点全部释放 |
| 控制事件正常但 readiness 返回 200、带正文、超时，运行后停止响应                                          | 启动失败与运行期 watchdog 分别按原状态机处理。恢复后 KV 请求成功，旧探活结果不能改变新代次状态 |
| 两实例并发、无证书或错误管道身份、错误用途、旧证书、已建立旧连接、跨实例调用                             | 私有 handler 调用次数为零，不泄露 payload。合法 Worker 的正常出站、绑定和日志仍可用            |
| Python 准备中主进程重启、流中断、WebSocket 关闭、DO CONNECT                                              | 旧操作明确失败或按原合同完成，无第二个 DO 所有者。新请求可用，没有重复提交                     |
| 父进程在创建、就绪、处理请求时分别被终止                                                                 | 受管子孙全部退出，其他实例及独立 Broker 仍存活。重启可重新取得锁，输出不含配置密钥             |

运行 `runtime workers isolation bindings durable-objects python-runtime python-services`，再跑 [P26-3](p26-3-host-extension.md) 的真实扩展用例。任一控制通道只能依赖未认证 TCP 时，本阶段未完成。
