# P26-8 Windows 宿主、运行限额与诊断

Windows 的宿主实现要覆盖系统启动、无人登录、资源耗尽、休眠和断电恢复。以下工作随 [P26](p26-windows-native-support.md) 对应阶段交付。原生 API 名用于说明所需语义，优先使用安全封装，先验证依赖能否满足 workspace 的 `unsafe_code = "forbid"`。

## 1. P26-1 的文件、锁和密钥

- **路径。** 为 `ocd.exe` 加含 [longPathAware](https://learn.microsoft.com/en-us/windows/win32/fileio/maximum-file-path-limitation) 的应用清单，保持 `asInvoker`，由 `--system` 命令检查实际提权状态。使用宽字符文件接口，区分供系统调用的长路径和 TOML、URL、归档中的逻辑路径。分别测试启用、未启用系统长路径设置的机器，安装器不改全机策略。逐个验证 workerd、Caddy、SQLite、Chrome 的真实路径能力，深路径错误必须发生在发布之前。
- **锁。** [DataDirLock](../crates/storage/src/lock.rs) 会在持锁时写诊断 JSON，[DaemonLock](../crates/service/src/run/daemon_lock.rs) 还有只读探测和恢复入口。Windows 用 [LockFileEx](https://learn.microsoft.com/en-us/windows/win32/api/fileapi/nf-fileapi-lockfileex) 非阻塞独占锁。对含诊断信息的专用锁文件，约定偏移 1 MiB 处锁一个字节，正文必须小于该偏移。持有者、inspect、doctor、恢复和清理用同一区间。验证只读探测句柄的权限和共享方式。保持文件身份不变，不替换持锁文件。SQLite 自有锁不参与此约定。
- **实际 I/O。** [artifacts/client.rs](../crates/artifacts/src/client.rs) 的 `read_at` 需要保留偏移读取语义。避免共享同一游标后执行 seek 与 read。用相互独立的文件对象或真正按偏移完成的 I/O，验证同文件乱序并行读、短读、取消和分片摘要。`task_workspace.rs` 的清理结合租约、打开的进程身份和完成标记，不能仅凭 PID 判断。
- **授权。** [auth.rs](../crates/service/src/auth.rs) 与 [master_key.rs](../crates/storage/src/master_key.rs) 把 Unix mode 检查移到宿主层。测试实际有效权限，覆盖父目录继承、服务重启、已有文件和替换发布。系统机器上管理员安装，服务身份必须能读密钥，普通用户不得读。服务只读程序目录，升级收据及可执行备份也由安装方维护。
- **恢复。** 维持现有主密钥格式、环境引用和快照校验。[DPAPI](https://learn.microsoft.com/en-us/windows/win32/api/dpapi/nf-dpapi-cryptprotectdata) 默认关联登录身份和本机，管理员 setup、虚拟服务账户和恢复机是三个不同上下文。不得用本机包装替换唯一可恢复密钥。测试换机器、换服务身份、缺密钥和错误密钥，不生成替代密钥覆盖已有数据。

## 2. P26-2 与 P26-5 的子进程

**进程树。** 先创建 Job、设置限额及关闭时终止策略，再在创建进程时指定归组。对于挂起创建后再归组的实现，必须验证父进程在两步之间退出仍无遗留子进程，否则不能采用。创建时将继承名单限制到每个角色，检查并发启动互不继承，Job 本身永不继承。

[Job 完成通知](https://learn.microsoft.com/en-us/windows/win32/procthread/job-objects)用于唤醒监管方。将 Job 关联到监管方管理的完成端口，消息带有树身份和代次。普通通知不保证全部送达，最终以主进程退出状态和 Job 活动进程数为准。在总截止时间内重新查询，不能仅等待一条 `ACTIVE_PROCESS_ZERO` 消息。测试主进程先退出、孙进程仍存活、已有外层 Job、错过通知和同 PID 再用。

**文档解析器。** [bin/ocd.rs](../crates/service/src/bin/ocd.rs) 的 `apply_document_parser_limits` 同时约束地址空间、CPU、普通文件写入和 core dump。输入来自租户上传的文档。由父进程在解析首字节前建立约束，子进程只拿必要的输入、输出与只读资源。保留 [配置字段](../crates/core/src/config/runtime_products.rs) 及 [process.rs](../crates/service/src/document_parser_backend/process.rs) 的字节和超时预算。

| 约束       | Windows 实现与拒绝条件                                                                                                                                                                                                                                                                     |
| ---------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| 内存       | [Job 进程内存上限](https://learn.microsoft.com/en-us/windows/win32/api/winnt/ns-winnt-jobobject_extended_limit_information)限制提交量。`max_address_space_bytes` 还包括只保留未提交的地址空间。分别实测 reserve、commit 和文件映射。若只能限制提交量，地址空间合同仍阻塞，不能改名后判通过 |
| CPU        | [Job 时间上限](https://learn.microsoft.com/en-us/windows/win32/api/winnt/ns-winnt-jobobject_basic_limit_information)计用户态。补测进程内核态与用户态合计、超限终止误差和正常等待。不能用百分比节流或墙钟超时代替 CPU 秒数。Worker isolate 继续使用独立线程时钟                             |
| 文件和崩溃 | 验证[受限令牌](https://learn.microsoft.com/en-us/windows/win32/api/securitybaseapi/nf-securitybaseapi-createrestrictedtoken)与只读资源权限能否阻止普通文件写入，覆盖临时目录、配置目录和继承句柄。异常无交互弹窗，诊断包不得收集原始转储。实测崩溃时系统转储策略，未达到现有限制要单列阻塞 |
| 后续请求   | 分别触发超限、慢读、无效文档、异常退出与取消。确认只有该子树终止，释放并发名额后下一份中英文文档解析成功，日志不含文档字节                                                                                                                                                                 |

**浏览器。** [当前启动器](../crates/runtime/src/browser/process.rs) 使用 fd 3/4。先核对锁定的 Chrome 是否具有 [AdoptPipes](https://raw.githubusercontent.com/chromium/chromium/main/content/browser/devtools/devtools_agent_host_impl.cc) 分支。Windows 保留 `--remote-debugging-pipe`，按版本验证 `--remote-debugging-io-pipes=<读句柄>,<写句柄>` 和继承名单，子端须匹配 Chromium 同步读取要求。以 `Browser.getVersion`、`Target.getTargets`、并发上下文和取消确认真实连接。覆盖 Session 0、用户登录和 Chrome 自有沙箱 Job。不能通过关闭沙箱、公开 CDP 或允许子孙脱离监管解决冲突。

## 3. P26-4 的系统状态与时间

- **setup。** 复用 `plan_interactive`、`plan_yes` 和 `execute_plan`。默认值保持 `127.0.0.1:8787`、本地存储、开启 Dashboard、立即启动。交互选择不立即启动时仍注册并启用，下次触发可启动。`SETUP_OK started=true` 要求管理器和 daemon List 均成功，另验默认实例 Ready 与真实请求。终端启动 Dashboard 由调用 CLI 打开浏览器，Session 0 的服务不操作桌面。
- **启停。** 保留 [scoped.rs](../crates/service/src/instance_ops/scoped.rs) 的管理器状态与协议双重确认。若采用 [NotifyServiceStatusChangeW](https://learn.microsoft.com/en-us/windows/win32/api/winsvc/nf-winsvc-notifyservicestatuschangew)，由专用可警报等待线程处理 APC，通知只唤醒检查，重订阅后复查状态。明确配置 [SCM 故障动作](https://learn.microsoft.com/en-us/windows/win32/api/winsvc/ns-winsvc-service_failure_actions_flag)，分别测异常终止和主动报告 STOPPED 但退出非零。测试启动中取消、服务标记删除和错过通知。低频 CLI 等待可直接复用有界轮询。
- **关机。** 系统服务注册 [PRESHUTDOWN](https://learn.microsoft.com/en-us/windows/win32/api/winsvc/ns-winsvc-service_preshutdown_info)，显式设置预算。STOP、PRESHUTDOWN 和 SHUTDOWN 都投递同一个幂等停机请求。单一绝对截止时间覆盖拒接、并发排空、强制回收及释放锁，预留收尾时间。系统关机与普通 CLI 的等待预算分开测试。用户任务覆盖锁屏、断开远程桌面、注销、再次登录与重复登录。
- **休眠。** 同测前台、用户任务与系统服务。恢复后按持久时间重新判断闹钟、定时任务、队列可见性、Workflow 和 Broker 租约。按剩余时间约束请求与探活，不能重置超时。对照原合同核对漏跑、重复投递、过期连接、watchdog 重启次数以及系统时钟回拨。不要靠阻止机器休眠通过。

## 4. P26-5 与 P26-6 的监听、诊断和发布

**网络。** 在 bind 前对独占的 Windows TCP/UDP 监听验证 [SO_EXCLUSIVEADDRUSE](https://learn.microsoft.com/en-us/windows/win32/winsock/using-so-reuseaddr-and-so-exclusiveaddruse)。公共和管理监听、DNS、Gateway、relay 分开测试 IPv4、IPv6、双栈通配、端口占用、重启和端口 0。检查 Caddy 实际拥有的监听，不能假设 Rust 选项会传给 Go。默认只监听既有回环地址，不自动修改系统防火墙。`doctor` 区分绑定冲突、访问拒绝和远端不可达。

**诊断。** 保持 `ocd logs` 与现有结构化日志。为服务初始化早于文件日志的失败提供 Windows 事件日志记录，安装期注册所需资源，载荷只含版本、阶段、错误码和耗时。写事件失败不得覆盖原错误。对 [P26-7](p26-7-native-ipc.md) 用 [ETW](https://learn.microsoft.com/en-us/windows/win32/etw/about-event-tracing) 采集受控性能追踪，关联 Job、进程退出、I/O 和资源曲线。默认支持包只带脱敏汇总，禁止原始 trace、转储、命令行和请求体。

**交付。** 单文件在干净客户端和无交互桌面的 Windows Server 上各验证一次，分别记录实测系统版本、SDK、运行库、NTFS 和产品状态，不由编译目标推断支持范围。安装后删除下载目录，重启验证任务和服务的程序路径。运行 `daemon crash-recovery snapshots browser cache-images search single-binary` 和对应单元测试，附跨账户、实际关机、休眠、强杀与恢复结果。
