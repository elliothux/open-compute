"""Lightweight Python Durable Object Worker backing django-cf session/state storage."""

from workers import DurableObject, Response, WorkerEntrypoint


class DjangoSessionObject(DurableObject):
    def __init__(self, ctx, env):
        super().__init__(ctx, env)

        @self.ctx.blockConcurrencyWhile
        async def init():
            self.ctx.storage.sql.exec(
                "CREATE TABLE IF NOT EXISTS django_sessions (id INTEGER PRIMARY KEY, title TEXT NOT NULL, hits INTEGER NOT NULL)"
            )
            self.ctx.storage.sql.exec(
                "INSERT OR IGNORE INTO django_sessions (id, title, hits) VALUES (1, '', 0)"
            )

    async def touch(self, title):
        self.ctx.storage.sql.exec(
            "UPDATE django_sessions SET title = ?, hits = hits + 1 WHERE id = 1",
            title,
        )
        row = self.ctx.storage.sql.exec(
            "SELECT title, hits FROM django_sessions WHERE id = 1"
        ).one()
        await self.ctx.storage.put("last_title", row["title"])
        return {
            "title": row["title"],
            "hits": row["hits"],
            "kvTitle": await self.ctx.storage.get("last_title"),
        }

    async def read(self):
        row = self.ctx.storage.sql.exec(
            "SELECT title, hits FROM django_sessions WHERE id = 1"
        ).one()
        return {
            "title": row["title"],
            "hits": row["hits"],
            "kvTitle": await self.ctx.storage.get("last_title"),
        }


class Default(WorkerEntrypoint):
    async def fetch(self, _request):
        return Response("django-do-ok")
