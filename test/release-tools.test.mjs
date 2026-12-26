import assert from "node:assert/strict";
import { execFile } from "node:child_process";
import {
  link,
  lstat,
  mkdir,
  mkdtemp,
  readdir,
  readFile,
  rm,
  stat,
  symlink,
  truncate,
  writeFile,
} from "node:fs/promises";
import { createRequire } from "node:module";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { test } from "node:test";
import { fileURLToPath } from "node:url";
import { promisify } from "node:util";
import {
  assembleRelease,
  parseSdkPackageReport,
  releaseTargets,
  repositoryReleaseIdentity,
  stableVersionFromTag,
  verifyPackageArtifact,
  workspaceVersion,
} from "../scripts/assemble-release.ts";
import { loadCaddyPin, prepareCaddy } from "../scripts/caddy-archive.ts";
import {
  checkGlibcBaseline,
  elfLinkage,
  LINUX_GLIBC_BASELINE,
} from "../scripts/glibc-baseline.ts";
import { verifyReleaseExecutable } from "../scripts/verify-release-executable.ts";
import { verifyReleasePackage } from "../scripts/verify-release-package.ts";
import {
  absoluteDestination,
  cargoTargetDirectory,
  hostTarget,
  loadPin,
  prepareWorkerd,
  sha256,
  sourceArguments,
  targetExecutableName,
} from "../scripts/workerd-archive.ts";
import { createReleaseEvidence } from "./fixtures/release-evidence.mjs";

const execFileAsync = promisify(execFile);
const installerPath = fileURLToPath(
  new URL("../scripts/install.sh", import.meta.url),
);
const releaseWorkflowPath = fileURLToPath(
  new URL("../.github/workflows/release.yml", import.meta.url),
);
const recoveryWorkflowPath = fileURLToPath(
  new URL("../.github/workflows/release-recovery.yml", import.meta.url),
);
const ciWorkflowPath = fileURLToPath(
  new URL("../.github/workflows/ci.yml", import.meta.url),
);
const dryRunWorkflowPath = fileURLToPath(
  new URL("../.github/workflows/release-dry-run.yml", import.meta.url),
);
const localDryRunPath = fileURLToPath(
  new URL("../scripts/release-dry-run.sh", import.meta.url),
);
const localDryRunDockerfilePath = fileURLToPath(
  new URL("./release-dry-run/Dockerfile", import.meta.url),
);
const cargoConfigPath = fileURLToPath(
  new URL("../.cargo/config.toml", import.meta.url),
);

async function writeTestCommand(directory, name, source) {
  await writeFile(join(directory, name), source, { mode: 0o755 });
}

async function parseWorkflow(path) {
  const { stdout } = await execFileAsync("bun", [
    "-e",
    "console.log(JSON.stringify(Bun.YAML.parse(await Bun.file(process.argv[1]).text())))",
    path,
  ]);
  return JSON.parse(stdout);
}

test("the macOS signing dry run cannot trigger a public release", async () => {
  const workflow = await parseWorkflow(
    fileURLToPath(
      new URL(
        "../.github/workflows/macos-signing-dry-run.yml",
        import.meta.url,
      ),
    ),
  );
  const release = await parseWorkflow(releaseWorkflowPath);
  const [tag] = workflow.on.push.tags;
  assert.deepEqual(workflow.on, { push: { tags: ["v0.0.0-p25-dry-run.*"] } });
  assert.ok(release.on.push.tags.includes(`!${tag}`));
  assert.deepEqual(workflow.permissions, { contents: "read", actions: "read" });
  assert.deepEqual(
    Object.entries(workflow.jobs)
      .filter(([, job]) => job.environment)
      .map(([name, job]) => [name, job.environment]),
    [["sign-macos", "apple-signing"]],
  );
  assert.equal(workflow.jobs.verify.needs, "sign-macos");
  assert.doesNotMatch(JSON.stringify(workflow.jobs.verify), /\bsecrets\./);
});

test("CI and release workflow YAML, dependencies and Bash commands remain valid without schedules", async () => {
  for (const name of await readdir(
    new URL("../.github/workflows/", import.meta.url),
  )) {
    if (!name.endsWith(".yml")) continue;
    const workflow = await parseWorkflow(
      fileURLToPath(new URL(`../.github/workflows/${name}`, import.meta.url)),
    );
    assert.equal(workflow.on.schedule, undefined, name);
    for (const [id, job] of Object.entries(workflow.jobs)) {
      for (const need of [job.needs ?? []].flat())
        assert.ok(workflow.jobs[need], `${name}: ${id} needs ${need}`);
      for (const step of job.steps ?? []) {
        if (step.run && (!step.shell || step.shell.startsWith("bash")))
          await execFileAsync("bash", ["-n", "-c", step.run]);
      }
    }
  }
});

test("affected product command preserves unions through egress and isolated Containers wrappers", async () => {
  const workflow = await parseWorkflow(ciWorkflowPath);
  const ci = await readFile(ciWorkflowPath, "utf8");
  assert.doesNotMatch(
    ci,
    /gate\.py --workspace|test\/coverage\.sh|scripts\/package-release\.sh|packages\/sdk\/scripts\/inspect-package\.ts|install-upgrade-fixture/,
  );
  const release = await parseWorkflow(releaseWorkflowPath);
  for (const name of [
    "coverage",
    "package",
    "install-lifecycle",
    "sdk-package",
    "stress",
    "gateway-caddy-module",
    "ai-search-qualification",
    "s3-provider-qualification",
  ])
    assert.ok(release.jobs.assemble.needs.includes(name), name);
  const step = workflow.jobs["product-gates"].steps.find(
    (entry) => entry.name === "Run affected product Gates",
  );
  const root = await mkdtemp(join(tmpdir(), "oc-ci-products-"));
  try {
    await mkdir(join(root, "test/containers-fixture"), { recursive: true });
    const recorder = `#!${process.execPath}
require('node:fs').appendFileSync(process.env.CI_COMMAND_LOG, JSON.stringify({name: require('node:path').basename(process.argv[1]), args: process.argv.slice(2), sudo: process.env.OPEN_COMPUTE_EGRESS_FIXTURE_ALLOW_SUDO}) + '\\n');
`;
    for (const name of [
      "test/gate.py",
      "test/test-p0-2-egress-linux.sh",
      "cargo",
    ])
      await writeTestCommand(root, name, recorder);
    await writeTestCommand(
      root,
      "test/containers-fixture/with-ci-linux-engine.sh",
      `#!/bin/bash
set -eu
while [[ "$1" != --command ]]; do shift; done
shift
exec env -i PATH="$PATH" CI_COMMAND_LOG="$CI_COMMAND_LOG" "$@"
`,
    );
    for (const targets of [
      "r2 contract",
      "workers contract",
      "containers contract",
      "workers containers contract",
    ]) {
      const log = join(root, "commands.jsonl");
      await writeFile(log, "");
      await execFileAsync(
        "bash",
        [
          "-c",
          step.run.replace(
            "${{ steps.container-images.outputs.directory }}",
            join(root, "images"),
          ),
        ],
        {
          cwd: root,
          env: {
            PATH: `${root}:${process.env.PATH}`,
            GATE_TARGETS: targets,
            CI_COMMAND_LOG: log,
          },
        },
      );
      const calls = (await readFile(log, "utf8"))
        .trim()
        .split("\n")
        .map(JSON.parse);
      assert.equal(calls.length, targets.includes("containers") ? 2 : 1);
      if (calls.length === 2)
        assert.deepEqual(calls[0].args, [
          "build",
          "--locked",
          "-p",
          "open-compute-service",
          "--bin",
          "ocd",
          "--features",
          "test-support",
        ]);
      assert.deepEqual(calls.at(-1), {
        name: targets.includes("workers")
          ? "test-p0-2-egress-linux.sh"
          : "gate.py",
        args: [...targets.split(" "), "--keep-going", "--jobs", "2"],
        ...(targets.includes("workers") ? { sudo: "1" } : {}),
      });
    }
  } finally {
    await rm(root, { recursive: true, force: true });
  }
});

async function writeTargetCommands(directory) {
  await writeTestCommand(
    directory,
    "id",
    '#!/bin/sh\ncase "$1" in\n  -u) printf \'%s\\n\' "${OPEN_COMPUTE_TEST_UID:-1000}" ;;\n  -P) printf \'test:*:1000:1000::0:0:Test:%s:/bin/sh\\n\' "${OPEN_COMPUTE_TEST_USER_HOME:-$HOME}" ;;\n  *) exit 2 ;;\nesac\n',
  );
  await writeTestCommand(
    directory,
    "getent",
    '#!/bin/sh\n[ "$1" = "passwd" ] || exit 2\nprintf \'test:x:%s:1000:Test:%s:/bin/sh\\n\' "$2" "${OPEN_COMPUTE_TEST_USER_HOME:-$HOME}"\n',
  );
  await writeTestCommand(
    directory,
    "stat",
    '#!/bin/sh\nif { [ "$1" = "-f" ] && [ "$2" = "%Lp" ]; } || { [ "$1" = "-c" ] && [ "$2" = "%a" ]; }; then printf "700\\n"; else exec /usr/bin/stat "$@"; fi\n',
  );
  await writeTestCommand(
    directory,
    "uname",
    `#!/bin/sh
case "$1" in
  -s) printf '%s\n' "$OPEN_COMPUTE_TEST_OS" ;;
  -m) printf '%s\n' "$OPEN_COMPUTE_TEST_ARCH" ;;
  *) exit 2 ;;
esac
`,
  );
  await writeTestCommand(directory, "sync", "#!/bin/sh\nexit 0\n");
}

test("build inputs require an explicit release asset source and a pinned supported host", async () => {
  assert.equal(
    sourceArguments(["--dest", "/tmp/new", "--archive", "/tmp/pin.gz"]).archive,
    "/tmp/pin.gz",
  );
  assert.equal(
    sourceArguments(["--dest", "/tmp/new", "--download"]).download,
    true,
  );
  assert.equal(sourceArguments(["--dest", "/tmp/new"]).archive, undefined);
  for (const args of [
    [],
    ["--dest", "/tmp/new", "--archive"],
    ["--dest", "relative", "--download"],
    ["--dest", "/tmp/new", "--archive", "/tmp/pin.gz", "--download"],
    ["--dest", "/tmp/new", "--download", "--download"],
  ]) {
    assert.throws(() => sourceArguments(args));
  }
  const pin = await loadPin();
  assert.equal(pin.target, hostTarget());
  assert.match(pin.archiveSha256, /^[a-f0-9]{64}$/);
  assert.match(
    pin.archiveUrl,
    /^https:\/\/github\.com\/elliothux\/workerd\/releases\/download\//,
  );
  assert.match(
    (await loadCaddyPin()).archiveUrl,
    /^https:\/\/github\.com\/elliothux\/open-compute-caddy\/releases\/download\//,
  );
  const directory = await mkdtemp(join(tmpdir(), "oc-explicit-runtime-"));
  try {
    await assert.rejects(
      prepareWorkerd(directory, undefined, false),
      /explicitly use --download/,
    );
    assert.deepEqual(await readdir(directory), []);
  } finally {
    await rm(directory, { recursive: true, force: true });
  }
});

