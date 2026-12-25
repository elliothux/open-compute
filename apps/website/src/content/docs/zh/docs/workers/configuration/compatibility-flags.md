---
title: "Compatibility flags"
---

项目在 `cloudflare.config.ts` 中使用 `worker.compatibilityDate` 与 `worker.compatibilityFlags`（在 `/client/v4` 上传协议层序列化为 `compatibility_date` 与 `compatibility_flags`）。open-compute 原样保留它们，由 pinned workerd binary 接受或拒绝完整的日期/flag 组合。

```ts
import { defineConfig } from "cf/config";

export default defineConfig({
  worker: {
    name: "hello-typescript",
    entrypoint: "src/index.ts",
    compatibilityDate: "2026-09-08",
    compatibilityFlags: [],
  },
});
```

在 `cloudflare.config.ts` 中使用 camelCase（`compatibilityDate`、`compatibilityFlags`），在 `/client/v4` 上传 metadata 协议层保留 snake_case（`compatibility_date`、`compatibility_flags`）。`GET /client/v4/open-compute/capabilities` 返回 exact binary reflection 得到的全部 enable/disable input、默认日期、implication 与 experimental 标记。catalog 只用于发现，部署仍执行 workerd validation。内部 system flags 仍属于 executable identity，不复制到项目配置。

正式 self-host runtime 以 workerd experimental process mode 运行，因此 catalog 标记为 experimental 的输入在 binary 接受时可部署。Cloudflare hosted Dynamic Workers 文档明确说明 experimental flags 不能在 production 启用；不要把本地 admission 解读为 hosted-production availability。

| 主题                                                  | Cloudflare                                                                                                     | open-compute                              |
| ----------------------------------------------------- | -------------------------------------------------------------------------------------------------------------- | ----------------------------------------- |
| flag 名称与语义                                       | [Cloudflare compatibility flags](https://developers.cloudflare.com/workers/configuration/compatibility-flags/) | 来自 workerd 的相同名称                   |
| `compatibilityFlags`（协议层：`compatibility_flags`） | 是                                                                                                             | 按不可变 Version 持久化和验证             |
| 未知、重复或冲突 flag                                 | upload 失败                                                                                                    | pinned workerd 拒绝 candidate             |
| 实际支持集合                                          | Dashboard / cf                                                                                                 | exact binary 内嵌的 compatibility catalog |
