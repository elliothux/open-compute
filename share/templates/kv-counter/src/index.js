export default {
  async fetch(request, env) {
    const url = new URL(request.url);
    const title = env.APP_TITLE || "KV Counter";

    if (request.method === "GET" && url.pathname === "/") {
      const raw = await env.COUNTER_KV.get("count");
      const count = raw ? Number.parseInt(raw, 10) || 0 : 0;
      return Response.json({ title, count });
    }

    if (request.method === "POST" && url.pathname === "/increment") {
      const raw = await env.COUNTER_KV.get("count");
      const next = (raw ? Number.parseInt(raw, 10) || 0 : 0) + 1;
      await env.COUNTER_KV.put("count", String(next));
      return Response.json({ title, count: next });
    }

    return new Response("Not Found", { status: 404 });
  },
};
