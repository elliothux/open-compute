# P26-1 配置、目录与持久化

[P26](p26-windows-native-support.md) 在 Windows 上保留两级 TOML、每个作用域一个 daemon、显式实例登记和相同的存储格式。先实现路径、权限、锁和配置读写，交付给 [进程监管](p26-2-process-ipc.md) 和 [服务安装](p26-4-system-services.md) 使用。

## 1. 入口与路径归属

在 `crates/host` 提供返回已验证路径或已打开文件的具体函数。`core` 保持纯解析，文件系统与身份查询在 `service`、`storage` 的边界执行。Windows 路径从系统 Known Folder 和用户令牌取得，避免用服务进程的当前目录或登录者的环境变量推断系统路径。

| 输入                     | 解析基准与改动位置                                                                                                                                                                                                                                                          |
| ------------------------ | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `--system`               | [InstanceRegistry::production](../crates/service/src/instance_registry.rs) 按作用域给出根目录。用户用 `LocalAppData\OpenCompute`，系统用 `ProgramData\OpenCompute`。`SetupRoots::production` 两条分支都用 `root_for`，删除 Windows 对 `SYSTEM_REGISTRY_ROOT` 的依赖         |
| `--config`、`--data-dir` | CLI 捕获一次启动目录。`config_load.rs`、`setup/instance.rs`、`instance_ops/scoped.rs` 在客户端转绝对路径后再发控制请求。两进程 cwd 不同仍指向同一文件                                                                                                                       |
| `ocd.toml`               | [manifest.rs](../crates/service/src/instance_registry/manifest.rs) 相对作用域根解析 `server.admin_auth.file`、`gateway.caddy[].caddy_file`、`instances[].config`。保留 `artifacts`、`metrics`、`external_ingress` 和域名、端口冲突检查                                      |
| `compute.toml`           | [load_platform_config_from](../crates/service/src/config_load.rs) 以已打开配置文件的父目录调用 [PlatformConfig::from_toml_str_at](../crates/core/src/config.rs)。数据、显式主密钥文件、两种令牌、S3 凭据、AI 文件、CDP 授权文件、私有 HTTP 凭据、扩展目录按字段规则解析一次 |
| 特殊字段                 | managed 浏览器的 `backend.executable` 仍要求绝对路径。`broker_socket` 进入 [Broker 端点解析](p26-5-integrations.md)，不走磁盘路径函数。扩展内部路径仅相对扩展目录，见 [P26-3](p26-3-host-extension.md)                                                                      |
| 运行时                   | `run/<InstanceId>/` 保留状态文件，`run` 内不存管道凭据。`targets.toml` 与安装收据复用同一作用域解析。区分从环境读取的密钥引用和路径，路径不展开 `~`、`%VAR%` 或 `$VAR`                                                                                                      |

## 2. 让 setup、config init 和重新读取一致

下面是用户作用域首次安装的关键字段。系统作用域使用相同的相对布局。测试用两个独立根目录，若两套 daemon 同时启动，第二套显式改用空闲监听端口。

```toml
# <OCD_DIR>/ocd.toml
[server]
public_bind = "127.0.0.1:8787"
admin_auth = { file = "keys/admin.token" }

[[instances]]
config = "instances/default/compute.toml"
autostart = true
```

```toml
# <OCD_DIR>/instances/default/compute.toml
[auth]
deployer_auth = { file = "data/keys/deployer.token" }
read_only_auth = { file = "data/keys/read-only.token" }

[data]
path = "data"
master_key_file = "data/keys/master.key"

[storage]
backend = "local"

[runtime]
startup_timeout_ms = 20000
shutdown_grace_ms = 10000
```

1. 检查 [默认模板](../share/default-config.toml)、`config.rs` 的 `DEFAULT_DATA_DIR`、`default_master_key_file`、`DataConfig::default` 和 `object_storage.rs`。`setup/filesystem.rs::prepare_staging`、`setup/instance.rs` 与 `resources.rs::write_config` 当前先调用 `PlatformConfig::from_toml_str(DEFAULT_CONFIG)`。这会提前校验 `/var/lib/...`。把内嵌模板先反序列化为内部草稿，填入本机数据目录、密钥和认证引用后，再走统一归一化和校验。外部输入仍须完整校验。用 TOML 值构造或序列化，避免拼接带反斜杠、引号的 TOML。保留 Unix 默认值。
2. Windows 省略 `data.master_key_file` 时，先识别字段缺省，再从已解析的 `data.path` 派生 `keys/master.key`。显式给出相对文件仍以配置目录为基准。缺省与空字符串要区分，空值报错。保留无文件 I/O 的 `from_toml_str` 对绝对输入的检查。
3. 在 `setup/filesystem.rs`、`setup/instance.rs` 和 `cli.rs` 的 `ConfigCommand::Init` 路径共用生成逻辑。setup 将实例路径字段生成为最终绝对路径，避免 `load_platform_config_from(&staging_config, startup_cwd)` 把相对路径解析到 staging。`config init` 只写 stdout，保留环境变量认证引用，不创建密钥。外置数据盘示例为 `path = 'D:\OC Data\生产'`，生成器同步设置密钥及 token 的真实位置。Local 对象根由 `set_local_object_root` 唯一派生为 `<data>/objects`，S3 保留原 bucket 与 prefix。
4. `ocd.toml` 的登记项只持久化 `config` 与 `autostart`。运行时从 SQLite 读取实例 ID，加载配置后派生名称、数据路径和对象归属。禁止写入临时端口、启动 ID、SID、token 内容和编译后的配置。两份 TOML 各自保持 256 KiB 上限、UTF-8 和未知字段拒绝。

