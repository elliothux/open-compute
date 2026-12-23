import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { createHash } from "node:crypto";
import { existsSync } from "node:fs";
import {
  chmod,
  mkdir,
  mkdtemp,
  readFile,
  rm,
  stat,
  symlink,
  writeFile,
} from "node:fs/promises";
import { delimiter, join } from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";

const repository = fileURLToPath(new URL("../", import.meta.url));
const script = join(repository, "scripts/prepare-browser.ts");

function pythonCommand() {
  for (const candidate of ["python3", "python"]) {
    const probe = spawnSync(candidate, ["-c", ""], {
      encoding: "utf8",
      timeout: 5_000,
    });
    if (!probe.error && probe.status === 0) return candidate;
  }
  return "python3";
}

function bashCommand() {
  if (process.platform === "win32") {
    const gitBash = "C:\\Program Files\\Git\\bin\\bash.exe";
    if (existsSync(gitBash)) return gitBash;
  }
  return "bash";
}

function buildWindowsBrowserFixture(outputPath) {
  const csc = join(
    process.env.SystemRoot ?? "C:\\Windows",
    "Microsoft.NET\\Framework64\\v4.0.30319\\csc.exe",
  );
  const sourcePath = `${outputPath}.cs`;
  const compile = spawnSync(
    csc,
    ["/nologo", `/out:${outputPath}`, sourcePath],
    {
      encoding: "utf8",
      timeout: 15_000,
    },
  );
  return { compile };
}

test("CI browser AppArmor authorization and always cleanup preserve failure propagation", async () => {
  const checks = spawnSync(
    pythonCommand(),
    [
      "-I",
      "-B",
      "-m",
      "unittest",
      "discover",
      "-s",
      join(repository, "test/browser-apparmor"),
    ],
    { cwd: repository, encoding: "utf8", timeout: 10_000 },
  );
  assert.equal(checks.error, undefined);
  assert.equal(checks.status, 0, checks.stdout + checks.stderr);
  const parsed = spawnSync(
    "bun",
    [
      "-e",
      "console.log(JSON.stringify(Bun.YAML.parse(await Bun.file(process.argv[1]).text())))",
      join(repository, ".github/workflows/release.yml"),
    ],
    { cwd: repository, encoding: "utf8", timeout: 10_000 },
  );
  assert.equal(parsed.error, undefined);
  assert.equal(parsed.status, 0, parsed.stderr);
  const workflow = JSON.parse(parsed.stdout);
  for (const name of ["coverage-shards"]) {
    const steps = workflow.jobs[name].steps;
    const index = steps.findIndex(
      (step) => step.name === "Release the CI browser AppArmor profile",
    );
    assert.ok(index > 0);
    assert.equal(steps[index].if, "always()");
    assert.match(
      steps[index].run,
      /python3 scripts\/ci-browser-apparmor\.py remove/,
    );
    assert.match(
      steps[index].run,
      /"\$OPEN_COMPUTE_CI_BROWSER_APPARMOR_EXECUTABLE"/,
    );
    assert.ok(
      steps
        .slice(0, index)
        .some((step) => step.run?.includes("./test/coverage.sh")),
    );
    assert.ok(
      steps
        .slice(index + 1)
        .some((step) => step.uses?.startsWith("actions/upload-artifact@")),
    );
  }
});

