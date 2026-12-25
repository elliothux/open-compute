---
title: "管理 SDK"
---

`@open-compute/sdk` 是 open-compute 管理 API 的 capability-scoped TypeScript SDK。它只暴露 `ocd` 已对照固定的官方 Cloudflare OpenAPI 快照取得资格的操作，open-compute 专有操作位于 `client.openCompute`。所有标准方法都委托给固定版本的官方 [`cloudflare`](https://www.npmjs.com/package/cloudflare) SDK 实现，认证、重试、分页、multipart 上传与错误解析与官方 client 完全一致。

## 安装

```sh
npm install @open-compute/sdk
```

SDK 的 `X.Y.Z` 与同版本的 `ocd` release 配对使用。

## 用法

```ts
import { createOpenComputeClient } from "@open-compute/sdk";

const client = createOpenComputeClient({
  apiToken: process.env.OPEN_COMPUTE_API_TOKEN!,
  baseURL: "https://control.example/client/v4",
});

await client.workers.scripts.versions.list("app", { account_id });
await client.d1.database.list({ account_id });
await client.containers.applications.list({ account_id });
await client.openCompute.system.status();
```

## Client 规则

- `apiToken` 与 `baseURL` 必填；client 不读取环境变量中的隐式凭据。
- `baseURL` 必须是 canonical path 以 `/client/v4` 结尾的绝对 URL；HTTP 仅允许回环测试地址（如 `http://127.0.0.1:8787/client/v4`）。请指向 daemon 的控制面监听端口（`[server].public_bind` / `[server].admin_bind`，或将 `/client/v4` 转发到该控制端口的 HTTPS 反向代理），不要指向托管 [Gateway](/zh/docs/gateway/) 的 Worker/R2 公网域名或纯租户的 `[external_ingress]` [外部反向代理](/zh/docs/gateway/external-proxy/)端口。
- `defaultHeaders` 不能覆盖 `Authorization` 或平台内部 header。
- 构造不联网，也绝不向 `api.cloudflare.com` 发送请求。

## Surface 清单

暴露面由 `openapi/open-compute-sdk.json` 基于 `cloudflare@7.5.0`（OpenAPI revision `6ec8f104045b1c32c5f2e58975fb32f274d403a6`）生成，并记录在 `packages/sdk/surface.json`（随每个 release 镜像到 `release.json`）：共 159 个官方委托操作、18 个 observed-standard Artifacts 操作（`client.artifacts`）、46 个 vendor 操作（`client.openCompute`）和 5 个排除项。要点：

- Workers：scripts、versions、deployments、secrets、schedules、settings、script settings、tails、assets upload、subdomain。
- Worker Script/Version upload 使用一个 JSON `metadata` part 加具名 module part，并包含有类型的 Service `props`、Artifacts binding 与多步 Durable Object migration。历史 Version 删除使用官方 Beta 路径。
- KV、D1（含 time travel）、R2 objects、Queues（含 metrics 与 message push/bulk push）、Workflows、Vectorize、AI Search（含 instance `move`）、Containers（见下文 10 项操作）、Artifacts、memberships、user、accounts。
- `client.openCompute` 下的 vendor 操作：capabilities、system status、scheduler pause/resume/repair、cache garbage collection、image capacity、upgrade check、worker endpoints 与 public origin、durable object inventory、KV/D1/R2/Queues 运维接口。

`ocd` 已实现但 `cloudflare@7.5.0` 未提供方法的操作（共 5 项：`PUT /r2/buckets/{bucket_name}`、AI Search `purge_cache` 及下文 3 个 Container 路由）记录在 `packages/sdk/surface.json` 的排除项中。受支持操作的偏差与阻塞的运行时成员（例如 Cache 软失效、Durable Object 重试/超时选项、Dynamic Worker 实验控制）见[行为差异](/zh/docs/platform/deviations/)。

## 错误

失败抛出官方 SDK 错误类（`APIError` 及其子类），已从 package re-export。

Browser Run 的公开路由（`/browser-run` 与 `/browser-rendering`）与固定 browser 客户端不代表管理 facade 已生成对应方法。当前 facade 不提供 Browser management 方法；由 operator 提供的 backend 配置、公开路由子集和限制见 [Browser Run](/zh/docs/browser-run/)。

## Container management boundary

`cloudflare@7.5.0` 委托暴露了已实现的 13 个 Container 管理路由中的 **10** 个：

- `client.containers.applications.{list,create,get,edit,delete}`
- `client.containers.applications.instances.{list,get}`
- `client.containers.applications.rollouts.create`
- `client.containers.images.prepare`
- `client.containers.registries.credentials.generate`

其余 **3** 个已实现的 Container 路由（`GET /accounts/{account_id}/containers/me`、`GET .../rollouts` 与 `GET .../rollouts/{rollout_id}`）在 `cloudflare@7.5.0` 中无对应方法，记录在 `packages/sdk/surface.json` 的排除项中。SDK 管理方法、65 项 tenant 运行时 API（`@cloudflare/workers-types@5.20261201.1`）与独立运维的 Linux Broker / rootful Docker Engine 资格检查三者互相独立；详见 [Containers](/zh/docs/containers/)。
