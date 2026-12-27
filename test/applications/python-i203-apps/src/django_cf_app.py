"""django-cf style Django 6.1 app backed by official D1, DO storage, and R2 bindings."""

import json
import django
from django.conf import settings
from django.core.handlers.wsgi import WSGIHandler
from django.http import HttpRequest, JsonResponse
from django.urls import path, resolve


async def django_item_view(request, env, item_id):
    if request.method == "POST":
        body = json.loads(request.body.decode("utf-8"))
        title = body["title"]
        media = body["media"]

        # 1. D1 database persistence (django-cf D1 backend style).
        await env.DB.prepare(
            "CREATE TABLE IF NOT EXISTS django_items (id TEXT PRIMARY KEY, title TEXT NOT NULL, note TEXT)"
        ).run()
        await env.DB.prepare(
            "INSERT OR REPLACE INTO django_items (id, title, note) VALUES (?1, ?2, ?3)"
        ).bind(item_id, title, body.get("note")).run()

        # 2. Durable Object SQLite + KV session/state persistence.
        stub = env.DJANGO_DO.getByName(f"django:{item_id}")
        do_state = await stub.touch(title)

        # 3. R2 media/object persistence.
        await env.BUCKET.put(f"django/{item_id}.txt", media)

        return JsonResponse(
            {
                "saved": True,
                "id": item_id,
                "djangoVersion": django.get_version(),
                "doState": do_state,
            },
            status=201,
        )

    row = await env.DB.prepare(
        "SELECT id, title, note FROM django_items WHERE id = ?1"
    ).bind(item_id).first()
    stub = env.DJANGO_DO.getByName(f"django:{item_id}")
    do_state = await stub.read()
    obj = await env.BUCKET.get(f"django/{item_id}.txt")
    media = await obj.text() if obj is not None else None
    return JsonResponse(
        {
            "djangoVersion": django.get_version(),
            "d1": {
                "id": row.id,
                "title": row.title,
                "note": row.note,
            }
            if row is not None
            else None,
            "doState": do_state,
            "r2": media,
        }
    )


def django_wsgi_health(_request):
    return JsonResponse({"ok": True, "djangoVersion": django.get_version(), "mode": "wsgi"})


urlpatterns = [
    path("django/wsgi", django_wsgi_health),
    path("django/items/<str:item_id>", django_item_view),
]

if not settings.configured:
    settings.configure(
        DEBUG=False,
        SECRET_KEY="open-compute-django-cf-test-key",
        ROOT_URLCONF="django_cf_app",
        ALLOWED_HOSTS=["*"],
        MIDDLEWARE=[],
        INSTALLED_APPS=[],
        DATABASES={},
    )
    django.setup()

wsgi_application = WSGIHandler()


async def dispatch_async_view(request, env):
    """Route via Django URLResolver directly on Pyodide's single-threaded asyncio loop."""
    from urllib.parse import urlsplit

    url = urlsplit(request.url)
    match = resolve(url.path)
    django_req = HttpRequest()
    django_req.method = request.method
    django_req.path = url.path
    django_req.path_info = url.path
    if request.method in ("POST", "PUT", "PATCH"):
        django_req._body = (await request.text()).encode("utf-8")
    else:
        django_req._body = b""
    return await match.func(django_req, env, **match.kwargs)