test("browser preparation retains bounded stderr and precise early-exit evidence", async () => {
  const purpose = join(repository, ".temp/browser-preparation-tests");
  await mkdir(purpose, { recursive: true });
  const root = await mkdtemp(join(purpose, "early-exit-"));
  const retained = [];
  let passed = false;
  try {
    const cases =
      process.platform === "win32"
        ? [
            [
              "exit",
              `using System; class Program { static int Main() { Console.Error.Write(new string('x', 20000) + "native failure"); return 23; } }\n`,
              { exitCode: 23, signal: null, spawnError: null },
            ],
            [
              "signal",
              `using System; using System.Diagnostics; class Program { static int Main() { var p = Process.Start(new ProcessStartInfo(${JSON.stringify(process.execPath)}, "-e \\"process.kill(process.pid, 'SIGTERM')\\"") { UseShellExecute = false }); p.WaitForExit(); return p.ExitCode; } }\n`,
              { exitCode: 1, signal: null, spawnError: null },
            ],
            [
              "spawn",
              "#!/nonexistent/browser-interpreter\n# \0inspector.html\0\n",
              { exitCode: null, signal: null, spawnError: "ENOENT" },
            ],
          ]
        : [
            [
              "exit",
              `#!${process.execPath}\n// \0inspector.html\0\nprocess.stderr.write("x".repeat(20000) + "native failure"); process.exit(23);\n`,
              { exitCode: 23, signal: null, spawnError: null },
            ],
            [
              "signal",
              `#!${process.execPath}\n// \0inspector.html\0\nprocess.kill(process.pid, "SIGTERM");\n`,
              { exitCode: null, signal: "SIGTERM", spawnError: null },
            ],
            [
              "spawn",
              "#!/nonexistent/browser-interpreter\n# \0inspector.html\0\n",
              { exitCode: null, signal: null, spawnError: "ENOENT" },
            ],
          ];
    for (const [name, program, expected] of cases) {
      const input = join(root, name);
      await mkdir(input);
      const source = join(
        input,
        process.platform === "win32" && name !== "spawn"
          ? "chrome-headless-shell.exe"
          : "chrome-headless-shell",
      );
      if (process.platform === "win32" && name !== "spawn") {
        await writeFile(`${source}.cs`, program);
        const { compile } = buildWindowsBrowserFixture(source);
        assert.equal(compile.error, undefined);
        assert.equal(compile.status, 0, compile.stdout + compile.stderr);
        const exeBytes = Buffer.concat([
          await readFile(source),
          Buffer.from("\0inspector.html\0"),
        ]);
        await writeFile(source, exeBytes);
        await rm(`${source}.cs`);
      } else {
        await writeFile(source, program, { mode: 0o700 });
      }
      const sourceBytes = await readFile(source);
      const result = spawnSync(
        process.execPath,
        [script, "--source", source, "--dest", join(root, `prepared-${name}`)],
        { cwd: repository, encoding: "utf8", timeout: 10_000 },
      );
      assert.equal(result.error, undefined);
      assert.notEqual(result.status, 0);
      assert.match(result.stderr, /native browser readiness failed/);
      assert.doesNotMatch(result.stdout, /OPEN_COMPUTE_TEST_BROWSER=/);
      const evidence = result.stderr.match(
        /Browser preparation evidence retained: (.+)/,
      )?.[1];
      assert.ok(evidence);
      retained.push(evidence);
      const report = JSON.parse(await readFile(join(evidence, "result.json")));
      assert.equal(report.successful, false);
      assert.equal(report.finished, true);
      assert.equal(report.readinessFailure, "process-exited");
      assert.equal(
        report.binarySha256,
        createHash("sha256").update(sourceBytes).digest("hex"),
      );
      for (const [key, value] of Object.entries(expected))
        assert.equal(report[key], value);
      const stderr = await readFile(join(evidence, "stderr.log"), "utf8");
      assert.ok(stderr.length <= 16384);
      if (process.platform !== "win32") {
        for (const name of ["result.json", "stderr.log"])
          assert.equal((await stat(join(evidence, name))).mode & 0o777, 0o600);
      }
      if (name === "exit") assert.ok(stderr.endsWith("native failure"));
      else assert.equal(stderr, "");
    }
    const workflow = (
      await readFile(join(repository, ".github/workflows/release.yml"), "utf8")
    ).replaceAll("\r\n", "\n");
    for (const job of ["coverage-shards"]) {
      const body = workflow
        .split(`\n  ${job}:\n`)[1]
        .split(/\n  [a-z][\w-]*:\n/)[0];
      assert.match(body, /if: always\(\)/);
      for (const file of ["result.json", "stderr.log"])
        assert.ok(body.includes(`.temp/browser-preparation/run-*/${file}`));
      assert.ok(!body.includes(".temp/browser-fixture-"));
    }
    passed = true;
  } finally {
    if (passed) {
      for (const path of retained) await rm(path, { recursive: true });
      await rm(root, { recursive: true });
    }
  }
});

