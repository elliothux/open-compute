# P26-7 Windows 本机传输与异步 I/O

在 [P26-2](p26-2-process-ipc.md) 开工前确定每条通道的连接方式和关闭语义。控制面使用原生管道，长连接数据面先验证完整双向流，再决定 workerd 是否值得新增管道适配。生产只保留选定实现，连接失败不能自动切换协议。

## 1. 按使用方式选择

| 通道                          | Windows 实现                                                                                                         | 成功条件                                                                     |
| ----------------------------- | -------------------------------------------------------------------------------------------------------------------- | ---------------------------------------------------------------------------- |
| CLI → daemon、实例            | 本机命名管道，按作用域授权。单请求单响应                                                                             | 跨会话可用。用户不能操作其他作用域，停止回执不丢失                           |
| 父子控制                      | 配置、listen、排空、日志按方向分开继承。同步子端可配异步父端                                                         | 只有声明的进程持有子端，另一端关闭可观测，无端口和轮询                       |
| 扩展、Provider                | 继承控制流，按 [P26-3](p26-3-host-extension.md) 复制每个会话的数据端                                                 | 每端各归一个事件循环，业务流量直达，取消和断开不串会话                       |
| workerd 私有 HTTP、DO CONNECT | 先测现有 HTTPS，再比较下文原生管道原型                                                                               | 两种角色、三类回调、连接池、取消、WebSocket 及隧道行为一致                   |
| Caddy、Broker 与 CDP          | Caddy 本机通道及 Broker 接入用管道。CDP 使用两条继承流。[P26-5](p26-5-integrations.md) 中的 sidecar 回调保持真实网络 | DNS、跨虚拟机 relay 和公开监听仍走各自的网络协议。Docker exec 单独验收半关闭 |

`loopback:` 只连接 [workerd 同进程队列](../third_party/workerd/src/workerd/server/server/listen/loopback.rs)，无法跨进程。共享内存只在测出明确的复制瓶颈后另行论证。现有流协议需要背压、取消与生命周期管理，映射一段内存无法直接替代。

## 2. 共用管道实现