## 3. 路径与权限的实现顺序

- **语法检查**　在 `resolve_host_path`、`lexical_absolute`、`normalize_real_path` 共用 Windows 组件规则。接受盘符绝对路径与允许的相对路径，拒绝 `C:foo`、无盘符的根相对路径、设备命名空间、备用数据流、保留设备名及尾点空格。内部系统 API 返回的长路径前缀由宿主层处理。网络卷沿用持久性分类，不把未知或远程卷标成本地可靠磁盘。
- **文件身份**　从已验证的卷根逐级打开现存分量，拒绝不允许的重解析点和 Junction，检查最终对象类型。不能先跟随链接做 canonicalize 再校验。对待创建路径先验证最近已有父目录，排他创建后重验。`config_load.rs` 的 `open_absolute_dir_nofollow`、`open_regular_nofollow` 和 Caddy 配置读取共用这一实现。使用卷和文件 ID 检查同一对象的不同拼写，保留实际大小写，不把用户逻辑键转小写。
- **目录关系**　`validate_unique_records` 与 `validate_instance_data_path` 同时检查别名、重复实例、相交的数据根。根内数据必须严格位于 `instances` 下，外置目录不能包含作用域根。`instance_registry/restore.rs`、`instance_purge.rs` 使用同一判定。
- **ACL**　创建文件时就限定访问。用户根由当前用户管理，系统根由管理员维护并赋予服务身份运行所需权限，程序目录只允许受信安装方更新。新文件、临时文件和替换后的文件分别验证。主密钥、token、备份与诊断遵循[威胁模型](security.md)，不把内容带入路径错误或诊断。

## 4. 存储操作与崩溃恢复

| 入口                                                                                             | 实现要求                                                                                                             | 可判定结果                                                                                                              |
| ------------------------------------------------------------------------------------------------ | -------------------------------------------------------------------------------------------------------------------- | ----------------------------------------------------------------------------------------------------------------------- |
| [storage/lock.rs](../crates/storage/src/lock.rs)、`run/daemon_lock.rs`                           | 按 [P26-8](p26-8-windows-host.md) 在诊断区外锁定同一字节。锁随句柄活到停机完成                                       | 第二进程立即拒绝，doctor 不改写元数据，持锁进程被终止后可重新获得，权限错误不报成占用                                   |
| `storage/fs.rs`、`runtime/fsutil.rs`、[local/fs_ops.rs](../crates/artifacts/src/local/fs_ops.rs) | 分开实现排他新建、不可覆盖发布、替换。临时文件与目标同卷，写完刷新、验证后发布。对共享冲突做有界重试，不先删除旧文件 | 两写者同时发布只有一个胜出。切换前后杀进程只能读到完整旧值或完整新值，不能以进程崩溃测试宣称已证明掉电持久性            |
| `storage/disk_admission.rs`、`kv`、`r2_staging.rs`、`artifacts/local/backend.rs`                 | 空间查询用服务账户实际可用字节。卷未知时保留诊断。SQLite WAL、对象字节、上传分片与临时区分别关闭和回收               | 软阈值降级，硬阈值拒写。释放空间后可恢复。大小写不同的逻辑键独立，Windows 文件名限制不改变 API                          |
| `platform_snapshot.rs`、`platform_restore.rs`、`restore_cleanup.rs`                              | 快照保留逻辑路径、内容摘要与身份，重建目标机目录和 ACL。数据库、WAL 与活动进程句柄按原恢复顺序关闭。已发布 SQL 不改  | Linux → Windows、Windows → Linux 及本机恢复后校验 KV、D1、R2、DO、Worker 版本和回滚。失败不覆盖可用数据，重启可继续清理 |

[workerd 的 Windows SQLite](../third_party/workerd/src/workerd/util/sqlite.c++) 走 `makeKjVfs()`。另测 DO 写入中强杀、重启恢复、旧代次退出前禁止新所有者、准备进程无磁盘绑定。宿主 SQLite 通过不能替代此项。

## 5. 本阶段交付

在 `crates/core/src/config_tests.rs`、`crates/service/src/setup_tests.rs`、`cli_tests.rs` 增加表驱动用例。测试既读上面两份文件，也读 setup 实际生成的文件。用两个 cwd、同名实例、中文空格路径、深路径、外盘和重解析点覆盖成功与拒绝分支。

| 注入                                                                                       | 必须观察到                                                                                                        |
| ------------------------------------------------------------------------------------------ | ----------------------------------------------------------------------------------------------------------------- |
| Windows 从默认模板执行 setup、instance setup 和 `config init --data-dir 'D:\OC Data\生产'` | 三条路径均无 Unix 默认目录。把 staging 发布到最终位置并移除临时目录，再读配置，路径与预期逐项一致                 |
| 从目录 B 加载目录 A 的配置，切换 cwd 后重新登记                                            | 解析路径与作用域不变。`ocd config check --config <文件> --json` 成功，静态解析不读取密钥内容                      |
| TOML 超限、非法 UTF-8、未知字段、空路径、同一目录别名                                      | 分别走现有 `ConfigPathInvalid`、`ConfigParseFailed`、`PathInvalid` 或注册错误。错误不回显输入正文，不产生半条注册 |
| 并发初始化、占用目标文件、切换中断、只读目录                                               | 原配置、已有密钥和其他实例不变。恢复只移除能证明属于本次操作的临时文件                                            |

按 [P26 运行约定](p26-windows-native-support.md)执行 `kv d1 r2 durable-objects snapshots crash-recovery`。另运行新增的配置、文件系统、安装单元测试，分别记录两种作用域结果。
