export default {
  async fetch(request, env) {
    const url = new URL(request.url);

    if (request.method === "GET" && url.pathname === "/files") {
      const listed = await env.FILES.list({ limit: 100 });
      return Response.json({
        objects: listed.objects.map((object) => ({
          key: object.key,
          size: object.size,
        })),
      });
    }

    if (url.pathname.startsWith("/files/")) {
      const key = decodeURIComponent(url.pathname.slice("/files/".length));
      if (!key) {
        return new Response("Key required", { status: 400 });
      }
      if (request.method === "PUT") {
        await env.FILES.put(key, request.body);
        return Response.json({ key, stored: true }, { status: 201 });
      }
      if (request.method === "GET") {
        const object = await env.FILES.get(key);
        if (!object) {
          return new Response("Not Found", { status: 404 });
        }
        return new Response(object.body, {
          headers: { "content-type": "application/octet-stream" },
        });
      }
      if (request.method === "DELETE") {
        await env.FILES.delete(key);
        return new Response(null, { status: 204 });
      }
    }

    return new Response("Not Found", { status: 404 });
  },
};
