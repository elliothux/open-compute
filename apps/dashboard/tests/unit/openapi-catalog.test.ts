import { describe, expect, test } from "bun:test";
import type { Capabilities } from "@open-compute/sdk";
import { buildCompactOpenApiCatalogData } from "../../openapi-catalog-projection";
import {
  classifyOperationGroup,
  isExecutableSupportStatus,
  isJsonExecutableOperation,
  nonJsonBodyReason,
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
          contentTypes: [],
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
          contentTypes: [],
        },
        caps,
      ),
    ).toBe("unsupported");
  });

  test("resolves operation support by operationId first and reports unknown explicitly", () => {
    const caps = {
      endpoints: {
        "op-with-deviation": "supported_with_deviation",
        "POST /accounts/{account_id}/override": "supported",
        "op-unsupported": "unsupported",
      },
      configuration: { ai_search: true },
      limits: { "browser.max_sessions": 0 },
    } as unknown as Capabilities;

    expect(
      resolveOperationSupport(
        {
          id: "op-with-deviation",
          method: "POST",
          path: "/accounts/{account_id}/override",
          summary: "",
          tag: "",
          pathParams: ["account_id"],
          queryParams: [],
          hasBody: false,
          contentTypes: [],
        },
        caps,
      ),
    ).toBe("supported_with_deviation");

    expect(
      resolveOperationSupport(
        {
          id: "op-unsupported",
          method: "POST",
          path: "/accounts/{account_id}/override",
          summary: "",
          tag: "",
          pathParams: ["account_id"],
          queryParams: [],
          hasBody: false,
          contentTypes: [],
        },
        caps,
      ),
    ).toBe("unsupported");

    expect(
      resolveOperationSupport(
        {
          id: "unmatched-op",
          method: "GET",
          path: "/accounts/{account_id}/unknown",
          summary: "",
          tag: "",
          pathParams: ["account_id"],
          queryParams: [],
          hasBody: false,
          contentTypes: [],
        },
        caps,
      ),
    ).toBe("unknown");

    expect(
      resolveOperationSupport(
        {
          id: "any-op",
          method: "GET",
          path: "/accounts/{account_id}/any",
          summary: "",
          tag: "",
          pathParams: ["account_id"],
          queryParams: [],
          hasBody: false,
          contentTypes: [],
        },
        undefined,
      ),
    ).toBe("unknown");
  });

  test("gates Explorer execution for non-JSON request media types", () => {
    const base = {
      id: "op",
      method: "POST",
      path: "/accounts/{account_id}/x",
      summary: "",
      tag: "",
      pathParams: [],
      queryParams: [],
    };
    expect(
      isJsonExecutableOperation({ ...base, hasBody: false, contentTypes: [] }),
    ).toBe(true);
    expect(
      isJsonExecutableOperation({
        ...base,
        hasBody: true,
        contentTypes: ["application/json"],
      }),
    ).toBe(true);
    expect(
      isJsonExecutableOperation({
        ...base,
        hasBody: true,
        contentTypes: ["multipart/form-data"],
      }),
    ).toBe(false);
    expect(
      nonJsonBodyReason({
        ...base,
        hasBody: true,
        contentTypes: ["application/x-ndjson"],
      }),
    ).toContain("application/x-ndjson");
  });

  test("redacts one-time plaintext token responses", () => {
    expect(
      redactSensitiveValues({
        id: "tok-1",
        plaintext: "art_live_secret_value",
      }),
    ).toEqual({
      id: "tok-1",
      plaintext: "[REDACTED]",
    });
  });

  test("only allows execution for confirmed supported or supported_with_deviation operations", () => {
    expect(isExecutableSupportStatus("supported")).toBe(true);
    expect(isExecutableSupportStatus("supported_with_deviation")).toBe(true);
    expect(isExecutableSupportStatus("unknown")).toBe(false);
    expect(isExecutableSupportStatus("unsupported")).toBe(false);
  });

  test("dereferences $ref requestBodies in the real OpenAPI spec so JSON Artifacts ops stay executable", () => {
    const { operations } = buildCompactOpenApiCatalogData();
    const expectedIds = [
      "artifacts-namespaces-create",
      "artifacts-repositories-create",
      "artifacts-repositories-fork",
      "artifacts-repositories-import",
      "artifacts-tokens-issue",
    ];
    for (const id of expectedIds) {
      const op = operations.find((entry) => entry.id === id);
      expect(op).toBeDefined();
      expect(op!.hasBody).toBe(true);
      expect(op!.contentTypes).toContain("application/json");
      expect(isJsonExecutableOperation(op!)).toBe(true);
    }
  });
});