test("destinations reject overwrite, traversal, and symlink ancestors", async () => {
  const root = await mkdtemp(join(tmpdir(), "oc-release-input-test-"));
  try {
    const winner = join(root, "winner");
    await writeFile(winner, "keep");
    await assert.rejects(absoluteDestination(winner));
    await assert.rejects(absoluteDestination("relative"));
    await assert.rejects(absoluteDestination("/"));
    await assert.rejects(absoluteDestination(join(root, "sub") + "/../escape"));
    await mkdir(join(root, "directory"));
    await symlink(join(root, "directory"), join(root, "alias"));
    await assert.rejects(absoluteDestination(join(root, "alias/new")));
    assert.equal(
      await absoluteDestination(join(root, "new")),
      join(root, "new"),
    );
    assert.equal(await readFile(winner, "utf8"), "keep");
  } finally {
    await rm(root, { recursive: true, force: true });
  }
});

test("release Cargo targets default locally and require an absolute non-root override", () => {
  assert.equal(
    cargoTargetDirectory(undefined),
    fileURLToPath(new URL("../target", import.meta.url)),
  );
  assert.equal(
    cargoTargetDirectory("/tmp/release-target"),
    "/tmp/release-target",
  );
  for (const path of ["relative", "/"])
    assert.throws(() => cargoTargetDirectory(path));
});

test("wrong archives fail without download, execution, or publication", async () => {
  const root = await mkdtemp(join(tmpdir(), "oc-release-hash-test-"));
  try {
    const archive = join(root, "wrong.gz");
    await writeFile(archive, "not a formal archive");
    await assert.rejects(prepareWorkerd(root, archive, false), /SHA-256/);
    await assert.rejects(prepareWorkerd(root, archive, true), /at most one/);
    await assert.rejects(prepareCaddy(root, archive, false), /SHA-256/);
    await assert.rejects(prepareCaddy(root, archive, true), /at most one/);
    await assert.rejects(readFile(join(root, "workerd")));
    await assert.rejects(readFile(join(root, "caddy")));
    assert.equal(
      sha256(Buffer.from("abc")),
      "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
    );
  } finally {
    await rm(root, { recursive: true, force: true });
  }
});

test("release tags are stable SemVer and match the workspace version", () => {
  assert.equal(stableVersionFromTag("v0.1.0"), "0.1.0");
  assert.equal(
    workspaceVersion(
      '[workspace]\n\n[workspace.package]\nversion = "12.3.4"\n\n[dependencies]\n',
    ),
    "12.3.4",
  );
  for (const tag of [
    "0.1.0",
    "v0.1",
    "v01.2.3",
    "v1.2.3-alpha.1",
    "v1.2.3+build",
  ]) {
    assert.throws(() => stableVersionFromTag(tag));
  }
});

