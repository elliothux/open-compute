"""Python I203 applications Worker: AI/MCP, PG/MySQL+TLS, Cron, and Isolation."""

import json
import traceback
from urllib.parse import parse_qs, urlsplit

from workers import Response, WorkerEntrypoint

import ai_mcp_cases
import db_tls_cases


def json_reply(value, status=200):
    return Response(
        json.dumps(value),
        status=status,
        headers={"content-type": "application/json"},
    )


class Default(WorkerEntrypoint):
    async def pyEcho(self, payload):
        return {
            "language": "python",
            "revision": str(self.env.REVISION),
            "echo": payload,
        }

    async def scheduled(self, controller):
        prev = await self.env.KV.get("cron:count")
        count = (int(prev) if prev else 0) + 1
        await self.env.KV.put("cron:count", str(count))
        await self.env.KV.put("cron:last_expr", str(controller.cron))
        await self.env.DB.prepare(
            "CREATE TABLE IF NOT EXISTS cron_runs (seq INTEGER PRIMARY KEY, expr TEXT NOT NULL, scheduled_time INTEGER NOT NULL)"
        ).run()
        await self.env.DB.prepare(
            "INSERT OR REPLACE INTO cron_runs (seq, expr, scheduled_time) VALUES (?1, ?2, ?3)"
        ).bind(count, str(controller.cron), int(controller.scheduledTime)).run()

    async def fetch(self, request):
        url = urlsplit(request.url)
        query = parse_qs(url.query)

        if url.path == "/health":
            return json_reply(
                {
                    "ok": True,
                    "language": "python",
                    "revision": str(self.env.REVISION),
                }
            )

        if url.path == "/ai":
            base = query["base"][0]
            case = query.get("case", ["chat"])[0]
            try:
                return json_reply(await ai_mcp_cases.run_ai_sdk_case(base, case))
            except Exception as exc:
                return json_reply({"pyError": repr(exc), "trace": traceback.format_exc()}, status=418)

        if url.path == "/mcp":
            base = query["base"][0]
            case = query.get("case", ["full"])[0]
            try:
                return json_reply(await ai_mcp_cases.run_mcp_case(base, case))
            except Exception as exc:
                return json_reply({"pyError": repr(exc), "trace": traceback.format_exc()}, status=418)

        if url.path == "/db":
            payload = json.loads(await request.text())
            try:
                return json_reply(await db_tls_cases.run_db_case(payload))
            except Exception as exc:
                return json_reply({"pyError": repr(exc), "trace": traceback.format_exc()}, status=418)

        if url.path == "/cron/status":
            count = await self.env.KV.get("cron:count")
            last_expr = await self.env.KV.get("cron:last_expr")
            rows = []
            try:
                res = await self.env.DB.prepare(
                    "SELECT seq, expr, scheduled_time FROM cron_runs ORDER BY seq"
                ).all()
                rows = [
                    {
                        "seq": r.seq,
                        "expr": r.expr,
                        "scheduledTime": r.scheduled_time,
                    }
                    for r in res.results
                ]
            except Exception:
                rows = []
            return json_reply(
                {
                    "count": int(count) if count else 0,
                    "lastExpr": last_expr,
                    "rows": rows,
                }
            )

        if url.path == "/isolation/check":
            missing_secret = getattr(self.env, "NEIGHBOR_SECRET", None)
            missing_kv = getattr(self.env, "NEIGHBOR_KV", None)
            own_kv = await self.env.KV.get("tenant-marker")
            return json_reply(
                {
                    "missingSecretIsNone": missing_secret is None,
                    "missingKvIsNone": missing_kv is None,
                    "ownKv": own_kv,
                }
            )

        if url.path == "/isolation/write":
            val = query.get("value", ["alpha"])[0]
            await self.env.KV.put("tenant-marker", val)
            return json_reply({"written": val})

        if url.path == "/isolation/recurse":
            depth = int(query.get("depth", ["0"])[0])
            try:
                resp = await self.env.SELF_PEER.fetch(
                    f"https://self.invalid/isolation/recurse?depth={depth + 1}"
                )
                return json_reply(
                    {
                        "depth": depth,
                        "childStatus": resp.status,
                        "childBody": await resp.text(),
                    }
                )
            except Exception as exc:
                return json_reply(
                    {
                        "depth": depth,
                        "delegationRejected": True,
                        "error": str(exc),
                    }
                )

        if url.path == "/isolation/crash":
            raise RuntimeError("intentional-python-neighbor-crash")

        return Response("not found", status=404)
