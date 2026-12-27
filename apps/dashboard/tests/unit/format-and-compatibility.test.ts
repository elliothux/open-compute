import { describe, expect, test } from "bun:test";
import {
  currentEpochMs,
  formatBytes,
  formatDate,
  formatDateTime,
  formatRelative,
  formatTimestamp,
  latestCompatibilityDate,
  normalizeRfc3339,
  shortId,
} from "../../src/lib/format";

describe("format and compatibility helpers", () => {
  test("latestCompatibilityDate clamps to the earlier of binary maximum and UTC today", () => {
    expect(latestCompatibilityDate("2026-04-01", "2026-12-26")).toBe(
      "2026-04-01",
    );
    expect(latestCompatibilityDate("2026-12-31", "2026-12-26")).toBe(
      "2026-12-26",
    );
    expect(latestCompatibilityDate("2026-12-26", "2026-12-26")).toBe(
      "2026-12-26",
    );
  });

  test("formatBytes formats finite byte counts and handles invalid inputs", () => {
    expect(formatBytes(undefined)).toBe("—");
    expect(formatBytes(null)).toBe("—");
    expect(formatBytes(Number.NaN)).toBe("—");
    expect(formatBytes(0)).toBe("0 B");
    expect(formatBytes(512)).toBe("512 B");
    expect(formatBytes(1024)).toBe("1.0 kB");
    expect(formatBytes(5 * 1024 * 1024)).toBe("5.0 MB");
  });

  test("date and timestamp helpers handle valid and invalid inputs", () => {
    const fixedClock = { now: () => Date.UTC(2026, 0, 2, 12, 0, 0) };
    expect(currentEpochMs(fixedClock)).toBe(Date.UTC(2026, 0, 2, 12, 0, 0));
    expect(normalizeRfc3339(Date.UTC(2026, 0, 2, 12, 0, 0))).toBe(
      "2026-01-02T12:00:00.000Z",
    );
    expect(normalizeRfc3339("2026-01-02T12:00:00Z")).toBe(
      "2026-01-02T12:00:00.000Z",
    );
    expect(normalizeRfc3339("not-a-date")).toBeNull();
    expect(formatTimestamp(undefined)).toBe("—");
    expect(formatTimestamp(Number.NaN)).toBe("—");
    expect(formatTimestamp(Date.UTC(2026, 0, 2, 12, 0, 0))).toContain("2026");
    expect(formatRelative(Date.UTC(2026, 0, 2, 11, 55, 0), fixedClock)).toBe(
      "5 minutes ago",
    );
    expect(formatDate(null)).toBe("—");
    expect(formatDate("2026-01-02T12:00:00Z")).toContain("2026");
    expect(formatDateTime("")).toBe("—");
  });

  test("shortId truncates long identifiers cleanly", () => {
    expect(shortId("short")).toBe("short");
    expect(shortId("12345678-aaaa-bbbb-cccc-999999")).toBe("12345678…999999");
  });
});
