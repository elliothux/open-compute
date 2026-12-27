import { bindings, defineConfig } from "cf/config";

export default defineConfig({
  worker: {
    name: "rust-worker-fixture",
    entrypoint: "./build/index.js",
    compatibilityDate: "2026-09-08",
    env: {
      REVISION: bindings.text("v1"),
      KV: bindings.kv({ id: "11111111111111111111111111111111" }),
      DB: bindings.d1({
        id: "019c0000-0000-7000-8000-000000000011",
        name: "rust-worker-db",
      }),
      BUCKET: bindings.r2({ name: "rust-worker-bucket" }),
    },
  },
});
