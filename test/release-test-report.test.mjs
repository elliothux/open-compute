import assert from "node:assert/strict";
import { mkdir, mkdtemp, readFile, rm } from "node:fs/promises";
import { join } from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";
import {
  gateEvidence,
  releaseTestReport,
} from "../scripts/release-test-report.ts";
import {
  createReleaseEvidence,
  writeJson,
} from "./fixtures/release-evidence.mjs";

const identity = {
  version: "1.2.3",
  revision: "a".repeat(40),
  workerd: "v1.20260830.1",
  workerdLockSha256: "b".repeat(64),
};
const digest = "c".repeat(64);

test("release report requires one workspace coverage pass and all supported native packages", async () => {
  const workflow = await readFile(
    new URL("../.github/workflows/release.yml", import.meta.url),
    "utf8",
  );
  assert.doesNotMatch(workflow, /\n  integration:/);
  assert.equal(workflow.match(/run: .*test\/coverage\.sh --shard/g)?.length, 1);
  assert.deepEqual(gateEvidence, [
    "coverage-shard-1",
    "coverage-shard-2",
    "coverage-shard-3",
    "coverage-shard-4",
    "coverage-shard-5",
    "coverage-shard-6",
    "package-gate-darwin-arm64",
    "package-gate-linux-arm64",
    "package-gate-linux-x64",
    "package-gate-windows-x64",
  ]);
});

test("release report publishes selected metrics and escaped case names; rejects stale, incomplete or failed qualification", async () => {
  await mkdir(new URL("../.temp/release-report-tests/", import.meta.url), {
    recursive: true,
  });
  const directory = await mkdtemp(
    fileURLToPath(
      new URL("../.temp/release-report-tests/run-", import.meta.url),
    ),
  );
  await createReleaseEvidence(directory, identity, digest);
  const gatePath = join(directory, "coverage-shard-1/report.json");
  const gate = JSON.parse(await readFile(gatePath, "utf8"));
  gate.results[0].targets[0].cases = ['<img src=x onerror="throw 1">'];
  gate.targets.push("open-compute-service.bin.ocd");
  gate.results[0].targets.push({
    target: "open-compute-service.bin.ocd",
    exit_code: 0,
    seconds: 0,
    cases: [],
    cases_passed: 0,
  });
  await writeJson(gatePath, gate);
  const rendered = await releaseTestReport(directory, identity, digest);
  assert.match(rendered.html, /open-compute/);
  assert.match(rendered.html, /&lt;img src=x onerror=&quot;throw 1&quot;&gt;/);
  assert.doesNotMatch(
    rendered.html,
    /<img src=x|<script|https?:\/\/[^" ]+\.js/,
  );
  for (const value of [rendered.json, rendered.html]) {
    assert.doesNotMatch(
      value,
      /not-for-publication-canary|private.example|private\/host/,
    );
  }
  const report = JSON.parse(rendered.json);
  assert.equal(report.gates.length, 10);
  assert.match(
    rendered.html,
    /Native release targets<\/small><strong>4<\/strong><small>macOS arm64 · Linux arm64 \/ x64 · Windows x64<\/small>/,
  );
  assert.deepEqual(
    report.gates
      .find((entry) => entry.label === "coverage-shard-1")
      .targets.at(-1).cases,
    [],
  );
  assert.equal(report.installs.length, 10);
  assert.equal(report.stress.runs.length, 5);
  const fourthPath = join(directory, "coverage-shard-4/report.json");
  const fourth = JSON.parse(await readFile(fourthPath, "utf8"));
  await rm(fourthPath);
  await assert.rejects(
    releaseTestReport(directory, identity, digest),
    /single Gate report/,
  );
  await writeJson(fourthPath, fourth);
  const oldRevision = gate.revision;
  gate.revision = "f".repeat(40);
  await writeJson(gatePath, gate);
  await assert.rejects(
    releaseTestReport(directory, identity, digest),
    /revision/,
  );
  gate.revision = oldRevision;
  gate.results[0].targets[0].cases_passed = 0;
  await writeJson(gatePath, gate);
  await assert.rejects(
    releaseTestReport(directory, identity, digest),
    /all cases/,
  );
  const cases = gate.results[0].targets[0].cases;
  gate.results[0].targets[0].cases = [];
  gate.results[0].targets[0].cases_passed = 0;
  gate.test_cases = 0;
  gate.test_cases_passed = 0;
  await writeJson(gatePath, gate);
  await assert.rejects(
    releaseTestReport(directory, identity, digest),
    /case count/,
  );
  gate.results[0].targets[0].cases = cases;
  gate.results[0].targets[0].cases_passed = 1;
  gate.test_cases = 1;
  gate.test_cases_passed = 1;
  await writeJson(gatePath, gate);
  const stressPath = join(directory, "stress-qualification/qualification.json");
  const stress = JSON.parse(await readFile(stressPath, "utf8"));
  assert.equal(report.stress.budgetSeconds, 2400);
  assert.equal(report.stress.seconds, 1440);
  assert.doesNotMatch(rendered.html, /soak duration: one hour/);
  for (const seconds of [2401]) {
    stress.seconds = seconds;
    await writeJson(stressPath, stress);
    await assert.rejects(
      releaseTestReport(directory, identity, digest),
      /stress budget/,
    );
  }
  stress.seconds = 0;
  await writeJson(stressPath, stress);
  await assert.rejects(
    releaseTestReport(directory, identity, digest),
    /stage durations/,
  );
  stress.seconds = 1409.75;
  await writeJson(stressPath, stress);
  await assert.rejects(
    releaseTestReport(directory, identity, digest),
    /stage durations/,
  );
  stress.seconds = 1440;
  stress.runs.at(-1).soak.events.at(-1).elapsed_sec = 599;
  await writeJson(stressPath, stress);
  await assert.rejects(
    releaseTestReport(directory, identity, digest),
    /minimum 10-minute restart-recovery soak/,
  );
  stress.runs.at(-1).soak.events.at(-1).elapsed_sec = 600;
  stress.runs[3].seconds = 659;
  await writeJson(stressPath, stress);
  await assert.rejects(
    releaseTestReport(directory, identity, digest),
    /peak load steps/,
  );
  stress.runs[3].seconds = 720;
  stress.runs.at(-1).scale = 0.1;
  await writeJson(stressPath, stress);
  await assert.rejects(
    releaseTestReport(directory, identity, digest),
    /full profile/,
  );
  stress.runs.at(-1).scale = 1;
  stress.runs.at(-1).soak.container_restarts_injected = 2;
  await writeJson(stressPath, stress);
  await assert.rejects(
    releaseTestReport(directory, identity, digest),
    /verified restart/,
  );
  stress.runs.at(-1).soak.container_restarts_injected = 3;
  stress.runs[1].stacks.http.samples = 0;
  await writeJson(stressPath, stress);
  await assert.rejects(
    releaseTestReport(directory, identity, digest),
    /measured SLO/,
  );
  await rm(join(directory, "package-gate-linux-arm64/report.json"));
  await assert.rejects(
    releaseTestReport(directory, identity, digest),
    /single Gate report/,
  );
  await rm(directory, { recursive: true });
});
