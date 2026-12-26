export default {
  name: "d1-tasks",
  main: "src/index.js",
  compatibility_date: "2026-01-01",
  d1_databases: [
    {
      binding: "DB",
      database_name: "d1-tasks-db",
      migrations_dir: "migrations",
    },
  ],
};
