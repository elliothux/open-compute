import { bindings, defineConfig } from "cf/config";

export default defineConfig({
  worker: {
    name: "python-i203-apps",
    entrypoint: "./src/main.py",
    compatibilityDate: "2026-09-08",
    compatibilityFlags: [
      "python_workers",
      "enable_python_external_sdk",
      "python_dedicated_snapshot",
    ],
    env: {
      REVISION: bindings.text("v1"),
      KV: bindings.kv({ id: "11111111111111111111111111111111" }),
      DB: bindings.d1({
        id: "019c0000-0000-7000-8000-000000000012",
        name: "python-i203-db",
      }),
      BUCKET: bindings.r2({ name: "python-i203-bucket" }),
      DJANGO_DO: bindings.durableObject({ className: "DjangoSessionObject" }),
    },
  },
});
