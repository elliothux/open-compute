# Python I203 applications fixture

Python 3.14 Worker application exercising official bindings and unmodified `workers-runtime-sdk==1.9.7`, `httpx==0.28.1`, and `Django==6.1.1`:

- Upper-layer OpenAI-compatible AI SDK client (JSON + streaming SSE, cancellation, subrequest budget) and Streamable HTTP MCP client (`initialize`, `tools/list`, `tools/call` SSE, cancellation, session `DELETE` cleanup) against a controlled loopback server (no paid credentials)
- PostgreSQL v3.0 (STARTTLS + Extended Query) and MySQL v10 (`CLIENT_SSL` + Prepared Statements) wire-protocol clients over `cloudflare:sockets` + Python `ssl.SSLContext` verifying valid CA + hostname, wrong hostname rejection, untrusted cert rejection, parameterized queries, transaction commit/rollback, connection refused, timeout, async cancellation, and clean socket release
- `django-cf`-style Django 6.1 ASGI views backed by official D1, SQLite Durable Object (`DjangoSessionObject`), and R2 bindings
- Real Cron scheduler handler (`scheduled()`) persisting runs to KV and D1 across daemon restarts
- Permission, binding isolation, delegation recursion cap, and neighbor fault isolation checks
