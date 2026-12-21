# P27 Portable 独立运行模式

[P26 Windows 原生支持](p26-windows-native-support.md) 完成后，让同一个正式 `ocd` 二进制在 Linux、macOS 和 Windows 上独立运行一个前台实例。只需程序、普通用户权限和一个私有目录。无需安装、`setup`、全局 daemon 或服务注册。需求见 [#220](https://github.com/elliothux/open-compute/issues/220)。

## 1. 启动和停止

```sh
ocd portable --data-dir /absolute/path/to/compute
ocd portable --data-dir /absolute/path/to/compute --listen 127.0.0.1:8788 --lifetime-stdin
```

第二条命令适合将 `ocd` 作为 sidecar 随父进程运行。Windows 示例为 `ocd.exe portable --data-dir 'D:\App Data\compute'`。

| 参数               | 合同                                                                                                                                |
| ------------------ | ----------------------------------------------------------------------------------------------------------------------------------- |
| `--data-dir`       | 必填，绝对路径，指整个私有根。首次排他创建，已有空目录可以初始化，后续重开。每个根只允许一个进程持锁                                |
| `--listen`         | 默认 `127.0.0.1:0`。只接受 `127.0.0.1` 或 `[::1]` 加端口。0 由内核分配，指定端口占用直接失败。拒绝域名、通配和非回环地址            |
| `--lifetime-stdin` | 可选。启动者独占管道写端，关闭写端或启动者退出产生 EOF 时优雅停机。无需发送数据。启用时拒绝终端和普通文件，写端不得被其他子进程继承 |
| 默认生命周期       | 不读取 stdin。即使 stdin 指向空设备也可常驻前台。SIGTERM、Ctrl+C 或 Windows 控制事件触发停机。需要跟随父进程退出时显式启用管道      |

`portable` 是唯一入口，不提供别名。拒绝 `--system`、`--instance` 和 `--config`。`ocd run`、`setup`、`instance setup`、`start/stop` 的受管行为不变。Portable 不检查更新，不接入 systemd、launchd、SCM 或计划任务。可与受管 daemon 和任意其他独立根并行运行。

## 2. 服务发现和认证

默认一个回环监听复用产品路由与部署 API。实例首次可部署时向 stdout 写一行 UTF-8 JSON 并 flush。示例中的端口与 ID 均为运行时值。

```json
{
  "v": 1,
  "event": "ready",
  "instanceId": "01934eab02817b35a55213213d5c6e47",
  "apiBaseUrl": "http://127.0.0.1:51324/client/v4",
  "origin": "http://127.0.0.1:51324"
}
```

- **输出。** stdout 只发一次 ready，最多 4 KiB。诊断走 stderr。启动失败没有 ready，返回非零退出码和可区分的错误。`origin` 表示实际入口，Worker URL 沿用[本机域名规则](references/host-authority.md)，使用本次端口。调用方可用现有 HTTP API、SDK 或配置了该地址和凭据的 cf。
- **凭据交接。** 将 `setup/filesystem.rs` 中的 `generate_distinct_tokens` 提取为共享函数，每次启动生成三种独立令牌。启动者收到 ready 后读取 `<root>/run/keys/deployer.token`，无需额外握手。仅部署端持有它，普通 Worker 请求不携带管理凭据。admin 和 read-only 分开保管。密钥内容不进入 argv、GET、ready、日志或错误。数据加密主密钥与运行期令牌分离。
- **文件保护。** 目录和文件创建时即限定当前运行账户访问，Unix 目录 0700、凭据 0600，Windows 用受保护 DACL。令牌在 ready 前发布，停止后删除。异常退出后，持锁的新进程先验证旧文件归属再轮换，旧凭据立即失效。跨根或未认证部署请求一律拒绝。
- **API 授权。** 复用 [HttpState](../crates/service/src/http/state.rs) 和 [SharedRoutes](../crates/service/src/http/shared.rs)。保留 accounts、memberships、capabilities 和实例授权。把单实例账户发现与受管生命周期命令分开。禁止通过 Portable 增删其他实例或控制全局服务。

## 3. 私有根和恢复

```text
<root>/
  portable.json                     格式版本、初始化阶段、持久实例 ID
  ocd.lock                          从启动到停机完成的根锁
  compute.toml                      实例配置，路径相对本文件
  data/                             control.sqlite、keys/master.key、objects 等
  extensions/                       显式声明的扩展包和本机 Provider
  cache/                            内嵌 runtime 和其他可重建缓存
  run/                              临时凭据、端点和租约
  tmp/                              暂存和工具工作区
```

不需要 `ocd.toml` 或实例登记表。`portable.json` 用来区分可续建的首次启动与已有实例损坏，按同卷写入、刷新和原子替换发布。版本独立于程序版本。主密钥、数据库、对象和部署在重启后保持，进程身份、端口和临时凭据每次重建。

1. 复用 [P26-1](p26-1-config-storage.md) 的路径、权限与文件锁。先检查根身份和已有内容，拒绝受管根、未知非空目录、其他账户目录和越界链接。锁后复查。第二次启动同一根必须在清理文件或轮换 token 前失败。先实际绑定并持有监听器，成功才初始化存储。
2. 空根或仅留空锁文件时，先发布 `initializing` 标记。抽取 [setup/instance.rs](../crates/service/src/setup/instance.rs) 的配置生成和存储初始化逻辑。直接设置根内相对路径、本地对象存储、独立主密钥和 `run/keys/` 下的认证引用。数据目录固定为 `data/`，监听和认证来源由进程决定，实例配置不得覆盖。跳过受管目录布局校验，改用更严格的私有根内校验。禁止引用全局凭据或自动加载当前目录配置。
3. 配置排他发布，复用 `PlatformStorage::bootstrap_with_hardening`。从 SQLite 读取持久 ID，原子发布 `initialized` 后才启动 workerd。中断后只补齐能证明尚未执行的步骤。已有身份不得重新分配。发现不兼容版本、缺失必要文件、主密钥不符或对象归属不一致时退出，禁止清空或重新初始化。
4. 每次重开校验配置、身份及所有路径。只在根内回收可证明归属的暂存和租约。禁止额外公开监听、Gateway 和 external ingress。回环限制针对 Portable 入站，Worker 出站沿用现有策略。可选产品保留各自的外部依赖，不能暗中启动全局服务。
5. 扩展放进私有根的 `extensions/`，停机时在 `compute.toml` 按 [P26-3](p26-3-host-extension.md) 显式声明。复用现有修订、绑定与流协议。上传的 Worker 不能自行安装原生程序。

## 4. 实现顺序

| 入口                                                                                                       | 改造要求                                                                                                                                                                                                                                                  |
| ---------------------------------------------------------------------------------------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `cli/model.rs`、[cli.rs](../crates/service/src/cli.rs)                                                     | 新增 `Command::Portable`，在 `execute` 内先校验并分派到 `run/portable.rs`。必须早于 `operator_deps_required`、`OperatorDeps::production` 和 `default_cache_path`。错误路径也不能读取用户或系统登记表、收据和更新缓存                                      |
| [run.rs](../crates/service/src/run.rs)                                                                     | 抽出单实例前台路径。显式区分受管上下文和 Portable 上下文，后者持有根、锁、已绑定监听器、取消信号和唯一实例。不要构造虚假的两个全局根或依赖 test-support。复用 `materialize_embedded_runtime(root/cache)`、路由、监督器和产品装配                          |
| [startup.rs](../crates/service/src/run/startup.rs)、[execution.rs](../crates/service/src/run/execution.rs) | 显式传入运行目录，去除 Portable 对 `ServiceScope` 和实例管理通道的依赖。不能走 `runtime_dir_for(..., None)`，它会重新查询全局 registry。Windows 管道命名按根和启动代次隔离。Unix 提前检查最长 socket 路径字节数，超限提示使用短根，不能回退到系统临时目录 |
| 子进程                                                                                                     | 按 P26 的执行身份与进程树规则启动，工作目录、HOME、XDG、临时目录和缓存指向私有根。父进程存活管道只由 ocd 读取，不传给 workerd、Provider 或其他子进程                                                                                                      |
| 退出策略                                                                                                   | 把唯一实例失败即退出做成生产策略。保留 workerd 原重试预算，恢复期间不重复发送 ready。实例永久失败时非零退出，禁止继续空转。受管多实例行为不变                                                                                                             |

**就绪。** 由同一监听器的 `local_addr()` 生成 API 和 Worker origin。等待当前代次已注册路由、health 为 Ready 且 workerd 可服务。按 [probe_target](../crates/service/src/target_http.rs) 用 deployer 请求 `GET /client/v4/accounts/<instanceId>` 和 `GET /client/v4/open-compute/capabilities`，检查账户与响应内容。探测禁用代理，启动总预算建议 60 秒。`shared_ready` 在路由表为空时也会返回 200，单独轮询它会误报。

**停机。** 从启动开始并发监视取消，写 ready 前复核代次和取消状态。[P26-7](p26-7-native-ipc.md) 的可取消 I/O 要覆盖初始化和排空阶段，避免 [Tokio stdin](https://docs.rs/tokio/latest/tokio/io/fn.stdin.html) 阻塞关停。所有退出原因归入同一流程，先停止接收，限时排空，回收子树，关闭存储，清理临时凭据，最后释放根锁。

## 5. 验收

将真实发行文件用例加入 `single-binary` 和 `daemon`，同步 Gate 登记。另跑 `runtime isolation cf-cli services-product d1 kv r2 crash-recovery`。三个系统分别验收。

1. 无安装、无全局服务、无管理员权限、无外网均可启动。文件访问追踪确认未读取或修改全局状态。默认模式关闭 stdin 后仍能部署。
2. 受管 daemon 和独立根 A、B 并发运行。端口、凭据和资源隔离。同根重复启动失败，其他进程仍可用。
3. 收到 ready 立即创建资源并部署 v1，实际调用 D1、KV、R2 和扩展，再发布 v2。重开后 ID、部署和数据不变，旧 token 失效。
4. 注入端口占用、非回环地址、越界配置、初始化中断、错误主密钥与未来格式。无误报 ready、无已提交数据丢失、无凭据泄露。
5. 分别测试正常停机、存活管道 EOF、强杀启动者、长连接占用、workerd 恢复耗尽。确认有界退出，无残留子孙，原根可立即重开。