1. **名称。** [Windows 管道名](https://learn.microsoft.com/en-us/windows/win32/ipc/pipe-names)在 `\\.\pipe\` 后使用单段，完整名称至多 256 字符，按不区分大小写处理。固定前缀加角色和校验过的标识。动态端点用每次启动独有的短标识，不含路径、密钥或业务名。不同组件共用一处构造与长度检查。名称只是寻址信息。
2. **监听。** 用安全封装建立 [CreateNamedPipe](https://learn.microsoft.com/en-us/windows/win32/api/winbase/nf-winbase-createnamedpipea) 实例，启用 `PIPE_REJECT_REMOTE_CLIENTS`、`FILE_FLAG_OVERLAPPED` 和显式 DACL。首个实例用 `FILE_FLAG_FIRST_PIPE_INSTANCE`，继续监听时先补充下一实例。区分 [ConnectNamedPipe](https://learn.microsoft.com/en-us/windows/win32/api/namedpipeapi/nf-namedpipeapi-connectnamedpipe) 的已连接、异步等待和失败。并发、排队和缓冲区有上限，饱和返回忙，连接方只在剩余期限内重试。
3. **授权。** 目录 ACL 不保护管道。按[管道访问权](https://learn.microsoft.com/en-us/windows/win32/ipc/named-pipe-security-and-access-rights)给调用方所需的读写和同步权，避免通过通用写权限附带创建实例权。客户端打开时请求匹配的具体权限。有请求帧的控制端先读有界请求，业务流先验证连接身份。需要模拟客户端时，在读到首条消息后于同一线程用 [ImpersonateNamedPipeClient](https://learn.microsoft.com/en-us/windows/win32/api/namedpipeapi/nf-namedpipeapi-impersonatenamedpipeclient) 读取对端令牌并立即还原，不跨 await。还原失败不得继续调度。失败时业务处理次数为零。
4. **代次。** 同一服务身份下所有实例可能共用 SID。受管连接还须核对持有的进程对象、启动代次、用途和允许的对端。先校验对端，后发敏感内容。主进程需验证短命准备进程时，先证明可动态授予、撤销该进程的访问权，再启动握手，退出时只撤销它的连接。Broker 保留租约和合同校验。按照[威胁模型](security.md)，租户网络解析器和上传代码均不得获得管道连接能力。
5. **完成通知。** Rust 侧用 Tokio 的 Windows 异步管道及其 I/O 完成端口（IOCP），不为每条连接创建线程或额外完成端口。按 [CreateIoCompletionPort](https://learn.microsoft.com/en-us/windows/win32/api/ioapiset/nf-ioapiset-createiocompletionport) 的归属约束，待转交的端点先用未注册句柄配对，完成连接操作后才交给接收进程注册。不能直接把已由父进程 Tokio 注册的数据端交给 KJ。
6. **取消。** 每项未完成 I/O 持有缓冲区和操作状态至完成通知。调用 [CancelIoEx](https://learn.microsoft.com/en-us/windows/win32/api/ioapiset/nf-ioapiset-cancelioex) 后仍需处理正常完成、取消与失败的竞争，不能提前复用内存。停机先停止 accept，再取消、收割和释放。禁止用无期限 Flush 等客户读取，禁止写完立即 [DisconnectNamedPipe](https://learn.microsoft.com/en-us/windows/win32/api/namedpipeapi/nf-namedpipeapi-disconnectnamedpipe) 丢弃未读响应。短控制连接用读足响应后客户端关闭、服务端有界等待 EOF 的顺序。
7. **事件驱动。** [execution.rs](../crates/service/src/run/execution.rs) 的 50 ms `control.poll_once()` 在 Windows 改为异步 accept 和取消分支。保留响应截止时间，慢读客户端不得占用主循环。命令行同步调用使用有截止时间的适配，禁止在 Tokio 工作线程嵌套阻塞运行时。

## 3. workerd 私有数据面原型

先用 [P26-2](p26-2-process-ipc.md) 验证现有 workerd 配置能否承担全部请求。以下原型只在 Windows 构建分支试验，与双向 TLS 使用相同的真实上层输入。

- **启动。** 在 [spawn.rs](../crates/runtime/src/supervisor/spawn.rs) 的 `serve_argv_with_services` 复用 `--socket-addr=http=<端点>` 和 `--external-addr=<服务>=<端点>`。保留 `--directory-path` 的真实文件路径。原型用 `npipe:<短标识>`，仅允许本机固定角色。模板保留原 HTTP、CONNECT 和两处扩展工厂。不要把每次启动的标识写入静态缓存键。
- **入站。** [listen/mod.rs](../third_party/workerd/src/workerd/server/server/listen/mod.rs) 为 `StreamListener`、`Accepted` 加受限管道分支。覆盖 accept、流包装、peer、hangup、drain 和 URL 生成。只允许固定的 ingress HTTP socket。向 [control.rs](../crates/runtime/src/supervisor/control.rs) 发送 `socket=http`、`port=0`，不合成 TCP URL。按本次预期端点连接、核对进程并探活，禁用宽松的端口匹配。现有 `ListenEvent` 是空标记，回环方案须向 `LiveRuntime` 传递已验证的实际端口。
- **出站。** [services/mod.rs](../third_party/workerd/src/workerd/server/server/services/mod.rs) 只给固定 external 的 `Dialer::dial` 提供管道连接。参考 `Dialed::with_hangup`，复用 HTTP pool、CONNECT 和原 RPC 断开处理。`internet_pool`、租户 TCP 和普通地址解析器保持无管道能力。必须验证对端在无新读写时断开也能唤醒挂起请求，禁止用永不完成的 future 代替 hangup。特别验证 CONNECT 双向半关闭，普通字节管道不满足时按第 4 节评估。
- **旁路调用。** [doctor_runtime.rs](../crates/service/src/doctor_runtime.rs) 自建 `doctor.sock` 和回调，且复用了 binding 与 observability 地址。改走同一端点工厂并分开用途。同步 [准备进程](../crates/service/src/runtime_bridge/python_preparation.rs) 的 `prepare.sock`、`do-router`、独立 Broker 连接和 `supervisor/python_preparation.rs` 返回类型。doctor 必须覆盖独立目录、失败清理及运行中实例不受干扰。
- **取舍。** 同一台 Windows 主机对照冷启动、预热后小 KV 请求、大对象流、WebSocket、DO CONNECT 和取消。固定版本、并发、样本及预热时长，每组至少三轮，记录吞吐、p50/p99、CPU、内存、句柄、错误与清理时间。原生管道须通过所有产品和隔离测试，且有可重复收益或解决已证实的功能缺口，才引入额外 fork。无明确收益沿用上游 HTTPS。两者都不合格则该项阻塞。记录结论和移除条件，统一更新架构图和[内部通道说明](security.md)。

## 4. 不能丢失半关闭

[container-client.c++](../third_party/workerd/src/workerd/server/container-client.c++) 会调用 `shutdownWrite()`，[relay.rs](../crates/service/src/container_broker/relay.rs) 在输入 EOF 时也会关闭写方向。把普通双向字节管道整条断开会丢掉尚未返回的输出。将下列验证提前到选定 Docker 环境之前。

- **workerd → Broker。** 两端可控，优先验证 [go-winio 的消息管道字节流约定](https://github.com/microsoft/go-winio/blob/main/pipe.go)。底层管道为消息类型，字节读模式，专用零长度消息表示写结束。普通空写必须忽略。验证 KJ 与 Rust 实际传递该标记，不能假设通用 `AsyncWrite::shutdown` 有这个效果。无可靠支持时改用两条独立单向流并校验配对，不能丢弃 EOF。
- **Broker → Engine。** 对实际 Engine 连接器单独检查类型和语义，不向未知服务注入自定义标记。若代理吞掉 EOF 或只支持全关闭，须换用经验证的 Engine 传输或后端。普通 HTTP 成功不能通过此项。
- **验收。** 运行 `containers`。非 TTY 命令读完 stdin 才输出已知尾串及 stderr，核对完整字节、退出码和 EOF。另测空输入、取消、PTY resize、慢读、Engine 重启和中途断连。覆盖 `runtime daemon services-rpc python-services`，逐条验证提前连接、超时取消、旧连接、并发饱和和句柄回收。
