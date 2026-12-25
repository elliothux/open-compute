---
title: "Images"
---

Images 在运行 `ocd` 的主机上对请求体中的图像执行变换，并受尺寸与并发限制。这不是 Cloudflare 托管 Images：不提供图像库、上传签名或 URL 变换。

例如：

- 缩放请求体中的图像
- 叠加图像，输出 jpeg / png / webp / avif
- 使用 `info()` 读取格式信息

```ts
export default {
  async fetch(request: Request, env: Env): Promise<Response> {
    if (!request.body) return new Response("empty", { status: 400 });
    const out = await env.IMAGES.input(request.body)
      .transform({ width: 200, fit: "scale-down" })
      .output({ format: "image/webp" });
    return out.response();
  },
} satisfies ExportedHandler<{ IMAGES: ImagesBinding }>;
```

在 `cloudflare.config.ts` 的 `worker.env` 中使用 `bindings.images()` 声明（在 `/client/v4` 上传协议层序列化为 `images` binding）：

```ts
import { bindings, defineConfig } from "cf/config";

export default defineConfig({
  worker: {
    name: "img-app",
    entrypoint: "src/index.ts",
    compatibilityDate: "2026-09-08",
    env: {
      IMAGES: bindings.images(),
    },
  },
});
```

语法见[绑定](/zh/docs/workers/configuration/bindings/)。类型生成使用项目内 cf，真实 target 部署使用 `ocd cf deploy`。

## 兼容性

| 主题        | Cloudflare             | open-compute                                                                  |
| ----------- | ---------------------- | ----------------------------------------------------------------------------- |
| Binding API | Images 调用链          | 相同：`input` → `transform` / `draw` → `output` → `response()`，以及 `info()` |
| 产品形态    | 托管 Cloudflare Images | 对本机请求体中的图像做变换                                                    |
| 输入        | 托管图像 ID 或 URL     | `ReadableStream` 字节                                                         |
| 上传 / 签名 | 提供                   | 不提供                                                                        |
| URL 变换    | 提供                   | 不提供                                                                        |
| 视频        | 提供                   | 不提供                                                                        |
| AI 放大     | 提供                   | 不提供                                                                        |
| 配置        | `bindings.images()`    | `worker.env.IMAGES = bindings.images()`（协议层：`type: "images"`）           |

下一步：[使用 bindings 开发](/zh/docs/develop/) · [兼容性与限制](/zh/docs/reference/)
