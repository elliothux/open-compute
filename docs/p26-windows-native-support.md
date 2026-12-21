# P26 Windows 原生支持

P26 要在 Windows x64 上原生运行单文件 `ocd.exe`，完整保留现有产品、接口、限额、隔离和恢复能力。状态为待实施。交付以相同 Worker、cf 配置、Build Output 和产品用例在 Windows、Linux、macOS 上得到相同可观察结果为准。

## 实施入口

先读 [P26-7 本机传输](p26-7-native-ipc.md) 和 [P26-8 Windows 宿主](p26-8-windows-host.md)，两份细则随下表各步交付。新增接口均为设计，源码变动时按职责定位。

| 步骤 | 交付内容                                                                  | 进入下一步前要拿到的结果                                                                              |
| ---- | ------------------------------------------------------------------------- | ----------------------------------------------------------------------------------------------------- |
| 0    | [P26-6 构建与 Gate 的第 1、4 节](p26-6-distribution.md)，并行做下文的原型 | 可重复的 Windows 原生构建环境，明确编译阻塞项，能启动原生测试进程并报告失败                           |
| 1    | [P26-1 配置、目录与持久化](p26-1-config-storage.md)                       | 两级 TOML 能生成、重读、登记。两种作用域互不干扰，NTFS 上的锁与恢复测试通过                           |
| 2    | [P26-2 进程监管、私有通信与 workerd 配置](p26-2-process-ipc.md)           | 前台 daemon 可部署真实 Worker，读写 KV，执行 Python 准备、DO CONNECT、重启和限额测试                  |
| 3    | [P26-3 原生扩展与 Provider 协议](p26-3-host-extension.md)                 | 同一 Provider 的两个绑定可独立调用和流式读取，跨实例拒绝，取消与崩溃可恢复                            |
| 4    | [P26-4 Windows 系统服务、用户任务与 CLI](p26-4-system-services.md)        | 普通账户登录、系统无人登录启动均可管理两个实例。停止、异常退出、重装恢复与权限测试通过                |
| 5    | [P26-5 Containers、Gateway 与本机产品](p26-5-integrations.md)             | 经 Windows Broker 访问合格 Linux Engine，真实网络、快照、PTY、Gateway、浏览器、OCR 与 Python 合同通过 |
| 6    | [P26-6 原生构建、安装升级与发行](p26-6-distribution.md)                   | 最终 exe 离线运行，安装升级回滚、全产品对照及发行恢复通过，才可声明正式支持                           |

独立修改可并行。缺机器或授权时记录环境、命令和未验收项，继续其他工作。

## 进程与信任边界

```mermaid
flowchart TB
    subgraph win[Windows]
        CLI[本机 CLI] <-->|按作用域授权的命名管道| OCD[ocd.exe]
        UI[cf / Dashboard] --> OCD
        OCD --> Store[SQLite 和本地对象存储]
        OCD <-->|私有 HTTP 与 RPC| Runtime[workerd.exe]
        OCD <-->|会话授权与管道交接| Provider[扩展 Provider.exe]
        Runtime <-->|Cap’n Proto 直连| Provider
        OCD <-->|管理与上游| Caddy[定制 Caddy]
        OCD -->|租约与资源管理| Broker[独立 Container Broker]
        Runtime -->|受限 Docker API| Broker
    end
    subgraph linux[运维方提供的 Linux 容器环境]
        Engine[Docker Engine] --> App[应用容器]
        Engine --> Sidecar[proxy-everything 网络 sidecar]
        App <-->|共享网络命名空间| Sidecar
    end
    Broker -->|Docker Engine API| Engine
```

**Host Extension** 让运维方把本机能力作为 Service Binding 提供给指定 Worker。用户代码调用 `env.FILES`，隔离的扩展 JS 入口使用 `HOST.call` 或 `HOST.stream`。只有这个入口拿到 HOST。ocd 校验绑定并交接通道，业务字节由 workerd 和原生 Provider 直接传输。

**Containers** 的 Docker 客户端逻辑在独立 Broker 中，只有它连接真实 Engine。sidecar 是与应用共用 Linux 网络命名空间的容器。Linux 内核由运行容器的环境提供。仅启用 Containers 时需要该后端，普通 `ocd run` 不负责启动或安装 Broker、Docker、WSL 或虚拟机。

**跨平台部署** 保留 Worker 代码、绑定名、权限和版本语义。原生 Provider 各自提供匹配系统和架构的程序。已有单平台部署要按 P26-3 显式发布多平台修订，保留原来的回滚点。不能只换 exe 后绕过修订校验。

## 先验证高风险项

