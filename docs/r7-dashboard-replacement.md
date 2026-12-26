# R7 整体替换内嵌 Dashboard

**待实施。** [#214](https://github.com/elliothux/open-compute/issues/214) 用上游界面替换 [apps/dashboard](../apps/dashboard/) 的自研前端。一个变更交付完整的新应用，同时删除旧页面、路由、状态、请求层与构建入口。发行物只有一套 `/operator/` 静态资源，所有功能都从新入口访问。

## 1. 确定源码边界

以 [Cloudflare Local Explorer UI](https://github.com/cloudflare/workers-sdk/tree/f6b0459f8873115869248c14c3f6e3ddee627322/packages/local-explorer-ui) 为主上游。其 [package.json](https://github.com/cloudflare/workers-sdk/blob/f6b0459f8873115869248c14c3f6e3ddee627322/packages/local-explorer-ui/package.json) 标记为 private，构建依赖 monorepo。基于固定提交导入所需源码和许可文件，替换 workspace 构建依赖。将来源、上游路径、版本、许可及必须保留的差异放在前端目录随代码评审。

| 来源                                                                                                              | 负责的界面                                                           | 需要替换的假设                                                                    |
| ----------------------------------------------------------------------------------------------------------------- | -------------------------------------------------------------------- | --------------------------------------------------------------------------------- |
| Local Explorer UI                                                                                                 | KV、R2、D1、Durable Objects、Workflows、已有的观测与调度视图         | Miniflare 本地资源发现、`/cdn-cgi/explorer/api`、上游专用 OpenAPI 和开发服务器    |
| [FlareHub apps/web](https://github.com/DejavuMoe/FlareHub/tree/fbd660c4c54140a005fc4af353e40e133738061b/apps/web) | 实例选择、导航、命令面板、中英文、OpenAPI Explorer                   | 自有服务端、共享账户模型、凭据管理和非 Workers 产品路由。迁入前逐项核对依赖与许可 |
| OCD                                                                                                               | 同源会话、实例与能力适配、Worker 发布和回滚、Live Tail、特有产品操作 | 用新应用的路由、请求和组件处理差异。只保留后端契约与用户可见行为，移除旧前端实现  |

统一路由、主题、查询缓存和客户端生成流程。优先从上游直接更新页面，把本地差异集中在边界。每处必须修改上游源码的地方写明原因及何时可删除。禁止同时引入两套完整应用或在运行时拉取上游资源。

## 2. 切换前冻结功能清单

从[当前路由](../apps/dashboard/src/routes/)、[浏览器用例](../apps/dashboard/tests/e2e/)与[产品能力](../share/cloudflare-capabilities.json)逐项列出操作、目标页面、所需权限和 API。下表每行在新应用中都要有可验证的结果。缺少能力时明示具体限制，已有可用操作缺失则阻止切换。

| 功能                                          | 必须保留的结果                                                                                                                  |
| --------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------- |
| 登录、退出和平台状态                          | 一次性登录码只能交换一次，过期、退出或进程重启后旧会话失效。禁用 Dashboard 时不签发登录码。展示实例身份、健康状态和实际可用能力 |
| Workers 与入口                                | 新建、上传、版本详情、部署、回滚、绑定和路由。Visit 选择正确的本地、Gateway 或外部代理地址，保留非默认端口                      |
| KV、R2、D1                                    | 列表与分页、读写删除、TTL 与元数据、二进制对象传输、表结构及 SQL 结果。大对象不经通用 JSON 客户端整包转换                       |
| DO、Queues、Workflows                         | 按实际能力呈现对象状态、消息操作、运行历史与步骤。Miniflare 私有调试接口缺失时不得以模拟结果填充                                |
| 可观测性                                      | 日志查询和 Live Tail 流式接收、筛选、取消、有限重连与断线提示。切换实例后旧流停止                                               |
| Vectorize、AI Search、Containers、Browser Run | 保留已有资源流程。用当前操作清单生成可调用的 API 界面，标出 Broker 和其他依赖。按成员判断支持范围                               |

## 3. 一套实例与请求模型

1. **认证。** 复用 [operator session](../crates/service/src/operator_session.rs) 和 [Dashboard 鉴权](../crates/service/src/dashboard_auth.rs)。读取片段内登录码后立即清理地址，通过同源 POST 换取短期会话。保留 CSRF 校验与服务端注销。防止网络客户端跨站提交，防止日志、跳转地址及缓存记录凭据。
2. **实例。** 从当前会话获准访问的实例发现资源。将 account 映射到 `InstanceId`，查询键包含实例、资源身份与筛选条件。切换时中止未完成请求，关闭订阅，丢弃迟到结果。每个写操作展示目标实例，服务端重新检查权限。
3. **API。** 按 [OCD OpenAPI](../openapi/open-compute-sdk.json) 与实际管理路由生成客户端。集中适配响应结构、分页、时间、错误和文件下载。OpenAPI Explorer 只允许选定实例已支持的同源操作，隐藏敏感值，写操作显式确认。独立处理二进制、multipart 和实时流。
4. **分发。** 继续由 [build.rs](../crates/service/build.rs) 嵌入[静态文件](../crates/service/src/embedded_dashboard.rs)。验证子路径、刷新、深链接、字体、离线加载、缓存失效和丢失的资源返回值。新应用无需额外进程、全局 Node 环境或系统 Worker。

## 4. 只切换一次

- **准备**先锁定 [I202](implemented/i202-cf-python-and-docs.md) 的生成接口和工具链。给关键行为补黑盒用例，记录现有发布包体积与加载请求数。开发期间可在隔离的构建输出调试，正式程序始终只有一个入口。
- **替换**在同一个可合并变更里完成全部页面、导航和会话适配，更新构建、许可证、翻译和用户文档。删除旧组件、路由树、API 包装、依赖、无调用样式和只验证旧组件的用例。检查最终包没有旧资源、兼容开关或隐藏入口。
- **验收**运行前端 typecheck、单元测试、构建及浏览器测试，再以真实程序运行 `dashboard`、`single-binary` 和受影响的产品目标。两实例同名资源、会话过期、禁用界面、部署与回滚、外部代理、Live Tail 断开都要通过。检查无意外对外请求和包体增长来源。
- **交付**任一关键路径缺失就延后整个切换。发布后需要恢复时按 [R5](r5-upgrade-reliability.md) 评估原发行版和数据兼容性，禁止在新程序里保留旧 UI。后续 [P29](p29-deploy-builds-templates.md) 的部署向导和模板页只接入新应用。
