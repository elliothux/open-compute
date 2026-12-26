"""Upper-layer Python AI SDK (OpenAI-compatible SSE) and HTTP MCP client cases."""

import asyncio
import json
import httpx


async def run_ai_sdk_case(base_url: str, case: str) -> dict:
    """Exercise OpenAI-compatible chat completions over httpx without paid credentials."""
    headers = {
        "authorization": "Bearer controlled-loopback-test-key",
        "content-type": "application/json",
    }
    if case == "stream":
        tokens = []
        done_seen = False
        async with httpx.AsyncClient(base_url=base_url, timeout=5.0) as client:
            async with client.stream(
                "POST",
                "/v1/chat/completions",
                headers=headers,
                json={
                    "model": "controlled-mock-1",
                    "stream": True,
                    "messages": [{"role": "user", "content": "ping µ☁"}],
                },
            ) as response:
                status = response.status_code
                async for line in response.aiter_lines():
                    if not line or not line.startswith("data: "):
                        continue
                    data = line[6:]
                    if data == "[DONE]":
                        done_seen = True
                        break
                    chunk = json.loads(data)
                    delta = chunk["choices"][0]["delta"].get("content")
                    if delta:
                        tokens.append(delta)
        return {
            "status": status,
            "tokens": tokens,
            "text": "".join(tokens),
            "done": done_seen,
        }

    if case == "cancel":
        async with httpx.AsyncClient(base_url=base_url, timeout=5.0) as client:
            async def slow_stream():
                async with client.stream(
                    "POST",
                    "/v1/chat/completions",
                    headers=headers,
                    json={"model": "controlled-mock-1", "stream": True, "slow": True},
                ) as response:
                    async for line in response.aiter_lines():
                        if line.startswith("data: "):
                            await asyncio.sleep(5.0)

            task = asyncio.create_task(slow_stream())
            async with httpx.AsyncClient(base_url=base_url, timeout=3.0) as observer:
                await observer.get("/pending")
            task.cancel()
            cancelled = False
            try:
                await task
            except asyncio.CancelledError:
                cancelled = True
            return {"cancelled": cancelled}

    if case == "budget":
        completed = 0
        limited = False
        error_type = None
        async with httpx.AsyncClient(base_url=base_url, timeout=5.0) as client:
            for idx in range(5):
                try:
                    resp = await client.post(
                        "/v1/chat/completions",
                        headers=headers,
                        json={"model": "controlled-mock-1", "stream": False, "seq": idx},
                    )
                    assert resp.status_code == 200
                    completed += 1
                except Exception as exc:
                    limited = "Too many subrequests" in str(exc)
                    error_type = type(exc).__name__
                    break
        return {
            "completed": completed,
            "limited": limited,
            "errorType": error_type,
        }

    async with httpx.AsyncClient(base_url=base_url, timeout=5.0) as client:
        resp = await client.post(
            "/v1/chat/completions",
            headers=headers,
            json={
                "model": "controlled-mock-1",
                "stream": False,
                "messages": [{"role": "user", "content": "hello"}],
            },
        )
        return {"status": resp.status_code, "body": resp.json()}


async def run_mcp_case(base_url: str, case: str) -> dict:
    """Exercise Streamable HTTP MCP (JSON-RPC 2.0 + SSE + session cleanup)."""
    async with httpx.AsyncClient(base_url=base_url, timeout=5.0) as client:
        init_resp = await client.post(
            "/mcp",
            headers={
                "accept": "application/json, text/event-stream",
                "content-type": "application/json",
            },
            json={
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": {
                    "protocolVersion": "2025-03-26",
                    "clientInfo": {"name": "open-compute-python-test", "version": "1.0.0"},
                    "capabilities": {},
                },
            },
        )
        assert init_resp.status_code == 200
        session_id = init_resp.headers.get("mcp-session-id")
        init_body = init_resp.json()

        mcp_headers = {
            "accept": "application/json, text/event-stream",
            "content-type": "application/json",
            "mcp-session-id": session_id or "",
        }
        try:
            if case == "cancel":
                async def slow_tool():
                    async with client.stream(
                        "POST",
                        "/mcp",
                        headers=mcp_headers,
                        json={
                            "jsonrpc": "2.0",
                            "id": 99,
                            "method": "tools/call",
                            "params": {"name": "slow_tool", "arguments": {}},
                        },
                    ) as resp:
                        async for _ in resp.aiter_lines():
                            await asyncio.sleep(5.0)

                task = asyncio.create_task(slow_tool())
                async with httpx.AsyncClient(base_url=base_url, timeout=3.0) as observer:
                    await observer.get("/pending")
                task.cancel()
                cancelled = False
                try:
                    await task
                except asyncio.CancelledError:
                    cancelled = True
                return {"sessionId": session_id, "cancelled": cancelled}

            tools_resp = await client.post(
                "/mcp",
                headers=mcp_headers,
                json={"jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {}},
            )
            assert tools_resp.status_code == 200
            tools = tools_resp.json()["result"]["tools"]

            sse_events = []
            async with client.stream(
                "POST",
                "/mcp",
                headers=mcp_headers,
                json={
                    "jsonrpc": "2.0",
                    "id": 3,
                    "method": "tools/call",
                    "params": {"name": "echo_stream", "arguments": {"text": "mcp-µ☁"}},
                },
            ) as call_resp:
                assert call_resp.status_code == 200
                async for line in call_resp.aiter_lines():
                    if line.startswith("data: "):
                        sse_events.append(json.loads(line[6:]))

            return {
                "sessionId": session_id,
                "serverName": init_body["result"]["serverInfo"]["name"],
                "toolNames": [t["name"] for t in tools],
                "events": sse_events,
            }
        finally:
            if session_id:
                del_resp = await client.delete("/mcp", headers={"mcp-session-id": session_id})
                assert del_resp.status_code in (200, 204)
