---
title: "限制"
---

operator 可配置的产品容量上限来自**运行中的**二进制：`ocd capabilities --json` 的 `limits`。该字段是配置中冻结的产品数值上限，**不含密钥**。Worker Standard request/isolate 限制在下文单独固定。

```sh
ocd --config /var/lib/open-compute/instances/default/compute.toml capabilities --json
```

省略 `--config` 或 `--instance` 时，`ocd capabilities --json` 选择当前作用域中唯一已登记的实例；在未登记任何实例的干净作用域中会返回 `INSTANCE_NOT_FOUND`，不会无条件回退到内嵌默认配置。

## Worker Standard 资源限制

正式固定的 open-compute `workerd` fork 原生执行以下 request/isolate 限制：

| 限制                              |                       Standard 数值 |
| --------------------------------- | ----------------------------------: |
| 每次 invocation CPU               | 默认 30,000 ms；可配置至 300,000 ms |
| 每次 invocation subrequests       |    默认 10,000；可配置至 10,000,000 |
| isolate 内存                      |                             128 MiB |
| startup CPU                       |                            1,000 ms |
| 等待响应头的 outbound connections |                每次 invocation 6 个 |

在 `cloudflare.config.ts` 中使用 camelCase 设置可配置维度（`worker.limits.cpuMs` 与 `worker.limits.subrequests`）：

```ts
// 位于 cloudflare.config.ts 的 defineConfig({ worker: { ... } }) 内
limits: {
  cpuMs: 60000,
  subrequests: 20000,
}
```

在 `/client/v4` 上传 metadata 与 Script Settings 协议层，cf 会将其序列化为 snake_case（`limits.cpu_ms` 与 `limits.subrequests`）：

```json
{
  "limits": {
    "cpu_ms": 60000,
    "subrequests": 20000
  }
}
```

省略维度使用 Standard 默认值。`/client/v4` 协议层拒绝未知字段、camelCase、零、负数、小数和超上限值。Script Settings `GET` 返回 effective limits；multipart `PATCH` 创建新的 immutable Version，并可单独更新任一维度。

CPU/内存终止使用 Cloudflare `1102`，未捕获的 subrequest 超限异常使用 `1101`，startup-limit 上传验证使用 `10021`。剩余 hosted-only 差异见 [Workers platform limits](https://developers.cloudflare.com/workers/platform/limits/)和[行为差异](/zh/docs/platform/deviations/)。

## 缓存容量

默认每个缓存对象 16 MiB、每个 Worker 1 GiB 逻辑 body 字节，不是 Cloudflare 更大的产品配额。运行中的精确值仍以当前 `capabilities.limits` 为准。