test("browser preparation rejects unsafe inputs and never overwrites an installation", async () => {
  const purpose = join(repository, ".temp/browser-preparation-tests");
  await mkdir(purpose, { recursive: true });
  const root = await mkdtemp(join(purpose, "inputs-"));
  let passed = false;
  try {
    const source = join(root, "chrome-headless-shell");
    const destination = join(root, "prepared");
    await writeFile(source, Buffer.from("\0inspector.html\0"), { mode: 0o700 });
    await mkdir(destination);
    const sentinel = join(destination, "sentinel");
    await writeFile(sentinel, "existing installation");
    for (const arguments_ of [
      [],
      ["--source", "relative", "--dest", destination],
      ["--source", source, "--dest", destination, "--download"],
      ["--source", source, "--dest", destination],
    ]) {
      const result = spawnSync(process.execPath, [script, ...arguments_], {
        cwd: repository,
        encoding: "utf8",
        timeout: 10_000,
      });
      assert.equal(result.error, undefined);
      assert.notEqual(result.status, 0);
      assert.equal(await readFile(sentinel, "utf8"), "existing installation");
    }
    // Native Linux ELF strings include the HTTP /devtools/ prefix.
    await writeFile(source, Buffer.from("\0/devtools/inspector.html\0"));
    const prefixed = spawnSync(
      process.execPath,
      [script, "--source", source, "--dest", destination],
      { cwd: repository, encoding: "utf8", timeout: 10_000 },
    );
    assert.equal(prefixed.error, undefined);
    assert.match(prefixed.stderr, /destination already exists/);
    assert.equal(await readFile(sentinel, "utf8"), "existing installation");
    let result;
    if (process.platform !== "win32") {
      await chmod(source, 0o777);
      result = spawnSync(
        process.execPath,
        [script, "--source", source, "--dest", join(root, "unsafe")],
        { cwd: repository, encoding: "utf8", timeout: 10_000 },
      );
      assert.equal(result.error, undefined);
      assert.match(result.stderr, /unsafe browser executable/);
      await chmod(source, 0o700);
    }
    const alias = join(root, "alias");
    await symlink(source, alias);
    result = spawnSync(
      process.execPath,
      [script, "--source", alias, "--dest", join(root, "symlink")],
      { cwd: repository, encoding: "utf8", timeout: 10_000 },
    );
    assert.equal(result.error, undefined);
    assert.match(result.stderr, /without symlinks/);
    passed = true;
  } finally {
    if (passed) await rm(root, { recursive: true });
  }
});

