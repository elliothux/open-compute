# P26-4 Windows 系统服务、用户任务与 CLI

每个作用域只有一个受管 daemon。用户安装由登录任务运行，系统安装由 Windows Service Control Manager（SCM）运行。两者使用 [P26-1](p26-1-config-storage.md) 的目录与 [P26-2](p26-2-process-ipc.md) 的退出机制。实例增删和启停仍由 daemon 管理。

## 1. 服务定义与身份

| 项目         | 用户                                                                                  | 系统                                                                                                           |
| ------------ | ------------------------------------------------------------------------------------- | -------------------------------------------------------------------------------------------------------------- |
| 安装入口     | 普通用户 `ocd setup --yes`                                                            | 提升权限后 `ocd setup --system --yes`                                                                          |
| 建议固定名称 | 任务 `OpenCompute-<用户 SID>`                                                         | 服务名 `OpenCompute`，显示名 `Open Compute`                                                                    |
| 程序默认位置 | `LocalAppData\OpenCompute\bin\ocd.exe`                                                | `ProgramFiles\OpenCompute\ocd.exe`                                                                             |
| 数据根       | `LocalAppData\OpenCompute`                                                            | `ProgramData\OpenCompute`                                                                                      |
| 执行身份     | 触发登录的指定用户，交互令牌，最低权限                                                | 虚拟账户 `NT SERVICE\OpenCompute`。配置账户时无密码，限制服务目录权限                                          |
| 启动方式     | 指定 SID 登录触发，也可按需启动。ExecAction 分开传绝对程序路径、参数 `run` 和工作目录 | 自动启动的独立进程服务。ImagePath 引用已校验 exe 的完整加引号路径，后接拟新增的私有参数 `__windows-service-v1` |

