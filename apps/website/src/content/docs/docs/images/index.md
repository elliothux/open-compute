---
title: "Images"
---

Images is a bounded local raster-transform binding. Input is request-body bytes. Transforms run on the node running ocd. This is not hosted Cloudflare Images.

For example, you can use Images for:

- Resizing and converting request-body images
- Overlay and output jpeg / png / webp / avif
- Inspecting format with `info()`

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

Declare it under `worker.env` in `cloudflare.config.ts` using `bindings.images()` (serialized as the `images` binding on the `/client/v4` upload wire contract):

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

See [bindings](/docs/workers/configuration/bindings/). Use project-local cf for types and `ocd cf deploy` for a real target.

## Compatibility

| Topic            | Cloudflare               | open-compute                                                                        |
| ---------------- | ------------------------ | ----------------------------------------------------------------------------------- |
| Binding API      | Images binding chain     | Same chain: `input` → `transform` / `draw` → `output` → `response()`, plus `info()` |
| Product          | Hosted Cloudflare Images | Bounded local raster binding                                                        |
| Input            | Hosted image id or URL   | `ReadableStream` bytes                                                              |
| Upload / signing | Available                | Not provided                                                                        |
| URL transform    | Available                | Not provided                                                                        |
| Video            | Available                | Not provided                                                                        |
| AI upscale       | Available                | Not provided                                                                        |
| Binding          | `bindings.images()`      | `worker.env.IMAGES = bindings.images()` (wire: `type: "images"`)                    |

Next: [Develop with bindings](/docs/develop/) · [Compatibility and limits](/docs/reference/)