test("CI browser preparation verifies the archive before invoking the native preparer", async () => {
  const purpose = join(repository, ".temp/browser-preparation-tests");
  await mkdir(purpose, { recursive: true });
  const root = await mkdtemp(join(purpose, "ci-"));
  let passed = false;
  try {
    const action = (
      await readFile(
        join(repository, ".github/actions/setup-open-compute/action.yml"),
        "utf8",
      )
    ).replaceAll("\r\n", "\n");
    const body = action
      .split("- name: Download and verify chrome-headless-shell fixture")[1]
      .split("run: |\n")[1]
      .split("\n")
      .map((line) => line.replace(/^ {8}/, ""))
      .join("\n");
    await mkdir(join(root, "test"));
    await mkdir(join(root, "bin"));
    const archive = Buffer.from("verified fixture archive");
    await writeFile(join(root, "input"), archive);
    await writeFile(
      join(root, "test/browser-fixture.lock.json"),
      JSON.stringify({
        targets: {
          "darwin-arm64": {
            platform: "mac-arm64",
            url: "https://fixture.invalid/headless.zip",
            sha256: createHash("sha256").update(archive).digest("hex"),
          },
          "linux-x64": {
            platform: "linux64",
            url: "https://fixture.invalid/headless.zip",
            sha256: createHash("sha256").update(archive).digest("hex"),
          },
          "linux-arm64": {
            platform: "linux-arm64",
            url: "https://fixture.invalid/headless.zip",
            sha256: createHash("sha256").update(archive).digest("hex"),
          },
        },
      }),
    );
    const bash = bashCommand();
    const hasTool = (name) =>
      spawnSync(bash, ["-c", `command -v ${name}`], {
        encoding: "utf8",
      }).status === 0;
    const commands = {
      uname:
        'if [ "$1" = -s ]; then echo "$FIXTURE_OS"; else echo "$FIXTURE_ARCH"; fi',
      curl: 'test "$5" = https://fixture.invalid/headless.zip && cp "$PWD/input" "$4"',
      unzip:
        'mkdir -p "$4/chrome-headless-shell-$FIXTURE_PLATFORM"; touch "$4/chrome-headless-shell-$FIXTURE_PLATFORM/chrome-headless-shell"',
      python3:
        'test "$#" = 3 && test "$1" = scripts/ci-browser-apparmor.py && test "$2" = allow; printf "%s" "$3" > "$PWD/policy-check"; if [ "$FIXTURE_OS" = Linux ]; then echo "OPEN_COMPUTE_CI_BROWSER_APPARMOR_EXECUTABLE=$3"; fi',
      bun: 'test "$1" = scripts/prepare-browser.ts && test -f "$3" && test "$4" = --dest && test "$(cat "$PWD/policy-check")" = "$5/chrome-headless-shell" && echo "OPEN_COMPUTE_TEST_BROWSER=$5/chrome-headless-shell"',
      ...(hasTool("jq")
        ? {}
        : {
            jq: `node -e '
const fs = require("node:fs");
const [target, query, file] = process.argv.slice(1);
const data = JSON.parse(fs.readFileSync(file, "utf8"));
const field = query.match(/^\\.targets\\[\\$target\\]\\.([a-z0-9]+)$/)?.[1];
if (!field) process.exit(2);
const value = data.targets?.[target]?.[field];
if (value === undefined) process.exit(1);
console.log(value);
' "$4" "$5" "$6"`,
          }),
      ...(hasTool("shasum")
        ? {}
        : {
            shasum:
              'test "$1" = -a && test "$2" = 256 && shift 2 && exec sha256sum "$@"',
          }),
    };
    for (const [name, command] of Object.entries(commands))
      await writeFile(
        join(root, "bin", name),
        `#!/bin/sh\nset -eu\n${command}\n`,
        {
          mode: 0o700,
        },
      );
    const environment = join(root, "environment");
    const run = (os, arch, platform) =>
      spawnSync(
        bashCommand(),
        ["-c", `export PATH="$PWD/bin:$PATH"\n${body}`],
        {
          cwd: root,
          env: {
            ...process.env,
            PATH: `${join(root, "bin")}${delimiter}${process.env.PATH}`,
            GITHUB_ENV: environment,
            FIXTURE_OS: os,
            FIXTURE_ARCH: arch,
            FIXTURE_PLATFORM: platform,
          },
          encoding: "utf8",
          timeout: 10_000,
        },
      );
    const unsupported = run("Darwin", "x86_64", "mac-x64");
    assert.equal(unsupported.error, undefined);
    assert.equal(unsupported.status, 1);
    assert.match(
      unsupported.stderr,
      /This CI fixture requires an explicitly pinned host target/,
    );
    await assert.rejects(readFile(environment), { code: "ENOENT" });
    for (const host of [
      ["Darwin", "arm64", "mac-arm64"],
      ["Linux", "x86_64", "linux64"],
      ["Linux", "aarch64", "linux-arm64"],
    ]) {
      await writeFile(join(root, "input"), archive);
      const valid = run(...host);
      assert.equal(valid.error, undefined);
      assert.equal(valid.status, 0, valid.stderr);
      const prepared = await readFile(environment, "utf8");
      assert.match(
        prepared,
        /OPEN_COMPUTE_TEST_BROWSER=.*\/prepared\/chrome-headless-shell/,
      );
      await writeFile(join(root, "input"), "corrupt archive");
      const corrupt = run(...host);
      assert.equal(corrupt.error, undefined);
      assert.notEqual(corrupt.status, 0);
      assert.equal(await readFile(environment, "utf8"), prepared);
    }
    passed = true;
  } finally {
    if (passed) await rm(root, { recursive: true });
  }
});
