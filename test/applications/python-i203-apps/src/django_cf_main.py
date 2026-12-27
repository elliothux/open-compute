"""Dedicated django-cf style Python Worker: Django 6.1 + D1 + DO SQLite/KV + R2."""

import json
import traceback
from urllib.parse import urlsplit

from workers import Response, WorkerEntrypoint, wsgi

import django_cf_app


class Default(WorkerEntrypoint):
    async def fetch(self, request):
        url = urlsplit(request.url)
        if url.path == "/django/wsgi":
            return await wsgi.fetch(
                django_cf_app.wsgi_application, request, self.env, self.ctx
            )
        try:
            django_resp = await django_cf_app.dispatch_async_view(request, self.env)
            return Response(
                django_resp.content.decode("utf-8"),
                status=django_resp.status_code,
                headers={"content-type": django_resp.get("Content-Type", "application/json")},
            )
        except Exception as exc:
            return Response(
                json.dumps({"pyError": repr(exc), "trace": traceback.format_exc()}),
                status=418,
                headers={"content-type": "application/json"},
            )
