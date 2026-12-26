export default {
  name: "kv-counter",
  main: "src/index.js",
  compatibility_date: "2026-01-01",
  kv_namespaces: [
    {
      binding: "COUNTER_KV",
      title: "kv-counter-store",
    },
  ],
  vars: {
    APP_TITLE: "KV Counter",
  },
};