用户任务设置 [IgnoreNew](https://learn.microsoft.com/en-us/windows/win32/taskschd/taskschedulerschema-multipleinstancespolicy-settingstype-element) 和 [ExecutionTimeLimit = PT0S](https://learn.microsoft.com/en-us/windows/win32/taskschd/taskschedulerschema-executiontimelimit-settingstype-element)，取消仅交流电启动及切换电池即停止的限制。登录任务不得弹窗、保存密码或把命令交给 shell。系统服务按 [CreateServiceW](https://learn.microsoft.com/en-us/windows/win32/api/winsvc/nf-winsvc-createservicew) 的虚拟账户规则安装。

在 [service_manager.rs](../crates/service/src/service_manager.rs) 按平台拆出 `service_manager/windows.rs`，在 `host_service_manager()` 选择 Windows 实现，保留 `ServiceManager` 及 fake。`SystemServiceUser` 的 UID/GID、sudo 查询和 chown 留给 Unix。Windows 按实际令牌与 SID 判定，服务身份需能创建数据、缓存、日志及密钥文件，不能改写安装目录中的程序。系统 CLI 管理操作限定提升后的管理员，用户 CLI 限定对应 SID。授权失败不自动切换作用域。

## 2. 从 setup 到运行

1. `cli.rs`、`cli/support.rs`、`setup.rs` 和 `run.rs` 替换直接使用 getuid 的分支。`--system` 明确选择系统范围，普通 `run` 继续是前台入口。仅 SCM 私有入口使用服务身份进入系统范围，直接从终端调用私有入口失败，不降级为前台运行。
2. 在 [execute_plan](../crates/service/src/setup.rs) 写入前检查既有任务或服务的名称、所有者、程序和参数，拒绝接管其他安装。取得 scope 锁，复用 staging、排他发布、bootstrap 和 `register_first_with_server`。虚拟账户授权若依赖已建服务，先创建禁用的服务定义，记录其归属，授予目录权限后才启用。安装步骤复用这条定义，禁止重复创建或提前启动。
3. 保留 `initialized` 边界。初始化前失败只回收本次创建且身份匹配的文件和定义。已有 SQLite 或进入启动阶段后保留数据、注册、密钥及可恢复的定义。安装失败要给出重试路径，`ocd start` 可重试已装服务。首次写入前落盘受限安装记录，保存阶段、作用域和程序身份。重复 setup 仅在记录、注册、文件身份一致时续装缺失步骤。成功清除记录，续装不生成新密钥。
4. `install` 注册禁用的定义，`enable` 只设置触发条件。`drop(scope_lock)` 后才能按 `start_service` 启动并等待。交互选择暂不启动仍保留已启用定义。已有服务、普通实例 setup 与首次 daemon 安装不得混用。`ocd instance setup` 经 daemon 的 Create 创建实例，不能注册另一个任务或服务。
5. [bin/ocd.rs](../crates/service/src/bin/ocd.rs) 中保留文档解析子命令，在创建通用 Tokio runtime 和执行更新检查前分派 SCM 专用入口。主线程立即连接 [SCM dispatcher](https://learn.microsoft.com/en-us/windows/win32/api/winsvc/nf-winsvc-startservicectrldispatcherw)，在 ServiceMain 注册控制处理器，建立日志与 runtime，复用普通 daemon 启动函数。
6. [ServiceMain](https://learn.microsoft.com/en-us/windows/win32/services/service-servicemain-function) 报 START_PENDING，长操作按实际进度更新 checkpoint 与 wait hint。公共监听、作用域锁和控制服务可用后报 RUNNING，按 [P26-8](p26-8-windows-host.md) 接受 STOP、PRESHUTDOWN 和 SHUTDOWN。实例 readiness 单独报告，不能将 SCM Running 视为全部实例 Ready。
7. 控制回调只发取消信号。`run_until_signal` 将 Ctrl+C、服务停止、系统关机和用户任务的受权停机请求汇入同一退出分支。先报 STOP_PENDING，停止接收新任务，通知所有实例并发排空，关闭 Gateway、workerd、Provider 与监听，释放数据锁和 scope 锁，最后一次报告 STOPPED。异常退出保留非零结果。拟设任务失败每 [1 分钟](https://learn.microsoft.com/en-us/windows/win32/taskschd/tasksettings-restartinterval)重试一次，共 3 次。SCM 失败动作设为 3 次延迟重启后 NONE，1 小时无失败后重置。正常停止不重启。

## 3. 控制端点

`run/daemon_control.rs` 与 `instance_control.rs` 保留两套 JSON 消息。Windows 建议端点名如下。`scopeKey` 为 `system` 或 `user-<SID>`，`id` 为已解析的 InstanceId。测试根用独立命名空间。

```text
\\.\pipe\open-compute-<scopeKey>-daemon
\\.\pipe\open-compute-<scopeKey>-instance-<id>
```

- 按 [P26-7](p26-7-native-ipc.md) 实现单段命名、异步监听、双向身份与短连接收尾。服务端检查调用者令牌，客户端核对服务进程和安装映像。拒绝跨用户或跨 scope 操作。
- daemon 的 `DaemonSocket::bind`、`handle_connection`、`exchange` 共享单行 UTF-8 JSON，读取请求最多 16 KiB、2 秒，客户端写入 3 秒，响应最多 256 KiB。沿用 `response_timeout` 的分类。List 等 3 秒，Stop 与 CaddyReload/Validate 30 秒，Add/Create/Remove/Start 60 秒，缓存清理 300 秒。
- 用户任务缺少 SCM STOP。新增仅 Windows 用户作用域的私有 daemon 请求 `shutdown_daemon`，由同 SID 的受权客户端发送。daemon 先回复已受理，再触发全局停机。它必须与现有 `Stop { instance_id }` 和实例 `Shutdown` 分开。管道失联时不能按同名进程强杀，返回可诊断错误。
- 实例保留 `GenerationDescriptor` schema 1、Status、Shutdown 和 DashboardLoginCode。按字节拼出完整 UTF-8 行再解析，保留 2 秒读写、16 KiB 请求和 64 KiB 响应上限，校验实例 ID、作用域、配置和启动 ID。登录码仅回给请求者。`control.sock` 的存在性判断改为实际 exchange，状态文件不单独证明存活。

## 4. ServiceManager 方法与状态

| 方法或调用点        | Windows 行为及失败处理                                                                                                                                                                              |
| ------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `install / enable`  | 同一已确认安装可重试，身份、路径或命令不匹配返回冲突。只更新当前作用域，不改其他任务                                                                                                                |
| `start / is_active` | 任务调用 Run，服务调用 StartService。区分 pending、运行、已停、缺失与查询被拒。`instance_ops/scoped.rs` 用管理器状态和 List 双重判定，60 秒截止，轮询间隔沿用 100 ms                                |
| `stop / restart`    | 用户发私有停止请求，系统发 SCM STOP。共享 30 秒默认截止时间，并行回收。确认受管进程停止、控制端不可达、作用域与实例锁可取得。锁仍占用或权限错误不算成功。restart 等旧代次完全退出再启动并核对新代次 |
| `logs`              | 将已脱敏日志写到作用域私有 `logs/ocd.log`。普通查询按现有尾部行数和字节限制返回。`cli/daemon.rs` 的 `logs --follow` 改成持续向输出流写入，支持截断、文件替换和 Ctrl+C，禁止无限累积为 String        |
| `uninstall`         | 停止并确认锁释放，再删除确属本安装的任务或服务。保留配置、SQLite、密钥、对象和其他作用域。purge 继续使用已有单独确认和 dry-run，S3 不删除                                                           |

## 5. 实机验收

在隔离测试机分组运行。系统组在提升后的终端为下列命令加 `--system`。逐条检查退出码。

```powershell
ocd setup --yes
ocd status --json
ocd instances --json
ocd config check --json
ocd restart
ocd logs
ocd stop
ocd start
```

| 场景                                                | 预期                                                                                                                           |
| --------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------ |
| 首装、重复 setup、登录或重启                        | 首装一条注册、一个 daemon。重复 setup 明确拒绝且原令牌和数据不变。用户登录启动，系统机未登录即能响应                           |
| 实例 A、B 同时运行，重启 A 后停止 B                 | A 的启动 ID 改变，B 在 A 重启时持续服务。实例控制不改持久 autostart，不重启 daemon                                             |
| 同时启动、控制端故障、端口占用、初始化后安装失败    | 无重复 daemon。正确超时或报冲突。修复后重试，实例 ID 和密钥保持，不能靠删库恢复                                                |
| 未提权系统操作、用户 B 操作 A、服务账户访问受限目录 | 预期拒绝或明确的配置错误，未写另一作用域。管理 API 仍需原有认证                                                                |
| stop、强杀 daemon、重新启动、卸载                   | stop 后立即可离线检查。强杀无残留子孙，Broker 不受影响。连续失败到上限后停止重启，可手动启动。卸载后数据可恢复，任务或服务消失 |

将 fake 管理器失败注入放入 `setup_tests.rs` 与 `service_manager` 单测。真实任务、SCM 和跨账户测试加入隔离的 Windows runner，结合 `single-binary dashboard cf-cli`。
