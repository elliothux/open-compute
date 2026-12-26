import Cloudflare from "cloudflare";
import { expect, test } from "./fixtures";
import { adminToken, signIn } from "./helpers";

function liveClient() {
  const root =
    process.env.OPEN_COMPUTE_DASHBOARD_E2E_BASE_URL ??
    "http://127.0.0.1:8787/operator/";
  return new Cloudflare({
    apiToken: adminToken,
    baseURL: new URL("/client/v4", root).href,
    maxRetries: 0,
  });
}

test.describe("operator dashboard", () => {
  test("login page shows brand assets", async ({ page }) => {
    await page.goto("./login");
    await expect(
      page.getByRole("heading", { name: "Log in to open-compute" }),
    ).toBeVisible();
    const mark = page.locator('img[src*="/brand/logo-"]').first();
    await expect(mark).toBeVisible();
    await expect(mark).toHaveAttribute("src", /logo-(white|black)\.svg$/);
    const wordmark = page.locator('img[src*="/brand/logo-text-"]').first();
    await expect(wordmark).toBeVisible();
    await expect(wordmark).toHaveAttribute(
      "src",
      /logo-text-(white|black)\.svg$/,
    );
    const background = page.locator('img[src*="/assets/capabilities/"]');
    await expect(background).toBeVisible();
    await expect(background).toHaveAttribute(
      "src",
      /assets\/capabilities\/(deploy|worker-apis|bindings|extensions|operate)\.webp$/,
    );
  });

  test("login page exposes project links", async ({ page }) => {
    await page.goto("./login");
    await expect(
      page.getByRole("link", { name: "GitHub", exact: true }),
    ).toHaveAttribute("href", "https://github.com/elliothux/open-compute");
    await expect(
      page.getByRole("link", { name: "Website", exact: true }),
    ).toHaveAttribute("href", "https://open-compute.dev");
    await expect(
      page.getByRole("link", { name: "Docs", exact: true }),
    ).toHaveAttribute("href", "https://open-compute.dev/docs/");
    const compatibility = page.getByLabel("Cloudflare compatibility");
    await expect(compatibility).toBeVisible();
    await expect(
      compatibility.getByText("Workers", { exact: true }).first(),
    ).toBeVisible();
    await expect(
      compatibility.getByText("Durable Objects", { exact: true }).first(),
    ).toBeVisible();
  });

  test("sign in reaches overview with branded shell", async ({ page }) => {
    const accountRequests: URL[] = [];
    page.on("request", (request) => {
      const url = new URL(request.url());
      if (url.pathname === "/client/v4/accounts") accountRequests.push(url);
    });
    await page.goto("./login");
    await page.getByLabel("Admin token").fill(adminToken);
    await page.getByRole("button", { name: "Continue" }).click();
    await expect(page).toHaveURL(/\/operator\/?$/);
    await expect(
      page.getByRole("heading", { name: "Account home" }),
    ).toBeVisible();
    await expect(
      page.getByRole("button", { name: "Switch instance" }),
    ).toContainText("dashboard-dev");
    expect(accountRequests.length).toBeGreaterThanOrEqual(1);
    expect(
      accountRequests.every((url) => !url.searchParams.has("per_page")),
    ).toBe(true);
  });

  test("one-time login hash exchanges code once and scrubs URL fragment", async ({
    page,
  }) => {
    let exchangeAttempts = 0;
    const seenCodes: string[] = [];
    await page.route("**/operator/session/exchange", async (route) => {
      const body = route.request().postDataJSON() as { code?: string };
      seenCodes.push(body.code ?? "");
      exchangeAttempts += 1;
      if (exchangeAttempts > 1) {
        await route.fulfill({
          status: 401,
          contentType: "application/json",
          body: JSON.stringify({
            success: false,
            errors: [{ message: "login code already used" }],
          }),
        });
        return;
      }
      const minted = await page.request.post("./session", {
        headers: {
          Authorization: `Bearer ${adminToken}`,
          "Sec-Fetch-Site": "same-origin",
        },
      });
      await route.fulfill({
        status: minted.status(),
        contentType: "application/json",
        body: await minted.text(),
      });
    });

    await page.goto("./#login=one-time-e2e-code");
    await expect(page).toHaveURL(/\/operator\/?$/);
    await expect(
      page.getByRole("heading", { name: "Account home" }),
    ).toBeVisible();
    expect(await page.evaluate(() => window.location.hash)).toBe("");
    expect(seenCodes).toEqual(["one-time-e2e-code"]);

    await page.evaluate(() =>
      sessionStorage.removeItem("open-compute.operator.auth"),
    );
    await page.goto("./#login=one-time-e2e-code");
    await expect(page).toHaveURL(/\/operator\/login\/?$/);
    expect(await page.evaluate(() => window.location.hash)).toBe("");
    expect(
      await page.evaluate(() =>
        sessionStorage.getItem("open-compute.operator.auth"),
      ),
    ).toBeNull();
  });

  test("switches the active instance from the account menu", async ({
    page,
  }) => {
    await signIn(page);
    await page.getByRole("button", { name: "Switch instance" }).click();
    const instances = page.getByRole("listbox", { name: "Instances" });
    await expect(
      instances.getByRole("option", { name: /dashboard-dev/ }),
    ).toHaveAttribute("aria-selected", "true");
    await page.getByLabel("Search instances").fill("preview");
    const preview = instances.getByRole("option", {
      name: /dashboard-preview/,
    });
    const previewId = await preview.locator("code").innerText();
    await preview.click();

    await expect(page).toHaveURL(/\/operator\/?$/);
    await expect(
      page.getByRole("button", { name: "Switch instance" }),
    ).toContainText("dashboard-preview");
    await expect
      .poll(() =>
        page.evaluate(() => {
          const raw = sessionStorage.getItem("open-compute.operator.auth");
          return raw ? JSON.parse(raw).instanceId : null;
        }),
      )
      .toBe(previewId);
  });

  test("two instances isolate identically named resources on switch", async ({
    page,
  }) => {
    const client = liveClient();
    const accounts = (await client.accounts.list()).result;
    test.skip(
      accounts.length < 2,
      "Requires at least two accessible instances in the E2E environment",
    );
    const first = accounts[0]!;
    const second = accounts[1]!;
    const sharedTitle = `pw-iso-${crypto.randomUUID().slice(0, 8)}`;
    const firstNs = await client.kv.namespaces.create({
      account_id: first.id,
      title: sharedTitle,
    });
    const secondNs = await client.kv.namespaces.create({
      account_id: second.id,
      title: sharedTitle,
    });
    try {
      await signIn(page);
      await page
        .getByRole("navigation", { name: "Primary navigation" })
        .getByRole("link", { name: "KV", exact: true })
        .click();
      await page
        .getByRole("textbox", { name: "Search namespaces" })
        .fill(sharedTitle);
      await expect(page.getByText(firstNs.id)).toBeVisible();
      await expect(page.getByText(secondNs.id)).toHaveCount(0);

      await page.getByRole("button", { name: "Switch instance" }).click();
      await page
        .getByRole("listbox", { name: "Instances" })
        .getByRole("option", { name: new RegExp(second.name) })
        .click();
      await expect(page).toHaveURL(/\/operator\/?$/);
      await page
        .getByRole("navigation", { name: "Primary navigation" })
        .getByRole("link", { name: "KV", exact: true })
        .click();
      await page
        .getByRole("textbox", { name: "Search namespaces" })
        .fill(sharedTitle);
      await expect(page.getByText(secondNs.id)).toBeVisible();
      await expect(page.getByText(firstNs.id)).toHaveCount(0);
    } finally {
      await client.kv.namespaces
        .delete(firstNs.id, { account_id: first.id })
        .catch(() => undefined);
      await client.kv.namespaces
        .delete(secondNs.id, { account_id: second.id })
        .catch(() => undefined);
    }
  });

  test("authenticated navigation reaches Workers catalog", async ({ page }) => {
    await page.goto("./login");
    await page.getByLabel("Admin token").fill(adminToken);
    await page.getByRole("button", { name: "Continue" }).click();
    await page.getByRole("link", { name: "Workers", exact: true }).click();
    await expect(page).toHaveURL(/\/operator\/workers\/?$/);
    await expect(page.getByRole("heading", { name: "Workers" })).toBeVisible();
  });

  test("primary navigation exposes every supported product area", async ({
    page,
  }) => {
    await signIn(page);
    const primaryNavigation = page.getByRole("navigation", {
      name: "Primary navigation",
    });
    for (const name of [
      "Workers",
      "Observability",
      "Durable Objects",
      "Queues",
      "Workflows",
      "KV",
      "D1",
      "R2",
      "Vectorize",
      "AI Search",
      "API Explorer",
      "Platform",
    ]) {
      await expect(
        primaryNavigation.getByRole("link", { name, exact: true }),
      ).toBeVisible();
    }

    await primaryNavigation
      .getByRole("link", { name: "Platform", exact: true })
      .click();
    await expect(page).toHaveURL(/\/operator\/platform\/?$/);
    await expect(
      page.getByRole("heading", { name: "Platform", level: 1 }),
    ).toBeVisible();
  });

  test("sidebar search filters supported pages and keeps the breadcrumb", async ({
    page,
  }) => {
    await signIn(page);
    const primaryNavigation = page.getByRole("navigation", {
      name: "Primary navigation",
    });
    await page
      .getByRole("textbox", { name: "Search navigation" })
      .fill("queue");
    await expect(
      primaryNavigation.getByRole("link", { name: "Queues" }),
    ).toBeVisible();
    await expect(
      primaryNavigation.getByRole("link", { name: "Workers", exact: true }),
    ).toHaveCount(0);
    await primaryNavigation.getByRole("link", { name: "Queues" }).click();
    await expect(
      page
        .getByRole("navigation", { name: "Breadcrumb" })
        .getByRole("link", { name: "Queues" }),
    ).toBeVisible();
  });

  test("create dialog remains inside the viewport", async ({ page }) => {
    await signIn(page);
    await page
      .getByRole("navigation", { name: "Primary navigation" })
      .getByRole("link", { name: "KV", exact: true })
      .click();
    await page
      .getByRole("button", { name: "Create namespace", exact: true })
      .first()
      .click();

    const dialog = page.getByRole("dialog");
    await expect(dialog).toBeVisible();
    const box = await dialog.boundingBox();
    const viewport = page.viewportSize();
    expect(box).not.toBeNull();
    expect(viewport).not.toBeNull();
    expect(box!.x).toBeGreaterThanOrEqual(0);
    expect(box!.y).toBeGreaterThanOrEqual(0);
    expect(box!.x + box!.width).toBeLessThanOrEqual(viewport!.width);
    expect(box!.y + box!.height).toBeLessThanOrEqual(viewport!.height);
    await dialog.getByRole("button", { name: "Cancel" }).click();
    await expect(dialog).toBeHidden();
  });

  test("Workers catalog stays usable at a 390px viewport", async ({ page }) => {
    await page.setViewportSize({ width: 390, height: 844 });
    await signIn(page);
    await page.goto("./workers");

    await expect(
      page.getByRole("heading", { name: "Workers", level: 1 }),
    ).toBeVisible();
    await expect(
      page.getByRole("button", { name: "Toggle navigation" }),
    ).toBeVisible();
    await expect(
      page.getByRole("button", { name: "Refresh", exact: true }),
    ).toBeVisible();
    const documentWidth = await page.evaluate(() => ({
      client: document.documentElement.clientWidth,
      scroll: document.documentElement.scrollWidth,
    }));
    expect(documentWidth.scroll).toBeLessThanOrEqual(documentWidth.client);
  });

  test("sign in survives page reload within the same tab", async ({ page }) => {
    await signIn(page);
    await page.reload();
    await expect(page).toHaveURL(/\/operator\/?$/);
    await expect(
      page.getByRole("heading", { name: "Account home" }),
    ).toBeVisible();
    await expect(page.getByRole("button", { name: "Sign out" })).toBeVisible();
  });

  test("invalid token stays on login with error", async ({ page }) => {
    await page.goto("./login");
    await page.getByLabel("Admin token").fill("not-a-valid-token");
    await page.getByRole("button", { name: "Continue" }).click();
    await expect(page).toHaveURL(/\/operator\/login\/?$/);
    await expect(
      page.getByText(
        /admin authentication is required|Unable to verify the admin token/i,
      ),
    ).toBeVisible();
  });

  test("disabled dashboard session endpoint rejects login cleanly", async ({
    page,
    request,
  }) => {
    const missingAsset = await request.get("./assets/nonexistent.js");
    expect(missingAsset.status()).toBe(404);

    await page.route("**/operator/session", async (route) => {
      await route.fulfill({
        status: 503,
        contentType: "application/json",
        body: JSON.stringify({
          success: false,
          errors: [{ message: "dashboard sessions are not enabled" }],
        }),
      });
    });
    await page.goto("./login");
    await page.getByLabel("Admin token").fill(adminToken);
    await page.getByRole("button", { name: "Continue" }).click();
    await expect(page).toHaveURL(/\/operator\/login\/?$/);
    await expect(
      page.getByText(/dashboard sessions are not enabled/i),
    ).toBeVisible();
    expect(
      await page.evaluate(() =>
        sessionStorage.getItem("open-compute.operator.auth"),
      ),
    ).toBeNull();
  });

  for (const restricted of [
    {
      role: "deployer",
      token: process.env.OPEN_COMPUTE_DEPLOYER_TOKEN ?? "dev-deployer-token",
    },
    {
      role: "read-only",
      token: process.env.OPEN_COMPUTE_READ_ONLY_TOKEN ?? "dev-read-only-token",
    },
  ]) {
    test(`${restricted.role} token cannot mint an admin browser session`, async ({
      page,
    }) => {
      await page.goto("./login");
      await page.getByLabel("Admin token").fill(restricted.token);
      await page.getByRole("button", { name: "Continue" }).click();
      await expect(page).toHaveURL(/\/operator\/login\/?$/);
      await expect(
        page.getByText(
          /admin authentication is required|Unable to verify the admin token/i,
        ),
      ).toBeVisible();
      expect(
        await page.evaluate(() =>
          sessionStorage.getItem("open-compute.operator.auth"),
        ),
      ).toBeNull();
    });
  }

  test("expired or revoked session clears tab storage and returns to login", async ({
    page,
  }) => {
    await signIn(page);
    await page.evaluate(() => {
      const key = "open-compute.operator.auth";
      const raw = sessionStorage.getItem(key);
      if (!raw) throw new Error("expected persisted auth session");
      const parsed = JSON.parse(raw) as { token: string; instanceId: string };
      parsed.token = "revoked-admin-token";
      sessionStorage.setItem(key, JSON.stringify(parsed));
    });
    await page.reload();
    await expect(page).toHaveURL(/\/operator\/login\/?$/, { timeout: 15_000 });
    await expect(
      page.getByRole("heading", { name: "Log in to open-compute" }),
    ).toBeVisible();
    const session = await page.evaluate(() =>
      sessionStorage.getItem("open-compute.operator.auth"),
    );
    expect(session).toBeNull();
  });

  test("Live Tail surfaces disconnect state and stops cleanly", async ({
    page,
  }) => {
    const client = liveClient();
    const accountId = (await client.accounts.list()).result[0]?.id;
    if (!accountId) throw new Error("dashboard E2E account is missing");
    const workerName = `pw-tail-${crypto.randomUUID().slice(0, 8)}`;
    await client.workers.scripts.update(workerName, {
      account_id: accountId,
      metadata: {
        main_module: "index.js",
        compatibility_date: "2026-09-08",
      },
      files: [
        new File(
          ["export default { fetch() { return new Response('ok'); } };"],
          "index.js",
          { type: "application/javascript+module" },
        ),
      ],
    });
    try {
      await page.route(
        "**/workers/observability/telemetry/live-tail",
        (route) =>
          route.fulfill({
            status: 503,
            contentType: "application/json",
            body: JSON.stringify({
              success: false,
              errors: [{ message: "live tail disconnected" }],
            }),
          }),
      );
      await signIn(page);
      await page.goto(`./workers/${workerName}`);
      await page.getByRole("tab", { name: "Observability" }).click();
      await page.getByRole("button", { name: "Start Live Tail" }).click();
      await expect(page.getByRole("alert")).toContainText(
        /Unable to start Live Tail|Live Tail connection/i,
      );
      await expect(
        page.getByRole("button", { name: "Start Live Tail" }),
      ).toBeVisible();
    } finally {
      await client.workers.scripts
        .delete(workerName, { account_id: accountId })
        .catch(() => undefined);
    }
  });

  test("brand static assets are served from embedded dashboard", async ({
    request,
  }) => {
    for (const asset of [
      "brand/logo-black.svg",
      "brand/logo-white.svg",
      "brand/logo-text-black.svg",
      "brand/logo-text-white.svg",
      "assets/capabilities/bindings.webp",
      "assets/capabilities/deploy.webp",
      "assets/capabilities/extensions.webp",
      "assets/capabilities/operate.webp",
      "assets/capabilities/worker-apis.webp",
    ]) {
      const response = await request.get(`./${asset}`);
      expect(response.ok(), `expected ${asset} to be reachable`).toBeTruthy();
      expect(response.headers()["content-type"]).toMatch(/svg|png|webp/);
    }
  });
});