test("release qualification and local Docker diagnostic keep their exact boundaries", async () => {
  const workflow = await readFile(releaseWorkflowPath, "utf8");
  const setup = await readFile(
    new URL(
      "../.github/actions/setup-open-compute/action.yml",
      import.meta.url,
    ),
    "utf8",
  );
  assert.doesNotMatch(
    setup,
    /mr-boxington|rust-cache-backend|MBX_|settings set|github-cache-mode/,
  );
  assert.match(
    setup,
    /name: Cache Cargo downloads[\s\S]*?key: \$\{\{ runner\.os \}\}-cargo-downloads-/,
  );
  const recovery = await readFile(recoveryWorkflowPath, "utf8");
  const ci = await readFile(ciWorkflowPath, "utf8");
  const localDryRun = await readFile(localDryRunPath, "utf8");
  const localDryRunDockerfile = await readFile(
    localDryRunDockerfilePath,
    "utf8",
  );
  const cargoConfig = await readFile(cargoConfigPath, "utf8");
  await assert.rejects(stat(dryRunWorkflowPath), { code: "ENOENT" });
  await execFileAsync("bash", ["-n", localDryRunPath]);
  assert.equal(
    cargoConfig,
    '[env]\nTESSERACT_RS_CACHE_DIR = { value = "share/xberg-tesseract-cache", relative = true, force = true }\n' +
      "# SQLite's default memory statistics take a process-wide mutex on every\n" +
      "# allocation; parallel connections parsing the control schema serialize on it.\n" +
      'LIBSQLITE3_FLAGS = "-DSQLITE_DEFAULT_MEMSTATUS=0"\n' +
      "\n" +
      "[target.x86_64-pc-windows-msvc]\n" +
      'rustflags = ["-C", "target-feature=+crt-static"]\n',
  );
  assert.match(
    workflow,
    /  failfast:\n    runs-on: ubuntu-24\.04\n    environment: release[\s\S]*?bun test\/conformance\/check\.ts --case baseline-identity[\s\S]*?node --test test\/release-tools\.test\.mjs[\s\S]*?npm whoami/,
  );
  assert.match(
    workflow,
    /release_head="\$\(git rev-parse refs\/remotes\/origin\/release\)"[\s\S]*?if \[ "\$GITHUB_SHA" != "\$release_head" \]/,
  );
  assert.doesNotMatch(workflow, /merge-base --is-ancestor "\$GITHUB_SHA"/);
  assert.doesNotMatch(workflow, /^cache-mode:/m);
  assert.match(
    workflow,
    /  coverage-shards:\n    needs: \[failfast, fixture-images\]\n/,
  );
  assert.match(
    workflow,
    /name: Collect Rust coverage shard[\s\S]*?OPEN_COMPUTE_COVERAGE_IMAGES:[\s\S]*?OPEN_COMPUTE_EGRESS_FIXTURE_ALLOW_SUDO: "1"[\s\S]*?run: \.\/test\/coverage\.sh --shard \$\{\{ matrix\.shard \}\}\/6 --jobs 2/,
  );
  assert.doesNotMatch(workflow, /\n  integration:/);
  assert.match(
    workflow,
    /  sdk-package:\n    # Build the SDK tarball once[\s\S]*?needs: failfast\n/,
  );
  assert.match(
    ci,
    /  failfast:\n    runs-on: ubuntu-24\.04[\s\S]*?Classify changed files[\s\S]*?bun test\/conformance\/check\.ts --case baseline-identity[\s\S]*?node --test test\/stress\.test\.mjs/,
  );
  assert.doesNotMatch(
    ci,
    /node --test[^\n]*test\/release-(?:tools|test-report)\.test\.mjs/,
  );
  for (const suite of ["core", "clippy", "production"]) {
    assert.match(ci, new RegExp(`- suite: ${suite}\\n`));
  }
  for (const command of [
    "./test/check-rust-clippy.sh",
    "cargo check --workspace --no-default-features",
    "cargo +1.100.1 check --workspace --all-targets",
    "./test/check-production.py",
  ]) {
    assert.equal(ci.split(command).length - 1, 1);
  }
  assert.match(
    workflow,
    /  s3-provider-qualification:\n[\s\S]*?environment: s3-provider-qualification[\s\S]*?OPEN_COMPUTE_TEST_R2_S3_ACCESS_KEY_ID: \$\{\{ secrets\.OPEN_COMPUTE_TEST_R2_S3_ACCESS_KEY_ID \}\}[\s\S]*?\.\/test\/gate\.py s3-provider-qualification --jobs 1/,
  );
  assert.doesNotMatch(
    ci,
    /\n  (?:s3-provider-qualification|ai-search-qualification|gateway-caddy-module):/,
  );
  assert.match(
    workflow,
    /Fetch locked crates for offline packaged-binary tests\n\s+run: cargo fetch --locked/,
  );
  assert.doesNotMatch(workflow, /v3-release-|actions\/cache\/save@/);
  const rustSetup = await readFile(
    new URL(
      "../.github/actions/setup-open-compute/action.yml",
      import.meta.url,
    ),
    "utf8",
  );
  assert.match(rustSetup, /toolchain: 1\.100\.1/);
  assert.doesNotMatch(
    workflow + ci + rustSetup + localDryRunDockerfile,
    /\bmbx\b|MBX_|mr-boxington/,
  );
  // Dependency artifacts come from one pinned rust-cache; failed builds never save half-built targets.
  assert.match(rustSetup, /uses: Swatinem\/rust-cache@v2\.9\.3/);
  assert.doesNotMatch(
    workflow + ci + rustSetup,
    /cache-on-failure|rust-cache-save/,
  );
  assert.match(
    workflow,
    /candidate="\$RUNNER_TEMP\/candidate\/ocd-\$RELEASE_TAG-\$RELEASE_TARGET"[\s\S]*?OPEN_COMPUTE_TEST_OCD="\$candidate"[\s\S]*?OPEN_COMPUTE_PACKAGE_GATE_USER_ROOT=1[\s\S]*?\.\/test\/gate\.py single-binary --jobs 1/,
  );
  assert.match(workflow, /path: \.temp\/release-target\/cargo-timings\//);
  assert.match(
    workflow,
    /name: package-gate-\$\{\{ matrix\.target \}\}[\s\S]*?\.temp\/dashboard-e2e[\s\S]*?\.temp\/dashboard-server[\s\S]*?apps\/dashboard\/test-results/,
  );
  const coverage = await readFile(
    new URL("./coverage.sh", import.meta.url),
    "utf8",
  );
  assert.match(coverage, /test-p0-2-egress-linux\.sh --workspace/);
  assert.match(coverage, /minimum_lines=90\.00/);
  assert.match(
    workflow,
    /  coverage-shards:\n[\s\S]*?CARGO_INCREMENTAL: "0"\n\s+CARGO_PROFILE_DEV_DEBUG: line-tables-only\n\s+CARGO_PROFILE_TEST_DEBUG: line-tables-only/,
  );
  assert.match(workflow, /browser-fixture: "true"/);
  assert.doesNotMatch(workflow, /test-p0-2-egress-linux\.sh workers --jobs 2/);
  for (const source of [workflow]) {
    assert.match(
      source,
      /uid_home="\$\(getent passwd "\$\(id -u\)" \| cut -d: -f6\)"[\s\S]*?OPEN_COMPUTE_OCD_BIN="\$candidate"[\s\S]*?OPEN_COMPUTE_DEV_PRODUCTION_SCOPE=1[\s\S]*?OPEN_COMPUTE_DEV_OCD_ROOT="\$uid_home\/\.open-compute"[\s\S]*?\.\/scripts\/dev-test\.sh run/,
    );
    assert.match(
      source,
      /apps\/dashboard\/scripts\/run-e2e\.sh \\\n\s+dashboard\.spec\.ts lifecycle\.spec\.ts \\\n\s+--grep 'sign in survives page reload within the same tab\|Worker create, detail, and deletion use the browser SDK'/,
    );
    assert.doesNotMatch(source, /bun run test:dashboard:e2e/);
    assert.match(
      source,
      /server_evidence="\$GITHUB_WORKSPACE\/\.temp\/dashboard-server"/,
    );
    assert.match(source, /OPEN_COMPUTE_DEV_STATE_DIR="\$server_evidence"/);
  }

  assert.equal(
    localDryRun.match(/\.\/scripts\/package-release\.sh/g)?.length,
    1,
  );
  assert.equal(
    localDryRun.match(/\.\/test\/gate\.py single-binary --jobs 1/g)?.length,
    1,
  );
  assert.match(
    localDryRun,
    /OPEN_COMPUTE_CAFFEINATED=1[\s\S]*?exec \/usr\/bin\/caffeinate -is "\$0"/,
  );
  assert.match(
    localDryRun,
    /export RUSTFLAGS='-D warnings'[\s\S]*?export CARGO_NET_OFFLINE=true[\s\S]*?cargo fetch --locked --offline[\s\S]*?bun test\/conformance\/check\.ts --case baseline-identity[\s\S]*?node --test test\/release-tools\.test\.mjs/,
  );
  assert.match(
    localDryRun,
    /--archive "\$OPEN_COMPUTE_BUILD_WORKERD_ARCHIVE"[\s\S]*?report\.target !== "linux-arm64"[\s\S]*?report\.sha256 !== process\.env\.SHA256/,
  );
  assert.match(
    localDryRun,
    /OPEN_COMPUTE_TEST_OCD="\$destination"[\s\S]*?OPEN_COMPUTE_PACKAGE_GATE_USER_ROOT=1[\s\S]*?\.\/test\/gate\.py single-binary --jobs 1/,
  );
  assert.match(
    localDryRun,
    /OPEN_COMPUTE_OCD_BIN="\$destination"[\s\S]*?OPEN_COMPUTE_DEV_PRODUCTION_SCOPE=1[\s\S]*?OPEN_COMPUTE_DEV_OCD_ROOT="\$HOME\/\.open-compute"[\s\S]*?\.\/scripts\/dev-test\.sh run/,
  );
  assert.match(
    localDryRun,
    /apps\/dashboard\/scripts\/run-e2e\.sh \\\n+\s+dashboard\.spec\.ts lifecycle\.spec\.ts \\\n+\s+--grep 'sign in survives page reload within the same tab\|Worker create, detail, and deletion use the browser SDK'/,
  );
  assert.match(
    localDryRun,
    /docker run "\$\{container_args\[@\]\}" \\\n+\s+--network bridge[\s\S]*?--inside hydrate[\s\S]*?docker run "\$\{container_args\[@\]\}" \\\n+\s+--network none[\s\S]*?--inside qualify/,
  );
  assert.match(
    localDryRun,
    /--mount "type=bind,src=\$host_output,dst=\$container_output"[\s\S]*?OPEN_COMPUTE_RELEASE_DRY_RUN_OUTPUT=\$container_output/,
  );
  assert.match(
    localDryRun,
    /--iidfile "\$iid_file"[\s\S]*?grep -Eq '\^sha256:\[0-9a-f\]\{64\}\$' "\$iid_file"[\s\S]*?image_id=\$\(<"\$iid_file"\)/,
  );
  assert.equal(localDryRun.match(/"\$image_id"/g)?.length, 3);
  assert.match(
    localDryRun,
    /host_uid=\$\(id -u\)[\s\S]*?host_gid=\$\(id -g\)[\s\S]*?--user "\$host_uid:\$host_gid"[\s\S]*?src=\$passwd_file,dst=\/etc\/passwd,readonly[\s\S]*?uid=\$host_uid,gid=\$host_gid/,
  );
  assert.doesNotMatch(localDryRun, /CARGO_BUILD_JOBS|--user 1001:1001/);
  for (const option of [
    "--pull=never",
    "--read-only",
    "--cap-drop ALL",
    "--security-opt no-new-privileges",
  ]) {
    assert.match(localDryRun, new RegExp(option));
  }
  assert.doesNotMatch(
    localDryRun,
    /playwright install|docker\.sock|--privileged|--network host|npm publish|git (?:push|tag)/,
  );
  assert.match(
    localDryRun,
    /if \[ "\$phase" = hydrate \]; then[\s\S]*?prepare-workerd\.ts[^\n]*--download[\s\S]*?prepare-caddy\.ts[^\n]*--download[\s\S]*?return[\s\S]*?\[ "\$phase" = qualify \]/,
  );
  assert.doesNotMatch(localDryRun, /test -[nz] "\$\(git status/);
  assert.deepEqual(localDryRunDockerfile.match(/^FROM .*$/gm), [
    "FROM rust:1.100.1-bookworm@sha256:49b7b30d7c9511319995d1d5f6ad7a1859588064d6d8cb67dac487c548d71d86 AS rust",
    "FROM oven/bun:1.3.14@sha256:e10577f0db68676a7024391c6e5cb4b879ebd17188ab750cf10024a6d700e5c4 AS bun",
    "FROM node:26.8.1-bookworm-slim@sha256:367679cf9792759492a486e4aa4b421764d71a9546a6dae8aab81a99eb797b3e AS node",
    "FROM mcr.microsoft.com/playwright:v1.63.0-noble@sha256:eff16c30e6f3f4af0a03fa4b706120d5e9b0891c344a27d64559aff5900a4a27",
  ]);
  assert.match(localDryRunDockerfile, /^USER pwuser$/m);
  assert.doesNotMatch(
    localDryRunDockerfile,
    /package-release|gate\.py|release-dry-run\.sh/,
  );

  assert.doesNotMatch(workflow, /\n  (?:msrv|lint-test):\n/);
  // npm publication is token-authenticated and never receives the GitHub
  // token; the tarball is published from the verified artifact only.
  assert.match(
    workflow,
    /NPM_ACCESS_TOKEN: \$\{\{ secrets\.NPM_ACCESS_TOKEN \}\}/,
  );
  assert.doesNotMatch(workflow, /NPM_TOKEN/);
  assert.match(workflow, /npm publish "\$tarball" --access public/);
  assert.match(
    workflow,
    /if ! npm publish "\$tarball"[\s\S]*?npm view "@open-compute\/sdk@\$RELEASE_VERSION" dist\.shasum/,
  );
  // Publication is never retried. OS fixtures may wait for real service readiness.
  for (const source of [
    workflow.slice(workflow.indexOf("\n  publish:")),
    recovery,
  ]) {
    assert.doesNotMatch(source, /for attempt in|sleep 5/);
  }
  assert.match(workflow, /--draft=false/);
  assert.doesNotMatch(workflow, /--provenance/);
  assert.doesNotMatch(workflow, /tolerate-republish/);
});

test("coverage starts beside packages and builds only its Containers broker from source", async () => {
  const workflow = await readFile(releaseWorkflowPath, "utf8");
  const job = workflow
    .split("\n  coverage-shards:")[1]
    .split(/\n  [a-z][a-z-]*:/)[0];
  assert.match(job, /needs: \[failfast, fixture-images\]/);
  assert.doesNotMatch(
    job,
    /needs\.package|release-broker|name: release-linux-x64/,
  );
  assert.match(job, /inputs.target == 'linux-x64'/);
  assert.ok(
    job.indexOf("name: Verify candidate fixture provenance") <
      job.indexOf("uses: .\/.github/actions/prepare-container-fixture-images"),
  );
  assert.deepEqual(job.match(/run-id: .*/g), [
    "run-id: ${{ inputs.fixture-run-id }}",
  ]);
  const coverage = await readFile(
    new URL("./coverage.sh", import.meta.url),
    "utf8",
  );
  assert.match(
    coverage,
    /cargo test --locked --offline --all-features --no-run --workspace --all-targets/,
  );
  assert.match(coverage, /--binary "\$CARGO_TARGET_DIR\/debug\/ocd"/);
  assert.match(
    coverage,
    /"containers" not in json.load\(sys.stdin\)\["targets"\]/,
  );
  assert.ok(
    coverage.indexOf('eval "$coverage_env"') <
      coverage.indexOf("cargo test --locked"),
  );
  assert.match(job, /zstd -T0/);
  assert.match(workflow, /tar --use-compress-program=zstd -xf/);
  const packageJob = workflow
    .split("\n  package-other:")[1]
    .split("\n  package-linux-x64:")[0];
  assert.match(packageJob, /needs: \[failfast, fixture-images\]/);
  assert.doesNotMatch(packageJob, /needs:.*(?:coverage|integration)/);
});

test("Cargo-heavy jobs opt into the pinned compiler cache and report statistics", async () => {
  const setup = await readFile(
    new URL(
      "../.github/actions/setup-open-compute/action.yml",
      import.meta.url,
    ),
    "utf8",
  );
  assert.match(setup, /mozilla-actions\/sccache-action@v0\.0\.11/);
  for (const setting of [
    "SCCACHE_GHA_ENABLED=true",
    "RUSTC_WRAPPER=sccache",
    "CARGO_INCREMENTAL=0",
  ])
    assert.ok(setup.includes(setting));
  assert.match(
    setup,
    /SCCACHE_GHA_ENABLED=true SCCACHE_IDLE_TIMEOUT=0 sccache --start-server/,
  );
  for (const [file, jobs] of [
    [
      releaseWorkflowPath,
      [
        "coverage-shards",
        "package-other",
        "package-windows-x64",
        "upgrade-driver",
        "package-gate-other",
        "package-gate-windows-x64",
      ],
    ],
    [
      new URL("../.github/workflows/ci.yml", import.meta.url),
      ["checks", "product-gates"],
    ],
  ]) {
    const workflow = await readFile(file, "utf8");
    for (const name of jobs) {
      const body = workflow
        .split(`\n  ${name}:`)[1]
        .split(/\n  [a-z][a-z-]*:/)[0];
      assert.match(body, /sccache: "true"/);
      assert.match(body, /if: always\(\) && env.RUSTC_WRAPPER == 'sccache'/);
      assert.match(body, /sccache --show-stats/);
    }
  }
});

test("recovery rebuilds the stress index without accepting failed or unknown results", async () => {
  const workflow = await readFile(recoveryWorkflowPath, "utf8");
  const qualification = workflow.match(/--json jobs --jq '([\s\S]*?)'/)?.[1];
  assert.ok(qualification);
  const names = [
    "failfast",
    "coverage",
    "sdk-package",
    "stress",
    "gateway-caddy-module",
    "ai-search-qualification",
    "s3-provider-qualification",
    "package (macos)",
    "package (arm64)",
    "package (x64)",
    "package (windows)",
    ...["macos", "arm64", "x64", "windows"].flatMap((target) => [
      `package-gate (${target})`,
      `upgrade-driver (${target})`,
    ]),
    ...Array.from({ length: 5 }, (_, index) => `install-lifecycle (${index})`),
  ];
  const jobs = names.map((name, databaseId) => ({
    name,
    databaseId,
    conclusion: "success",
  }));
  for (const [items, expected] of [
    [jobs, "success"],
    [jobs.slice(1), "failed"],
    [[{ ...jobs[0], conclusion: "failure" }, ...jobs.slice(1)], "failed"],
    [
      [...jobs, { ...jobs[0], databaseId: 100, conclusion: "failure" }],
      "failed",
    ],
  ]) {
    const { stdout } = await execFileAsync("jq", [
      "-nr",
      "--argjson",
      "evidence",
      JSON.stringify({ jobs: items }),
      `$evidence | ${qualification}`,
    ]);
    assert.equal(stdout.trim(), expected);
  }
  assert.match(
    workflow,
    /\.head_sha[\s\S]*?git rev-parse "refs\/tags\/\$RELEASE_TAG\^\{\}"/,
  );
  const script = workflow
    .match(/          python3 - <<'PY'\n([\s\S]*?)          PY/)?.[1]
    .replace(/^          /gm, "");
  assert.ok(script);
  const directory = await mkdtemp(join(tmpdir(), "oc-recovery-"));
  try {
    const evidence = join(
      directory,
      ".temp/release-evidence/stress-qualification",
    );
    await mkdir(evidence, { recursive: true });
    const path = join(evidence, "qualification.json");
    const profiles = [
      "smoke",
      "p0-2c4g",
      "scenario",
      "p1-2c4g-peak",
      "p1-2c4g-soak",
    ];
    const events = [{ event: "restart_reconcile_ok" }];
    const runs = profiles.map((profile) => ({
      profile,
      verdict: "pass",
      global_anomalies: [],
      ...(profile.endsWith("soak") ? { soak: { events } } : {}),
    }));
    const reconcile = {
      profile: "reconcile",
      verdict: "pass",
      global_anomalies: [],
      stacks: { kv: { verdict: "pass", anomalies: [] } },
      scenario: {},
    };
    const original = {
      revision: "fixture",
      runs: [...runs, reconcile, reconcile, reconcile],
    };
    await writeFile(path, JSON.stringify(original));
    await execFileAsync("python3", ["-c", script], { cwd: directory });
    assert.deepEqual(JSON.parse(await readFile(path, "utf8")), {
      revision: "fixture",
      runs,
    });
    for (const invalid of [
      { ...reconcile, verdict: "fail" },
      { ...reconcile, profile: "unknown" },
      { ...reconcile, global_anomalies: ["failure"] },
      { ...reconcile, stacks: { kv: { verdict: "fail", anomalies: [] } } },
      runs[0],
    ]) {
      await writeFile(path, JSON.stringify({ runs: [...runs, invalid] }));
      await assert.rejects(
        execFileAsync("python3", ["-c", script], { cwd: directory }),
      );
    }
    await writeFile(path, JSON.stringify({ runs: runs.slice(1) }));
    await assert.rejects(
      execFileAsync("python3", ["-c", script], { cwd: directory }),
    );
  } finally {
    await rm(directory, { recursive: true });
  }
});

test("release assembly requires and describes the exact four native executables", async () => {
  const root = await mkdtemp(join(tmpdir(), "oc-release-assembly-test-"));
  const evidenceDirectory = await mkdtemp(
    join(tmpdir(), "oc-release-evidence-test-"),
  );
  assert.deepEqual(releaseTargets, [
    "darwin-arm64",
    "linux-arm64",
    "linux-x64",
    "windows-x64",
  ]);
  const identity = {
    version: "1.2.3",
    revision: "0123456789abcdef0123456789abcdef01234567",
    workerd: "v1.20260830.1",
    workerdLockSha256: "a".repeat(64),
  };
  const upstreamLock = JSON.parse(
    await readFile(
      new URL(
        "../openapi/upstream/cloudflare-openapi.lock.json",
        import.meta.url,
      ),
      "utf8",
    ),
  );
  const sdkReport = {
    schemaVersion: 1,
    package: "@open-compute/sdk",
    packageVersion: "1.2.3",
    tarball: "open-compute-sdk-1.2.3.tgz",
    tarballShasum: "b".repeat(40),
    tarballIntegrity: "sha512-cdkovenkZmV2ZGVk",
    surfaceDigest: "c".repeat(64),
    openapiRevision: "d".repeat(40),
    cloudflareSdkVersion: upstreamLock.cloudflareSdk.version,
    files: ["package/package.json"],
  };
  assert.deepEqual(parseSdkPackageReport(sdkReport), sdkReport);
  assert.throws(
    () => parseSdkPackageReport({ ...sdkReport, schemaVersion: 2 }),
    /schema/,
  );
  try {
    const syntheticPeX64 = () => {
      const buffer = Buffer.alloc(0x80 + 26);
      buffer.writeUInt16LE(0x5a4d, 0);
      buffer.writeUInt32LE(0x80, 0x3c);
      buffer.writeUInt32LE(0x00004550, 0x80);
      buffer.writeUInt16LE(0x8664, 0x84);
      buffer.writeUInt16LE(0xf0, 0x94);
      buffer.writeUInt16LE(0x020b, 0x98);
      return buffer;
    };
    for (const target of releaseTargets) {
      const filename = targetExecutableName(`ocd-v1.2.3-${target}`, target);
      const bytes = target.startsWith("linux-")
        ? syntheticElf(["libc.so.6"], [["libc.so.6", ["GLIBC_2.34"]]])
        : target.startsWith("windows-")
          ? syntheticPeX64()
          : Buffer.from(`native-${target}`);
      await writeFile(join(root, filename), bytes);
      await writeFile(
        join(root, `release-report-${target}.json`),
        JSON.stringify({
          schemaVersion: 1,
          destination: join(root, filename),
          target,
          ...identity,
          bytes: bytes.length,
          sha256: sha256(bytes),
        }),
      );
    }
    await createReleaseEvidence(
      evidenceDirectory,
      identity,
      sha256(await readFile(join(root, "ocd-v1.2.3-linux-x64"))),
    );
    const badReportPath = join(root, "release-report-linux-x64.json");
    const badReport = JSON.parse(await readFile(badReportPath, "utf8"));
    badReport.revision = "f".repeat(40);
    await writeFile(badReportPath, JSON.stringify(badReport));
    await assert.rejects(
      assembleRelease(root, "v1.2.3", identity, sdkReport, evidenceDirectory),
      /does not match/,
    );
    badReport.revision = identity.revision;
    await writeFile(badReportPath, JSON.stringify(badReport));
    const linuxBinary = join(root, "ocd-v1.2.3-linux-x64");
    const baselineBytes = await readFile(linuxBinary);
    const newerGlibc = syntheticElf(
      ["libc.so.6"],
      [["libc.so.6", ["GLIBC_2.38"]]],
    );
    await writeFile(linuxBinary, newerGlibc);
    await writeFile(
      badReportPath,
      JSON.stringify({
        ...badReport,
        bytes: newerGlibc.length,
        sha256: sha256(newerGlibc),
      }),
    );
    await assert.rejects(
      assembleRelease(root, "v1.2.3", identity, sdkReport, evidenceDirectory),
      /GLIBC_2\.38/,
    );
    await writeFile(linuxBinary, baselineBytes);
    await writeFile(badReportPath, JSON.stringify(badReport));
    await assembleRelease(
      root,
      "v1.2.3",
      identity,
      sdkReport,
      evidenceDirectory,
    );
    assert.deepEqual(
      (await readdir(root)).sort(),
      [
        "SHA256SUMS",
        ...releaseTargets.map((target) =>
          targetExecutableName(`ocd-v1.2.3-${target}`, target),
        ),
        ...releaseTargets.map((target) => `release-report-${target}.json`),
        "release.json",
        "test-report.json",
        "test-report.html",
      ].sort(),
    );
    const manifest = JSON.parse(
      await readFile(join(root, "release.json"), "utf8"),
    );
    assert.equal(manifest.schemaVersion, 1);
    assert.equal(manifest.tag, "v1.2.3");
    assert.equal(manifest.gitRevision, identity.revision);
    assert.deepEqual(manifest.sdk, {
      package: "@open-compute/sdk",
      packageVersion: "1.2.3",
      tarballShasum: "b".repeat(40),
      tarballIntegrity: "sha512-cdkovenkZmV2ZGVk",
      surfaceDigest: "c".repeat(64),
      openapiRevision: "d".repeat(40),
      cloudflareSdkVersion: upstreamLock.cloudflareSdk.version,
    });
    assert.deepEqual(
      manifest.artifacts.map((artifact) => [artifact.target, artifact.glibc]),
      [
        ["darwin-arm64", undefined],
        ["linux-arm64", "2.34"],
        ["linux-x64", "2.34"],
        ["windows-x64", undefined],
      ],
    );
    const checksums = await readFile(join(root, "SHA256SUMS"), "utf8");
    assert.equal(checksums.trim().split("\n").length, 7);
    assert.match(checksums, /  release\.json$/m);
    await assert.rejects(
      assembleRelease(root, "v1.2.3", identity, sdkReport, evidenceDirectory),
      /exact four binaries/,
    );
  } finally {
    await rm(evidenceDirectory, { recursive: true, force: true });
    await rm(root, { recursive: true, force: true });
  }
});

test("packaged Broker verification rejects report drift before executing and restores executable mode", async () => {
  const root = await mkdtemp(join(tmpdir(), "oc-packaged-broker-"));
  try {
    const identity = await repositoryReleaseIdentity();
    const pin = await loadPin();
    const target = hostTarget();
    const binary = join(root, `ocd-v${identity.version}-${target}`);
    const release = {
      git_revision: identity.revision,
      workerd_version: pin.expectedVersion,
      workerd_lock_sha256: pin.lockSha256,
      platform_version: identity.version,
    };
    const bytes = `#!/usr/bin/env node
const args = process.argv.slice(2);
if (args[0] === "config") console.log("generated-config");
else if (args[0] === "--config") console.log(JSON.stringify({release: ${JSON.stringify(release)}}));
else if (args[0] === "--version") console.log("ocd ${identity.version}");
else if (args[0] === "licenses" || args[0] === "docs") console.log("embedded resource");
else process.exit(99);
`;
    await writeFile(binary, bytes, { mode: 0o600 });
    const reportPath = join(root, `release-report-${target}.json`);
    const report = {
      schemaVersion: 1,
      ...identity,
      target,
      destination: `/original/${binary.split("/").at(-1)}`,
      bytes: Buffer.byteLength(bytes),
      sha256: sha256(Buffer.from(bytes)),
    };
    for (const change of [
      { revision: "different" },
      { target: "linux-invalid" },
      { workerdLockSha256: "different" },
      { version: "9.9.9" },
      { workerd: "different" },
      { bytes: report.bytes + 1 },
      { sha256: "0".repeat(64) },
      { schemaVersion: 2 },
    ]) {
      await writeFile(reportPath, JSON.stringify({ ...report, ...change }));
      await assert.rejects(verifyReleasePackage(root), /package report/);
      assert.equal((await lstat(binary)).mode & 0o777, 0o600);
    }
    await writeFile(reportPath, JSON.stringify(report));
    await verifyReleasePackage(root);
    assert.equal((await lstat(binary)).mode & 0o777, 0o555);
    await assert.rejects(
      verifyPackageArtifact(root, "../invalid", identity),
      /unsupported package target/,
    );
    await rm(binary);
    await symlink(reportPath, binary);
    await assert.rejects(verifyReleasePackage(root), /not a regular file/);
    await rm(binary);
    await writeFile(binary, "");
    await truncate(binary, (1 << 30) + 1);
    await assert.rejects(verifyReleasePackage(root), /1 GiB input limit/);
  } finally {
    await rm(root, { recursive: true, force: true });
  }
});

test("release CLI verification supplies a private generated config and rejects identity drift", async () => {
  const root = await mkdtemp(join(tmpdir(), "oc-release-cli-test-"));
  try {
    const binary = join(root, "ocd-fixture");
    await writeFile(
      binary,
      `#!/usr/bin/env node
import { readFileSync, statSync } from "node:fs";
const args = process.argv.slice(2);
if (args[0] === "config" && args[1] === "init") console.log("generated-config");
else if (args[0] === "--config" && args[2] === "capabilities" && args[3] === "--json") {
  if (readFileSync(args[1], "utf8").trim() !== "generated-config"
      || (statSync(args[1]).mode & 0o777) !== 0o600) process.exit(2);
  console.log(JSON.stringify({release: {git_revision:"revision", workerd_version:"workerd pin",
    workerd_lock_sha256:"digest", platform_version:"0.1.0"}}));
} else if (args[0] === "--version") console.log("ocd 0.1.0");
else if (args[0] === "licenses" || args[0] === "docs") console.log("embedded resource");
else process.exit(2);
`,
      { mode: 0o755 },
    );
    const pin = { expectedVersion: "workerd pin", lockSha256: "digest" };
    const good = join(root, "good");
    await mkdir(good);
    assert.equal(
      await verifyReleaseExecutable(binary, good, "revision", pin),
      "0.1.0",
    );
    await assert.rejects(readFile(join(good, "data")), /ENOENT/);
    for (const [name, revision, expected] of [
      ["revision", "different", pin],
      ["pin", "revision", { ...pin, lockSha256: "different" }],
    ]) {
      const directory = join(root, name);
      await mkdir(directory);
      await assert.rejects(
        verifyReleaseExecutable(binary, directory, revision, expected),
        /does not match the build inputs/,
      );
    }
  } finally {
    await rm(root, { recursive: true, force: true });
  }
});

test("installer rejects unwritable destinations before download on every release target", async (t) => {
  const root = await mkdtemp(join(tmpdir(), "oc-install-preflight-test-"));
  const commands = join(root, "commands");
  await mkdir(commands);
  await writeTargetCommands(commands);
  await writeTestCommand(commands, "mkdir", "#!/bin/sh\nexit 73\n");
  await writeTestCommand(
    commands,
    "curl",
    "#!/bin/sh\nprintf 'called\\n' > \"$OPEN_COMPUTE_TEST_CURL_LOG\"\nexit 99\n",
  );
  try {
    for (const [target, os, arch] of [
      ["darwin-arm64", "Darwin", "arm64"],
      ["linux-arm64", "Linux", "aarch64"],
      ["linux-x64", "Linux", "x86_64"],
    ]) {
      await t.test(target, async () => {
        const curlLog = join(root, `${target}-curl.log`);
        await assert.rejects(
          execFileAsync("/bin/sh", [installerPath], {
            env: {
              ...process.env,
              OPEN_COMPUTE_INSTALL_PREFIX: join(root, target),
              OPEN_COMPUTE_RELEASE_TAG: "v1.2.3",
              OPEN_COMPUTE_TEST_ARCH: arch,
              OPEN_COMPUTE_TEST_CURL_LOG: curlLog,
              OPEN_COMPUTE_TEST_OS: os,
              PATH: `${commands}:${process.env.PATH ?? ""}`,
            },
          }),
          (error) => {
            assert.match(error.stderr, /cannot write binary directory:/);
            assert.match(
              error.stderr,
              /system-wide install: sudo sh install\.sh/,
            );
            assert.match(error.stderr, /per-user install: sh install\.sh/);
            assert.doesNotMatch(error.stderr, /fetching/);
            return true;
          },
        );
        await assert.rejects(readFile(curlLog), /ENOENT/);
      });
    }
  } finally {
    await rm(root, { recursive: true, force: true });
  }
});

test("installer preflights the receipt directory separately", async () => {
  const root = await mkdtemp(join(tmpdir(), "oc-install-receipt-test-"));
  const commands = join(root, "commands");
  const prefix = join(root, "prefix");
  const curlLog = join(root, "curl.log");
  await mkdir(commands);
  await writeTargetCommands(commands);
  await writeTestCommand(
    commands,
    "mkdir",
    `#!/bin/sh
for argument in "$@"; do
  case "$argument" in
    */.open-compute) exit 73 ;;
  esac
done
exec /bin/mkdir "$@"
`,
  );
  await writeTestCommand(
    commands,
    "curl",
    "#!/bin/sh\nprintf 'called\\n' > \"$OPEN_COMPUTE_TEST_CURL_LOG\"\nexit 99\n",
  );
  try {
    await assert.rejects(
      execFileAsync("/bin/sh", [installerPath], {
        env: {
          ...process.env,
          OPEN_COMPUTE_INSTALL_PREFIX: prefix,
          OPEN_COMPUTE_RELEASE_TAG: "v1.2.3",
          OPEN_COMPUTE_TEST_ARCH: "x86_64",
          OPEN_COMPUTE_TEST_CURL_LOG: curlLog,
          OPEN_COMPUTE_TEST_OS: "Linux",
          PATH: `${commands}:${process.env.PATH ?? ""}`,
        },
      }),
      (error) => {
        assert.match(error.stderr, /cannot write receipt directory:/);
        assert.doesNotMatch(error.stderr, /fetching/);
        return true;
      },
    );
    await assert.rejects(readFile(curlLog), /ENOENT/);
  } finally {
    await rm(root, { recursive: true, force: true });
  }
});

test("root invocation retains the system-wide default prefix", async () => {
  const root = await mkdtemp(join(tmpdir(), "oc-install-root-default-test-"));
  const commands = join(root, "commands");
  await mkdir(commands);
  await writeTargetCommands(commands);
  await writeTestCommand(commands, "mkdir", "#!/bin/sh\nexit 73\n");
  try {
    await assert.rejects(
      execFileAsync("/bin/sh", [installerPath], {
        env: {
          ...process.env,
          HOME: root,
          OPEN_COMPUTE_RELEASE_TAG: "v1.2.3",
          OPEN_COMPUTE_TEST_ARCH: "x86_64",
          OPEN_COMPUTE_TEST_OS: "Linux",
          OPEN_COMPUTE_TEST_UID: "0",
          SUDO_UID: "1000",
          SUDO_GID: "1000",
          PATH: `${commands}:${process.env.PATH ?? ""}`,
        },
      }),
      (error) => {
        assert.match(
          error.stderr,
          /cannot write binary directory: \/usr\/local\/bin/,
        );
        return true;
      },
    );
  } finally {
    await rm(root, { recursive: true, force: true });
  }
});

test("installer selects the running UID home rather than an overridden HOME", async () => {
  const root = await mkdtemp(join(tmpdir(), "oc-install-home-scope-test-"));
  const commands = join(root, "commands");
  const ownerHome = join(root, "owner");
  await mkdir(commands);
  await writeTargetCommands(commands);
  await writeTestCommand(commands, "curl", "#!/bin/sh\nexit 99\n");
  try {
    await assert.rejects(
      execFileAsync("/bin/sh", [installerPath], {
        env: {
          ...process.env,
          HOME: join(root, "foreign-home"),
          OPEN_COMPUTE_TEST_USER_HOME: ownerHome,
          OPEN_COMPUTE_RELEASE_TAG: "v1.2.3",
          OPEN_COMPUTE_TEST_OS: "Linux",
          OPEN_COMPUTE_TEST_ARCH: "x86_64",
          PATH: `${commands}:${process.env.PATH ?? ""}`,
        },
      }),
      /failed to download release.json/,
    );
    assert.equal(
      (await stat(join(ownerHome, ".open-compute"))).mode & 0o777,
      0o700,
    );
    await assert.rejects(
      stat(join(root, "foreign-home/.open-compute")),
      /ENOENT/,
    );
  } finally {
    await rm(root, { recursive: true, force: true });
  }
});

test("default non-root install owns one user prefix and configures PATH", async (t) => {
  const root = await mkdtemp(join(tmpdir(), "oc-install-user-test-"));
  const commands = join(root, "commands");
  const releases = join(root, "releases");
  await mkdir(commands);
  await writeTargetCommands(commands);
  try {
    for (const [target, os, arch] of [
      ["darwin-arm64", "Darwin", "arm64"],
      ["linux-arm64", "Linux", "aarch64"],
      ["linux-x64", "Linux", "x86_64"],
    ]) {
      await t.test(target, async () => {
        const release = join(releases, target, "v1.2.3");
        const home = join(root, `${target}-home`);
        const prefix = join(home, ".local");
        const asset = `ocd-v1.2.3-${target}`;
        const binary = Buffer.from(
          '#!/bin/sh\n[ "$1" = "--version" ] || exit 2\nprintf \'ocd 1.2.3\\n\'\n',
        );
        const manifest = Buffer.from(
          `${JSON.stringify({
            version: "1.2.3",
            tag: "v1.2.3",
            artifacts: [{ target }],
          })}\n`,
        );
        await mkdir(release, { recursive: true });
        await writeFile(join(release, asset), binary, { mode: 0o755 });
        await writeFile(join(release, "release.json"), manifest);
        await writeFile(
          join(release, "SHA256SUMS"),
          `${sha256(manifest)}  release.json\n${sha256(binary)}  ${asset}\n`,
        );

        const installEnv = {
          ...process.env,
          HOME: home,
          OPEN_COMPUTE_RELEASE_DOWNLOAD_BASE: `file://${join(releases, target)}`,
          OPEN_COMPUTE_RELEASE_TAG: "v1.2.3",
          OPEN_COMPUTE_TEST_ARCH: arch,
          OPEN_COMPUTE_TEST_OS: os,
          OPEN_COMPUTE_TEST_UID: "1000",
          SHELL: "/bin/zsh",
          PATH: `${commands}:${process.env.PATH ?? ""}`,
        };
        const result = await execFileAsync("/bin/sh", [installerPath], {
          env: installEnv,
        });
        const destination = join(prefix, "bin/ocd");
        const receiptPath = join(home, ".open-compute/install-receipt.json");
        assert.equal(await readFile(destination, "utf8"), binary.toString());
        const receipt = JSON.parse(await readFile(receiptPath, "utf8"));
        assert.equal((await stat(receiptPath)).mode & 0o777, 0o600);
        assert.equal(
          (await stat(join(home, ".open-compute"))).mode & 0o777,
          0o700,
        );
        assert.deepEqual(await readdir(join(home, ".open-compute/tmp")), []);
        assert.deepEqual(
          { ...receipt, installed_at_ms: 1 },
          {
            schema_version: 1,
            version: "1.2.3",
            target,
            binary_path: destination,
            method: "install.sh",
            source: `file://${join(releases, target)}/v1.2.3/${asset}`,
            installed_at_ms: 1,
          },
        );
        assert.equal(typeof receipt.installed_at_ms, "number");
        assert(receipt.installed_at_ms > 0);
        assert.match(result.stderr, /installed 1\.2\.3/);
        assert.match(result.stderr, /added .*\.local\/bin to PATH/);
        await execFileAsync("/bin/sh", [installerPath], { env: installEnv });
        const shellRc = await readFile(join(home, ".zshrc"), "utf8");
        assert.match(shellRc, /export PATH="\$HOME\/\.local\/bin:\$PATH"/);
        assert.equal(shellRc.match(/open-compute/g)?.length, 1);
      });
    }
  } finally {
    await rm(root, { recursive: true, force: true });
  }
});

test("installation qualification is a mandatory publication dependency", async () => {
  const workflow = await readFile(releaseWorkflowPath, "utf8");
  const ci = await readFile(ciWorkflowPath, "utf8");
  assert.match(
    workflow,
    /  publish:\n    needs: \[[^\n]*install-lifecycle[^\n]*\]/,
  );
  assert.match(
    workflow,
    /  install-lifecycle:\n    needs: \[failfast, package, upgrade-driver\]/,
  );
  for (const name of [
    "ubuntu-24-x64",
    "ubuntu-24-arm64",
    "debian-13-x64",
    "debian-13-arm64",
    "macos-arm64",
  ]) {
    assert.ok(workflow.includes(`"name":"${name}"`));
  }
  assert.match(workflow, /for scope in user system/);
  assert.match(
    ci,
    /cargo test --locked -p open-compute-service --lib service_manager::tests/,
  );
  const recovery = await readFile(recoveryWorkflowPath, "utf8");
  assert.match(recovery, /startswith\("install-lifecycle \("\)/);
  assert.match(recovery, /length == 24 and all\(\.conclusion == "success"\)/);
  await execFileAsync(
    "python3",
    ["-B", "-m", "unittest", "discover", "-s", "test/install-lifecycle"],
    {
      cwd: fileURLToPath(new URL("../", import.meta.url)),
    },
  );
});

test("manual native qualification preserves immutable inputs and cannot publish", async () => {
  const { stdout } = await execFileAsync("bun", [
    "-e",
    "console.log(JSON.stringify(Bun.YAML.parse(await Bun.file(process.argv[1]).text())))",
    releaseWorkflowPath,
  ]);
  const workflow = JSON.parse(stdout);
  assert.deepEqual(Object.keys(workflow.on), ["push", "workflow_dispatch"]);
  assert.equal(workflow.jobs.failfast.if, "github.event_name == 'push'");
  assert.equal(workflow.jobs.publish.if, "github.event_name == 'push'");
  assert.deepEqual(workflow.jobs.publish.permissions, {
    contents: "write",
    actions: "read",
  });
  assert.deepEqual(workflow.permissions, { contents: "read", actions: "read" });
  const packageMatrices = [
    ...workflow.jobs["package-other"].strategy.matrix.include.matchAll(
      /'([\[{].*?)'/g,
    ),
  ].map((match) => JSON.parse(match[1]));
  assert.deepEqual(
    packageMatrices.map((matrix) => matrix.map((item) => item.target)),
    [["darwin-arm64"], ["darwin-arm64", "linux-arm64"]],
  );
  assert.deepEqual(workflow.jobs["package-linux-x64"].strategy.matrix.include, [
    { target: "linux-x64", os: "ubuntu-24.04" },
  ]);
  assert.deepEqual(
    workflow.jobs["package-windows-x64"].strategy.matrix.include,
    [{ target: "windows-x64", os: "windows-2025" }],
  );
  const installMatrices = [
    ...workflow.jobs["install-lifecycle"].strategy.matrix.include.matchAll(
      /'([\[{].*?)'/g,
    ),
  ].map((match) => JSON.parse(match[1]));
  assert.deepEqual(
    installMatrices.map((matrix) => matrix.map((item) => item.target)),
    [
      ["darwin-arm64"],
      ["linux-x64", "linux-x64"],
      ["linux-x64", "linux-arm64", "linux-x64", "linux-arm64", "darwin-arm64"],
    ],
  );
  for (const name of [
    "package-other",
    "package-linux-x64",
    "package-windows-x64",
    "install-lifecycle",
    "stress",
    "upgrade-driver",
    "package-gate-other",
    "package-gate-linux-x64",
    "package-gate-windows-x64",
  ]) {
    const job = workflow.jobs[name];
    assert.match(job.if, /always\(\) && !cancelled\(\)/);
    assert.equal(
      job.steps.find((step) => step.uses === "actions/checkout@v7").with.ref,
      "${{ inputs.candidate-revision || github.sha }}",
    );
  }
  const step = workflow.jobs["package-other"].steps.find(
    (step) => step.id === "candidate",
  );
  const coverageSteps = workflow.jobs["coverage-shards"].steps;
  assert.deepEqual(
    coverageSteps.find((step) => step.id === "candidate"),
    step,
  );
  assert.ok(
    coverageSteps.indexOf(
      coverageSteps.find((step) => step.id === "candidate"),
    ) <
      coverageSteps.findIndex(
        (step) =>
          step.uses === "./.github/actions/prepare-container-fixture-images",
      ),
  );
  const check = new (Object.getPrototypeOf(async function () {}).constructor)(
    "github",
    "context",
    "core",
    "process",
    "require",
    step.with.script,
  );
  const revision = (
    await execFileAsync("git", ["rev-parse", "HEAD"])
  ).stdout.trim();
  const context = {
    repo: { owner: "owner", repo: "repo" },
    sha: "f".repeat(40),
  };
  const base = {
    run: {
      id: 123,
      head_sha: revision,
      status: "completed",
      event: "push",
      head_branch: "main",
      path: ".github/workflows/ci.yml",
      head_repository: { id: 42 },
      repository: { id: 42 },
    },
    jobs: [
      {
        id: 456,
        name: "fixture-images / images (ubuntu-24.04, amd64)",
        status: "completed",
        conclusion: "success",
      },
    ],
    artifacts: [
      {
        id: 789,
        name: "p23-images-amd64",
        expired: false,
        digest: "sha256:" + "a".repeat(64),
        workflow_run: {
          id: 123,
          head_sha: revision,
          repository_id: 42,
          head_repository_id: 42,
        },
      },
    ],
  };
  async function invoke(change = () => {}, env = {}) {
    const root = await mkdtemp(join(tmpdir(), "oc-candidate-"));
    const data = structuredClone(base);
    change(data);
    const methods = {
      getWorkflowRun: "run",
      listJobsForWorkflowRun: "jobs",
      listWorkflowRunArtifacts: "artifacts",
    };
    const github = {
      rest: { actions: methods },
      paginate: async (method) => data[method],
    };
    github.rest.actions.getWorkflowRun = async () => ({ data: data.run });
    const outputs = {};
    try {
      await check(
        github,
        context,
        {
          setOutput: (name, value) => {
            outputs[name] = value;
          },
        },
        {
          env: {
            CANDIDATE_REVISION: revision,
            FIXTURE_RUN_ID: "123",
            RUNNER_TEMP: root,
            IMAGE_ARCHITECTURE: "amd64",
            ...env,
          },
        },
        createRequire(import.meta.url),
      );
      const proof = JSON.parse(
        await readFile(join(root, "candidate-provenance.json"), "utf8"),
      );
      assert.equal(proof.candidateRevision, revision);
      assert.equal(proof.workflowRevision, context.sha);
      assert.equal(proof.publicationAuthorized, false);
      assert.match(outputs.tag, /^v[0-9]+\.[0-9]+\.[0-9]+$/);
      assert.equal(outputs.architecture, env.IMAGE_ARCHITECTURE ?? "amd64");
    } finally {
      await rm(root, { recursive: true, force: true });
    }
  }
  await invoke();
  const nativeProducer = (data) => {
    data.run.path = ".github/workflows/container-images.yml";
    data.run.event = "workflow_dispatch";
    data.run.head_sha = context.sha;
    data.jobs[0].name = "images (ubuntu-24.04-arm, arm64)";
    data.artifacts[0].name = "p23-images-arm64";
    data.artifacts[0].workflow_run.head_sha = context.sha;
  };
  await invoke(nativeProducer, { IMAGE_ARCHITECTURE: "arm64" });
  await assert.rejects(
    invoke(
      (data) => {
        nativeProducer(data);
        data.run.head_sha = "0".repeat(40);
      },
      { IMAGE_ARCHITECTURE: "arm64" },
    ),
  );
  await assert.rejects(invoke(undefined, { IMAGE_ARCHITECTURE: "arm64" }));
  await assert.rejects(invoke(undefined, { IMAGE_ARCHITECTURE: "unknown" }));
  assert.match(workflow.jobs.stress.if, /inputs.target == 'linux-x64'/);
  for (const change of [
    (data) => {
      data.run.head_sha = "0".repeat(40);
    },
    (data) => {
      data.run.status = "in_progress";
    },
    (data) => {
      data.run.head_repository.id = 7;
    },
    (data) => {
      data.jobs[0].conclusion = "failure";
    },
    (data) => {
      data.jobs.push(data.jobs[0]);
    },
    (data) => {
      data.artifacts[0].expired = true;
    },
    (data) => {
      data.artifacts.push(data.artifacts[0]);
    },
    (data) => {
      data.artifacts[0].workflow_run.id = 8;
    },
    (data) => {
      data.artifacts[0].workflow_run.head_sha = "0".repeat(40);
    },
    (data) => {
      data.artifacts[0].digest = "not-a-digest";
    },
  ])
    await assert.rejects(invoke(change));
  await assert.rejects(invoke(undefined, { CANDIDATE_REVISION: "main" }));
  await assert.rejects(invoke(undefined, { FIXTURE_RUN_ID: "123;false" }));
});

test("native ARM fixture provenance binds the exact source, tree and workflow", async () => {
  const { stdout } = await execFileAsync("bun", [
    "-e",
    "console.log(JSON.stringify(Bun.YAML.parse(await Bun.file(process.argv[1]).text())))",
    fileURLToPath(
      new URL("../.github/workflows/container-images.yml", import.meta.url),
    ),
  ]);
  const images = JSON.parse(stdout);
  const { stdout: releaseText } = await execFileAsync("bun", [
    "-e",
    "console.log(JSON.stringify(Bun.YAML.parse(await Bun.file(process.argv[1]).text())))",
    releaseWorkflowPath,
  ]);
  const release = JSON.parse(releaseText);
  const matrices = [
    ...images.jobs.images.strategy.matrix.include.matchAll(/'([\[{].*?)'/g),
  ].map((match) => JSON.parse(match[1]));
  assert.deepEqual(
    matrices.map((matrix) => matrix.map((row) => row.architecture)),
    [["arm64"], ["amd64", "arm64"], ["amd64"]],
  );
  assert.equal(
    images.jobs.images.steps[0].with.ref,
    "${{ inputs.candidate-revision || github.sha }}",
  );
  const extract = (source) => {
    const python = source.match(/<<'PYTHON'\n([\s\S]*?)\nPYTHON/);
    assert.ok(python);
    return python[1];
  };
  const producer = extract(
    images.jobs.images.steps.find(
      (step) => step.name === "Record candidate source identity",
    ).run,
  );
  const consumer = extract(
    release.jobs["package-other"].steps.find(
      (step) =>
        step.name ===
        "Verify reused native fixture graphs against candidate sources",
    ).run,
  );
  const root = await mkdtemp(join(tmpdir(), "oc-native-provenance-"));
  const path = join(root, "candidate-source.json");
  const repository = join(root, "repository");
  await mkdir(repository);
  await writeFile(join(repository, "source.ts"), "export {};\n");
  await execFileAsync("git", ["init", "--quiet", repository]);
  await execFileAsync("git", ["add", "source.ts"], { cwd: repository });
  await execFileAsync(
    "git",
    [
      "-c",
      "user.name=Fixture",
      "-c",
      "user.email=fixture@example.invalid",
      "-c",
      "commit.gpgsign=false",
      "commit",
      "--quiet",
      "-m",
      "Source fixture",
    ],
    { cwd: repository },
  );
  const revision = (
    await execFileAsync("git", ["rev-parse", "HEAD"], { cwd: repository })
  ).stdout.trim();
  const env = {
    PATH: process.env.PATH,
    CANDIDATE_REVISION: revision,
    WORKFLOW_REVISION: "f".repeat(40),
    GITHUB_RUN_ID: "123",
    FIXTURE_RUN_ID: "123",
  };
  const run = (script) =>
    execFileAsync("python3", ["-I", "-B", "-c", script, path], {
      env,
      cwd: repository,
    });
  try {
    await run(producer);
    await run(consumer);
    const valid = JSON.parse(await readFile(path, "utf8"));
    await rm(path);
    await writeFile(
      join(repository, "source.ts"),
      "export const changed = true;\n",
    );
    await assert.rejects(run(producer), (error) =>
      error.stderr.includes("AssertionError"),
    );
    await assert.rejects(stat(path), { code: "ENOENT" });
    await writeFile(join(repository, "source.ts"), "export {};\n");
    for (const change of [
      (data) => {
        data.schemaVersion = true;
      },
      (data) => {
        data.sourceRevision = "0".repeat(40);
      },
      (data) => {
        data.sourceTree = "0".repeat(40);
      },
      (data) => {
        data.workflowRevision = "0".repeat(40);
      },
      (data) => {
        data.runId = 124;
      },
      (data) => {
        data.architecture = "amd64";
      },
      (data) => {
        data.extra = "unexpected";
      },
    ]) {
      const bad = structuredClone(valid);
      change(bad);
      await writeFile(path, JSON.stringify(bad));
      await assert.rejects(run(consumer));
    }
    await writeFile(path, JSON.stringify(valid));
    const alias = join(root, "proof-alias");
    await link(path, alias);
    await assert.rejects(run(consumer));
    await rm(alias);
    await writeFile(path, " ".repeat(5000) + JSON.stringify(valid));
    await assert.rejects(run(consumer));
    await rm(path);
    await symlink(join(root, "other"), path);
    await writeFile(join(root, "other"), JSON.stringify(valid));
    await assert.rejects(run(consumer));
  } finally {
    await rm(root, { recursive: true, force: true });
  }
});

test("release coverage partitions start independently and publish waits for their merged result", async () => {
  const { jobs } = await parseWorkflow(releaseWorkflowPath);
  const shards = jobs["coverage-shards"];
  assert.deepEqual(shards.strategy.matrix.shard, [1, 2, 3, 4, 5, 6]);
  assert.deepEqual(shards.needs, ["failfast", "fixture-images"]);
  assert.equal(jobs.coverage.needs, "coverage-shards");
  assert.deepEqual(
    jobs["package-linux-x64"].steps,
    jobs["package-other"].steps,
  );
  assert.deepEqual(jobs.package.needs, [
    "failfast",
    "package-linux-x64",
    "package-other",
    "package-windows-x64",
  ]);
  for (const name of ["install-lifecycle", "stress", "assemble"])
    assert.ok(jobs[name].needs.includes("package"));
  assert.ok(jobs.publish.needs.includes("coverage"));
  assert.match(
    jobs.coverage.steps.find((step) => step.run?.includes("coverage.sh merge"))
      .run,
    /coverage-inputs\/\*\/run-\*/,
  );
  assert.ok(
    jobs["package-other"].if.includes("inputs.target == 'darwin-arm64'"),
  );
  assert.ok(
    jobs["package-linux-x64"].if.includes("inputs.target == 'linux-x64'"),
  );
  assert.ok(
    jobs["package-windows-x64"].if.includes("inputs.target == 'windows-x64'"),
  );
});

test("package uploads unblock qualification while native gates still block assembly", async () => {
  const { jobs } = await parseWorkflow(releaseWorkflowPath);
  const packages = jobs["package-other"].steps;
  assert.equal(packages.at(-1).with.name, "release-${{ matrix.target }}");
  assert.doesNotMatch(
    JSON.stringify(packages),
    /install-upgrade-fixture|gate.py single-binary|run-e2e/,
  );
  assert.deepEqual(jobs["upgrade-driver"].needs, [
    "failfast",
    "fixture-images",
  ]);
  assert.deepEqual(jobs["install-lifecycle"].needs, [
    "failfast",
    "package",
    "upgrade-driver",
  ]);
  assert.match(
    jobs["install-lifecycle"].if,
    /needs.upgrade-driver.result == 'success'/,
  );
  assert.deepEqual(jobs.stress.needs, ["failfast", "package"]);
  for (const suffix of ["other", "linux-x64", "windows-x64"]) {
    const name = `package-gate-${suffix}`;
    const gate = jobs[name];
    assert.equal(gate.needs, `package-${suffix}`);
    assert.ok(jobs.assemble.needs.includes(name));
    assert.deepEqual(gate.strategy, jobs[`package-${suffix}`].strategy);
    assert.equal(
      gate.steps.find((step) => step.uses === "actions/download-artifact@v8")
        .with.name,
      "release-${{ matrix.target }}",
    );
    assert.equal(
      gate.steps.find(
        (step) => step.with?.name === "package-gate-${{ matrix.target }}",
      ).if,
      "always()",
    );
    // bun run build needs the fixture input; a dispatch verifies its run first.
    const names = gate.steps.map((step) => step.name ?? step.uses);
    assert.ok(
      names.indexOf("Verify candidate fixture provenance") <
        names.indexOf("./.github/actions/prepare-container-fixture-images"),
    );
    assert.equal(
      gate.steps.find(
        (step) =>
          step.uses === "./.github/actions/prepare-container-fixture-images",
      ).with["run-id"],
      "${{ inputs.fixture-run-id }}",
    );
    assert.ok(
      gate.steps.some((step) =>
        suffix === "windows-x64"
          ? step.run?.includes("python test/gate.py single-binary --jobs 1")
          : step.run?.includes("./test/gate.py single-binary --jobs 1"),
      ),
    );
    if (suffix !== "windows-x64") {
      assert.equal(
        gate.steps.find((step) =>
          step.name?.startsWith("Exercise the packaged Dashboard"),
        ).if,
        "matrix.target == 'linux-arm64'",
      );
    }
  }
  for (const name of ["package", "coverage", "install-lifecycle", "stress"])
    assert.ok(jobs.assemble.needs.includes(name));
  assert.ok(jobs.publish.needs.includes("assemble"));
  assert.match(
    jobs.coverage.steps.find((step) => step.run?.includes("coverage.sh merge"))
      .run,
    /for shard in 1 2 3 4 5 6; do/,
  );

  // Evaluate the actual dispatch conditions with failfast and the unused producer skipped.
  function evaluate(expression, event, target, needs) {
    const source = expression
      .replace(/^\$\{\{\s*|\s*\}\}$/g, "")
      .replace(
        /\bneeds\.([\w-]+)/g,
        (_, name) => `needs[${JSON.stringify(name)}]`,
      );
    return new Function(
      "github",
      "inputs",
      "needs",
      "always",
      "cancelled",
      "fromJSON",
      `return (${source});`,
    )(
      { event_name: event },
      { target },
      needs,
      () => true,
      () => false,
      JSON.parse,
    );
  }
  for (const [event, target, expected] of [
    ["push", "", ["darwin-arm64", "linux-arm64", "linux-x64", "windows-x64"]],
    ["workflow_dispatch", "linux-x64", ["linux-x64"]],
    ["workflow_dispatch", "darwin-arm64", ["darwin-arm64"]],
    ["workflow_dispatch", "windows-x64", ["windows-x64"]],
  ]) {
    const dispatch = event === "workflow_dispatch";
    const needs = {
      failfast: { result: dispatch ? "skipped" : "success" },
      "fixture-images": { result: dispatch ? "skipped" : "success" },
      "package-other": {
        result: dispatch && target !== "darwin-arm64" ? "skipped" : "success",
      },
      "package-linux-x64": {
        result: dispatch && target !== "linux-x64" ? "skipped" : "success",
      },
      "package-windows-x64": {
        result: dispatch && target !== "windows-x64" ? "skipped" : "success",
      },
      package: { result: "success" },
      "upgrade-driver": { result: "success" },
    };
    const activeTargets = [];
    for (const name of [
      "package-other",
      "package-linux-x64",
      "package-windows-x64",
    ]) {
      const job = jobs[name];
      const active = evaluate(job.if, event, target, needs);
      assert.equal(active, needs[name].result === "success");
      if (active) {
        const matrix =
          typeof job.strategy.matrix.include === "string"
            ? evaluate(job.strategy.matrix.include, event, target, needs)
            : job.strategy.matrix.include;
        activeTargets.push(...matrix.map((item) => item.target));
      }
      assert.equal(
        evaluate(
          jobs[name.replace("package-", "package-gate-")].if,
          event,
          target,
          needs,
        ),
        active,
      );
    }
    assert.deepEqual(activeTargets.sort(), expected);
    assert.deepEqual(
      evaluate(
        jobs["upgrade-driver"].strategy.matrix.include,
        event,
        target,
        needs,
      )
        .map((item) => item.target)
        .sort(),
      expected,
    );
    for (const name of ["package", "upgrade-driver"])
      assert.equal(evaluate(jobs[name].if, event, target, needs), true);
    assert.equal(
      evaluate(jobs["install-lifecycle"].if, event, target, needs),
      target !== "windows-x64",
    );
    needs["fixture-images"].result = "failure";
    assert.equal(
      evaluate(jobs["upgrade-driver"].if, event, target, needs),
      dispatch,
    );
    needs["fixture-images"].result = dispatch ? "skipped" : "success";
    for (const name of ["stress", "coverage-shards"])
      assert.equal(
        evaluate(jobs[name].if, event, target, needs),
        !dispatch || target === "linux-x64",
      );
    needs["upgrade-driver"].result = "failure";
    assert.equal(
      evaluate(jobs["install-lifecycle"].if, event, target, needs),
      false,
    );
  }
});

/** Build a minimal ELF64 with DT_NEEDED and one `.gnu.version_r` entry per library. */
function syntheticElf(needed, requirements) {
  const strings = [
    "",
    ...needed,
    ...requirements.flatMap(([file, names]) => [file, ...names]),
  ];
  const offsets = new Map();
  let strtab = Buffer.alloc(0);
  for (const value of strings) {
    if (offsets.has(value)) continue;
    offsets.set(value, strtab.length);
    strtab = Buffer.concat([strtab, Buffer.from(`${value}\0`, "latin1")]);
  }
  const dynamic = Buffer.alloc((needed.length + 1) * 16);
  needed.forEach((library, index) => {
    dynamic.writeBigInt64LE(1n, index * 16);
    dynamic.writeBigUInt64LE(BigInt(offsets.get(library)), index * 16 + 8);
  });
  const verneed = [];
  requirements.forEach(([file, names], index) => {
    const need = Buffer.alloc(16 + names.length * 16);
    need.writeUInt16LE(1, 0);
    need.writeUInt16LE(names.length, 2);
    need.writeUInt32LE(offsets.get(file), 4);
    need.writeUInt32LE(16, 8);
    need.writeUInt32LE(index + 1 < requirements.length ? need.length : 0, 12);
    names.forEach((name, position) => {
      const aux = 16 + position * 16;
      need.writeUInt32LE(offsets.get(name), aux + 8);
      need.writeUInt32LE(position + 1 < names.length ? 16 : 0, aux + 12);
    });
    verneed.push(need);
  });
  const versionR = Buffer.concat(verneed);
  const header = Buffer.alloc(64);
  header.writeUInt32BE(0x7f454c46, 0);
  header[4] = 2;
  header[5] = 1;
  const bodies = [strtab, dynamic, versionR];
  const bodyOffsets = [];
  let cursor = 64;
  for (const body of bodies) {
    bodyOffsets.push(cursor);
    cursor += body.length;
  }
  header.writeBigUInt64LE(BigInt(cursor), 0x28);
  header.writeUInt16LE(64, 0x3a);
  header.writeUInt16LE(4, 0x3c);
  const sections = Buffer.alloc(4 * 64);
  const section = (index, type, body, link, info) => {
    const base = index * 64;
    sections.writeUInt32LE(type, base + 4);
    sections.writeBigUInt64LE(BigInt(bodyOffsets[body]), base + 0x18);
    sections.writeBigUInt64LE(BigInt(bodies[body].length), base + 0x20);
    sections.writeUInt32LE(link, base + 0x28);
    sections.writeUInt32LE(info, base + 0x2c);
  };
  section(1, 3, 0, 0, 0);
  section(2, 6, 1, 1, 0);
  section(3, 0x6ffffffe, 2, 1, requirements.length);
  return Buffer.concat([header, ...bodies, sections]);
}

test("Linux release binaries stay within the glibc baseline without a dynamic C++ runtime", () => {
  assert.equal(LINUX_GLIBC_BASELINE, "2.34");
  const ok = syntheticElf(
    ["libc.so.6", "libm.so.6"],
    [
      ["libc.so.6", ["GLIBC_2.2.5", "GLIBC_2.34", "GLIBC_PRIVATE"]],
      ["libm.so.6", ["GLIBC_2.29"]],
    ],
  );
  assert.deepEqual(elfLinkage(ok).needed, ["libc.so.6", "libm.so.6"]);
  assert.deepEqual(elfLinkage(ok).versions.get("libm.so.6"), ["GLIBC_2.29"]);
  assert.equal(checkGlibcBaseline(ok, "ocd"), "2.34");
  assert.throws(
    () =>
      checkGlibcBaseline(
        syntheticElf(["libc.so.6"], [["libc.so.6", ["GLIBC_2.38"]]]),
        "ocd",
      ),
    /requires GLIBC_2.38, above the GLIBC_2.34/,
  );
  assert.throws(
    () =>
      checkGlibcBaseline(
        syntheticElf(["libc.so.6"], [["libstdc++.so.6", ["GLIBCXX_3.4.31"]]]),
        "workerd",
      ),
    /system C\+\+ runtime GLIBCXX_3.4.31/,
  );
  assert.throws(
    () => checkGlibcBaseline(syntheticElf(["libstdc++.so.6"], []), "ocd"),
    /links libstdc\+\+ dynamically/,
  );
  assert.throws(() => elfLinkage(Buffer.from("#!/bin/sh\n")), /ELF64/);
});

test("Linux packaging links against the glibc baseline with one pinned zig toolchain", async () => {
  const packaging = await readFile(
    new URL("../scripts/package-release.ts", import.meta.url),
    "utf8",
  );
  assert.match(packaging, /`\$\{target\}\.\$\{LINUX_GLIBC_BASELINE\}`/);
  assert.match(packaging, /checkGlibcBaseline\(bytes, "ocd"\)/);
  const setup = await readFile(
    new URL(
      "../.github/actions/setup-open-compute/action.yml",
      import.meta.url,
    ),
    "utf8",
  );
  const dryRun = await readFile(localDryRunDockerfilePath, "utf8");
  const workflow = await readFile(releaseWorkflowPath, "utf8");
  assert.match(workflow, /rust-cache-key: package\n.*\n\s+zig: "true"/);
  for (const source of [setup, dryRun]) {
    assert.deepEqual(
      [...new Set(source.match(/ziglang\.org\/download\/[0-9.]+\//g))],
      ["ziglang.org/download/0.14.1/"],
    );
    assert.deepEqual(
      [
        ...new Set(
          source.match(/cargo-zigbuild\/releases\/download\/v[0-9.]+\//g),
        ),
      ],
      ["cargo-zigbuild/releases/download/v0.24.1/"],
    );
  }
});

test("installer refuses a host below the Linux glibc baseline before downloading the binary", async () => {
  const root = await mkdtemp(join(tmpdir(), "oc-install-glibc-test-"));
  const commands = join(root, "commands");
  await mkdir(commands);
  await writeTargetCommands(commands);
  await writeTestCommand(
    commands,
    "getconf",
    '#!/bin/sh\n[ "$1" = "GNU_LIBC_VERSION" ] || exit 2\n[ -n "$OPEN_COMPUTE_TEST_GLIBC" ] || exit 1\nprintf \'glibc %s\\n\' "$OPEN_COMPUTE_TEST_GLIBC"\n',
  );
  const target = "linux-x64";
  const asset = `ocd-v1.2.3-${target}`;
  const release = join(root, "releases/v1.2.3");
  const binary = Buffer.from(
    '#!/bin/sh\n[ "$1" = "--version" ] || exit 2\nprintf \'ocd 1.2.3\\n\'\n',
  );
  const manifest = Buffer.from(
    `${JSON.stringify(
      {
        version: "1.2.3",
        tag: "v1.2.3",
        artifacts: [
          { target: "darwin-arm64" },
          { target, filename: asset, glibc: "2.34" },
        ],
      },
      null,
      2,
    )}\n`,
  );
  await mkdir(release, { recursive: true });
  await writeFile(join(release, "release.json"), manifest);
  await writeFile(
    join(release, "SHA256SUMS"),
    `${sha256(manifest)}  release.json\n${sha256(binary)}  ${asset}\n`,
  );
  const install = (home, glibc) =>
    execFileAsync("/bin/sh", [installerPath], {
      env: {
        ...process.env,
        HOME: home,
        OPEN_COMPUTE_RELEASE_DOWNLOAD_BASE: `file://${join(root, "releases")}`,
        OPEN_COMPUTE_RELEASE_TAG: "v1.2.3",
        OPEN_COMPUTE_TEST_ARCH: "x86_64",
        OPEN_COMPUTE_TEST_OS: "Linux",
        OPEN_COMPUTE_TEST_UID: "1000",
        OPEN_COMPUTE_TEST_GLIBC: glibc,
        SHELL: "/bin/sh",
        PATH: `${commands}:${process.env.PATH ?? ""}`,
      },
    });
  try {
    // The binary asset is absent, so reaching the download would fail differently.
    await assert.rejects(
      install(join(root, "old-home"), "2.28"),
      /requires glibc 2\.34 or newer; this host has glibc 2\.28/,
    );
    await assert.rejects(
      install(join(root, "musl-home"), ""),
      /does not report a glibc version/,
    );
    await writeFile(join(release, asset), binary, { mode: 0o755 });
    const result = await install(join(root, "new-home"), "2.34");
    assert.match(result.stderr, /installed 1\.2\.3/);
  } finally {
    await rm(root, { recursive: true, force: true });
  }
});

test("verifyPackageArtifact parses windows-x64 report destinations with win32.basename on POSIX hosts", async () => {
  const root = await mkdtemp(join(tmpdir(), "oc-win-basename-test-"));
  const identity = {
    version: "0.5.0",
    revision: "a".repeat(40),
    workerd: "v1.20261201.1-open-compute-r28.6c573ed5a",
    workerdLockSha256: "b".repeat(64),
  };
  const payload = Buffer.from("fake-release-binary");
  const writeArtifact = async (target, destination) => {
    const filename = targetExecutableName(
      `ocd-v${identity.version}-${target}`,
      target,
    );
    await writeFile(join(root, filename), payload);
    await writeFile(
      join(root, `release-report-${target}.json`),
      JSON.stringify({
        schemaVersion: 1,
        destination,
        target,
        version: identity.version,
        revision: identity.revision,
        workerd: identity.workerd,
        workerdLockSha256: identity.workerdLockSha256,
        bytes: payload.length,
        sha256: sha256(payload),
      }),
    );
  };
  try {
    await writeArtifact(
      "windows-x64",
      "D:\\a\\open-compute\\open-compute\\.temp\\release\\ocd-v0.5.0-windows-x64.exe",
    );
    const verified = await verifyPackageArtifact(root, "windows-x64", identity);
    assert.equal(verified.report.target, "windows-x64");

    await writeArtifact(
      "windows-x64",
      "D:\\a\\open-compute\\open-compute\\.temp\\release\\wrong-name.exe",
    );
    await assert.rejects(
      verifyPackageArtifact(root, "windows-x64", identity),
      /windows-x64 package report does not match the immutable release inputs/,
    );

    await writeArtifact(
      "linux-x64",
      "D:\\a\\open-compute\\open-compute\\.temp\\release\\ocd-v0.5.0-linux-x64",
    );
    await assert.rejects(
      verifyPackageArtifact(root, "linux-x64", identity),
      /linux-x64 package report does not match the immutable release inputs/,
    );
  } finally {
    await rm(root, { recursive: true, force: true });
  }
});
