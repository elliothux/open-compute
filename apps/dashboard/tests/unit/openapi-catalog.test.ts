import { describe, expect, test } from "bun:test";
import type { Capabilities } from "@open-compute/sdk";
import {
  classifyOperationGroup,
  operationDependencies,
  redactSensitiveValues,
  resolveOperationSupport,
} from "../../src/lib/openapi-catalog";

describe("openapi-catalog", () => {
  test("redacts nested secret, token, password, and credential fields", () => {
    const input = {
      name: "demo",
      secret_value: "super-secret",
      nested: {
        api_token: "tok-123",
        safe: "visible",
        items: [{ password: "pw", label: "ok" }],
      },
    };
    expect(redactSensitiveValues(input)).toEqual({
      name: "demo",
      secret_value: "[REDACTED]",
      nested: {
        api_token: "[REDACTED]",
        safe: "visible",
        items: [{ password: "[REDACTED]", label: "ok" }],
      },
    });
  });

  test("classifies Containers, Artifacts, and product paths accurately", () => {
    expect(
      classifyOperationGroup("/accounts/{account_id}/containers/applications"),
    ).toBe("Containers");
    expect(
      classifyOperationGroup("/accounts/{account_id}/artifacts/namespaces"),
    ).toBe("Artifacts");
    expect(
      classifyOperationGroup("/accounts/{account_id}/ai-search/namespaces"),
    ).toBe("AI Search");
    expect(
      classifyOperationGroup("/accounts/{account_id}/workers/scripts"),
    ).toBe("Workers");
  });

  test("flags Broker/storage/AI Search dependencies and filters by capabilities", () => {
    const caps = {
      endpoints: {
        "GET /client/v4/accounts/{account_id}/containers/applications":
          "supported",
        "DELETE /client/v4/accounts/{account_id}/unsupported": "unsupported",
      },
      configuration: { ai_search: false },
      limits: { "browser.max_sessions": 0 },
    } as unknown as Capabilities;

    expect(
      operationDependencies(
        "/accounts/{account_id}/containers/applications",
        caps,
      ),
    ).toContain("Requires Containers Broker & OCI runtime");

    expect(
      resolveOperationSupport(
        {
          id: "list-containers",
          method: "GET",
          path: "/accounts/{account_id}/containers/applications",
          summary: "",
          tag: "",
          pathParams: ["account_id"],
          queryParams: [],
          hasBody: false,
        },
        caps,
      ),
    ).toBe("supported");

    expect(
      resolveOperationSupport(
        {
          id: "list-ai-search",
          method: "GET",
          path: "/accounts/{account_id}/ai-search/namespaces",
          summary: "",
          tag: "",
          pathParams: ["account_id"],
          queryParams: [],
          hasBody: false,
        },
        caps,
      ),
    ).toBe("unsupported");
  });
});