1. **线程 CPU 限额。** 在 [ThreadCpuClock](../third_party/workerd/src/workerd/server/thread-cpu-clock.c++) 隔离 pthread 头和实现。Windows 的 `captureCurrentThread` 复制真实线程句柄，watchdog 用 [GetThreadTimes](https://learn.microsoft.com/en-us/windows/win32/api/processthreadsapi/nf-processthreadsapi-getthreadtimes) 累加用户态和内核态时间，将 100 ns 单位安全转换为 KJ 时长。注销时在同一同步边界内停止采样并关闭一次，读取失败不得当成零消耗。对照现有短限额、忙循环、等待 I/O、相邻 isolate、终止后下一次请求和重启。记录计时分辨率与误差，沿用原用例阈值。
2. **workerd 私有通道。** 在同一原型中启动主进程和准备进程，验证继承管道、listen、双向 TLS、DO CONNECT 和 Provider 直连。用另一实例及普通 Worker 尝试访问私有入口，任何未授权请求进入业务处理器都算失败。按 P26-7 比较原生管道与现有 HTTPS，生产只选一种。
3. **真实 Linux 后端。** 记录候选 Engine 的配置和实测限额。Docker Desktop 需要与其他后端通过同一套探测。若本地后端不达标，必须给出已验证的部署拓扑和端口回调路径才能验收 Containers。
4. **Windows 宿主行为。** 在已有 Job 内创建子树，杀父进程确认孙进程退出。实际验证服务账户读写权限、运行中映像更新、同卷发布、文件持锁和启动失败回滚。原型结论决定宿主实现，禁止靠放宽权限或删除限额获得成功。
5. **限额与 EOF。** 先确认文档解析器的地址空间、CPU 和文件写入限制，以及 Docker exec 关闭输入后仍能完整读取输出。只测 Job 提交量和 HTTP 成功不足以放行。

## 实现约束

- 读根目录和涉及子目录的 AGENTS.md。沿用当前分支和已有修改。下载、外部写入、破坏性操作、runtime pin 更新和发行遵循[仓库授权规则](../AGENTS.md)。临时验证放在 `.temp/`，不提交二进制。
- 先把 Unix 专有依赖移到平台条件配置。将跨 crate 共用的文件、进程、身份和通信操作放进拟新增的 `crates/host`，编译期选择具体实现。业务策略留在调用层，保持 `unsafe_code = "forbid"`，优先使用成熟安全封装。每个 fork 改动在 [workerd 路线](workerd/README.md) 写明上游替代条件。
- 按[威胁模型](security.md)保护租户边界。随机端口、路径名和 PID 都不能单独证明对端身份。密钥、token、临时证书私钥与业务内容不得进入 argv、日志、错误、GET、编译缓存或测试报告。故障注入只放在测试和 fixture。
- 以[兼容矩阵](references/cloudflare-compatibility.md)和[已有偏差](references/p1-deviations.md)为基线。禁止增加 Windows 产品豁免、关闭绑定、改用未认证通道、提高超时掩盖失败或只在测试中模拟通过。平台实现可以不同，外部断言保持一致。

## 运行约定

在仓库根目录使用已准备好的构建输入。以下是 Gate 完成 Windows 移植后的 PowerShell 调用。先列出目标再运行，按本次改动选择对应行。子方案末尾的目标列表填在 `python test/gate.py` 之后，附加 `--keep-going`。Unix 对照使用相同目标。

```powershell
python test/gate.py runtime workers services-product --list
cargo test -p open-compute-core --lib
cargo test -p open-compute-storage --lib --features test-support
cargo test -p open-compute-runtime --lib --features test-support
cargo test -p open-compute-service --lib --features test-support
python test/gate.py daemon runtime workers isolation bindings kv --keep-going
python test/gate.py services-product services-rpc services-events services-recovery python-services --keep-going
python test/gate.py contract capabilities recorded cloudflare-sdk cf-cli cf-resources --keep-going
python test/gate.py python-main python-frameworks python-runtime python-queues python-durable-objects python-workflows --keep-going
python test/gate.py alarms scheduler queues workflow-runtime workflow-product workflow-recovery queue-workflow-recovery --keep-going
python test/gate.py assets core-products dashboard single-binary --keep-going
```

补跑子方案对应的存储、恢复、Browser、Containers、搜索和其他真实产品目标。按[测试说明](references/testing.md)执行受影响的静态检查、格式、Clippy 与源码摘要校验。完整 `python test/gate.py --workspace --jobs 2` 只在用户要求或发布时执行。Gate 不能替代 fork 原生测试、真实服务登录和重启、跨平台快照或最终发行文件测试。

## 完成判定

| 检查     | 必须交付的证据                                                                                                                                                                                                               |
| -------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| 产品对照 | 同一 revision、锁、用例输入和期望。逐目标列出发现、执行、通过、失败、跳过数量。解释平台专用替代用例。覆盖 KV、D1、R2 本地与 S3、DO、队列、定时任务、Workflow、Vectorize、Images、AI Search、日志、Dashboard 及各子方案的产品 |
| 失败恢复 | 对每个故障记录触发点、可见错误或退出码、恢复耗时、最终数据和剩余进程。重启后能继续读写，切换和回滚仍指向不可变版本。检查跨账户、跨实例和过期连接全部拒绝                                                                     |
| 原生交付 | Windows 版本、CPU、磁盘、服务身份类型、Engine、构建工具、runtime 身份、最终 exe 摘要，附实际命令与脱敏结果。发布前跑完整 Gate、覆盖率、长时间压力、安装升级和发行恢复，所有必需项通过                                        |
| 收尾     | 更新中英文用户文档、扩展协议与示例、运维手册、兼容矩阵、构建与发布说明。按[文档规则](references/README.md)归档方案，保留实际限制与结果                                                                                       |

每批交付写明改动文件、通过的命令、仍未验证的项目和下一步。只编译成功、只在 Unix 跑过、仅有 mock、跳过产品用例或缺少最终 Windows 实机结果，均不能关闭 P26。
