export default {
  async fetch(request, env) {
    const url = new URL(request.url);

    if (request.method === "GET" && url.pathname === "/tasks") {
      const { results } = await env.DB.prepare(
        "SELECT id, title, done, created_at FROM tasks ORDER BY id ASC",
      ).all();
      return Response.json({ tasks: results });
    }

    if (request.method === "POST" && url.pathname === "/tasks") {
      const body = await request.json();
      const title = typeof body?.title === "string" ? body.title.trim() : "";
      if (!title) {
        return Response.json({ error: "title is required" }, { status: 400 });
      }
      const inserted = await env.DB.prepare(
        "INSERT INTO tasks (title) VALUES (?1) RETURNING id, title, done, created_at",
      )
        .bind(title)
        .first();
      return Response.json({ task: inserted }, { status: 201 });
    }

    return new Response("Not Found", { status: 404 });
  },
};
