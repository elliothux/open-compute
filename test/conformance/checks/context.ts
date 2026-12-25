import { createHash } from "node:crypto";
import { readFileSync } from "node:fs";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import type { JsonRecord } from "../adapters/types.ts";

export const ROOT = resolve(
  dirname(fileURLToPath(import.meta.url)),
  "../../..",
);
export function record(value: unknown, label: string): JsonRecord {
  if (value === null || typeof value !== "object" || Array.isArray(value)) {
    throw new Error(`${label} must be an object`);
  }
  return value as JsonRecord;
}

export function array(value: unknown, label: string): unknown[] {
  if (!Array.isArray(value)) throw new Error(`${label} must be an array`);
  return value;
}

export function string(value: unknown, label: string): string {
  if (typeof value !== "string" || value.length === 0)
    throw new Error(`${label} must be a string`);
  return value;
}

export function strings(value: unknown, label: string): string[] {
  return array(value, label).map((item, index) =>
    string(item, `${label}[${index}]`),
  );
}

export function json(path: string): unknown {
  return JSON.parse(readFileSync(join(ROOT, path), "utf8"));
}

export function sha256(bytes: string | Buffer): string {
  return createHash("sha256").update(bytes).digest("hex");
}

export function baseline(): JsonRecord {
  return record(json("test/conformance/baseline.json"), "baseline");
}
export function catalog(): JsonRecord {
  return record(json("test/conformance/catalog.json"), "catalog");
}
export function inventory(): JsonRecord {
  return record(json("share/cloudflare-capabilities.json"), "inventory");
}
export function capabilities(): JsonRecord {
  return record(inventory().products, "inventory.products");
}

export function inventoryMembers(): JsonRecord[] {
  const members: JsonRecord[] = [];
  for (const [product, raw] of Object.entries(capabilities())) {
    const capability = record(raw, `capability ${product}`);
    for (const [index, item] of array(
      capability.members ?? [],
      `${product}.members`,
    ).entries()) {
      members.push(record(item, `${product}.members[${index}]`));
    }
  }
  return members;
}
export function contracts(): JsonRecord[] {
  return array(catalog().contracts, "catalog.contracts").map((item, index) =>
    record(item, `contract ${index}`),
  );
}

export function productNames(contract: JsonRecord): string[] {
  return [
    string(contract.product, "contract.product"),
    ...strings(contract.additionalProducts ?? [], "additionalProducts"),
  ];
}
