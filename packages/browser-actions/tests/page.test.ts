import assert from "node:assert/strict";
import test from "node:test";
import type { Page } from "@cloudflare/puppeteer";
import { preparePage } from "../src/page.js";

test("HTML network idle is armed before content and uses the requested threshold", async () => {
  for (const [events, concurrency] of [
    [["networkidle2"], 2],
    [["networkidle2", "networkidle0"], 0],
  ] as const) {
    const pending = Promise.withResolvers<void>();
    let idleArmed = false;
    let contentSet = false;
    const page: Pick<
      Page,
      | "setDefaultTimeout"
      | "setViewport"
      | "setUserAgent"
      | "waitForNetworkIdle"
      | "setContent"
    > = {
      setDefaultTimeout() {},
      async setViewport() {},
      async setUserAgent() {},
      waitForNetworkIdle(options) {
        assert.deepEqual(options, { concurrency, timeout: 1500 });
        idleArmed = true;
        return pending.promise;
      },
      async setContent(html, options) {
        assert.equal(idleArmed, true);
        assert.equal(html, "<p>rendered</p>");
        assert.deepEqual(options, {
          timeout: 1500,
          waitUntil: ["domcontentloaded"],
        });
        contentSet = true;
        pending.resolve();
      },
    };
    assert.equal(
      await preparePage(page as Page, {
        html: "<p>rendered</p>",
        gotoOptions: {
          timeout: 1500,
          waitUntil: ["domcontentloaded", ...events],
        },
      }),
      null,
    );
    assert.equal(contentSet, true);
  }
});
