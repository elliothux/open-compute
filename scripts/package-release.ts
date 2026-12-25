import { randomUUID } from "node:crypto";
import { link, mkdtemp, open, readFile, rm, unlink } from "node:fs/promises";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { prepareCaddy } from "./caddy-archive.ts";
import { checkGlibcBaseline, LINUX_GLIBC_BASELINE } from "./glibc-baseline.ts";
import { checkPeX64 } from "./pe-check.ts";
import { verifyReleaseExecutable } from "./verify-release-executable.ts";
import {
  absoluteDestination,
  cargoTargetDirectory,
  command,
  prepareWorkerd,
  sha256,
  sourceArguments,
  targetExecutableName,
} from "./workerd-archive.ts";

const input = sourceArguments(process.argv.slice(2));
const destination = await absoluteDestination(input.destination);
const buildDirectory = cargoTargetDirectory(process.env.CARGO_TARGET_DIR);
if (command("git", ["status", "--porcelain", "--untracked-files=all"]).trim()) {
  throw new Error("release packaging requires a clean checkout");
}
const revision = command("git", ["rev-parse", "--verify", "HEAD"]).trim();
const work = await mkdtemp(join(tmpdir(), "open-compute-release-"));
let ownsTemporary = false;
const temporary = join(
  dirname(destination),
  `.ocd-${randomUUID()}${process.platform === "win32" ? ".exe" : ""}`,
);
try {
  const pin = await prepareWorkerd(work, input.archive, input.download);
  const caddy =
    process.env.OPEN_COMPUTE_BUILD_CADDY ??
    (input.download
      ? (await prepareCaddy(work, undefined, true)).binary
      : undefined);
  if (!caddy)
    throw new Error("prepare Caddy or explicitly package with --download");
  const target = {
    "darwin-arm64": "aarch64-apple-darwin",
    "darwin-x64": "x86_64-apple-darwin",
    "linux-arm64": "aarch64-unknown-linux-gnu",
    "linux-x64": "x86_64-unknown-linux-gnu",
    "windows-x64": "x86_64-pc-windows-msvc",
  }[pin.target];
  if (!target) throw new Error("unsupported native Cargo target");
  const buildEnvironment = {
    ...process.env,
    OPEN_COMPUTE_BUILD_WORKERD_ARCHIVE: pin.archive,
    OPEN_COMPUTE_TEST_WORKERD: pin.binary,
    OPEN_COMPUTE_BUILD_CADDY: caddy,
  };
  command("bun", ["run", "build"], buildEnvironment);
  command("bun", ["run", "check:generated"]);
  // A Linux toolchain links against the host glibc and libstdc++, so a
  // binary built on a current distribution does not start on the baseline.
  // cargo-zigbuild links against the baseline glibc stubs and a static libc++.
  const linux = pin.target.startsWith("linux-");
  const windows = pin.target.startsWith("windows-");
  const existingRustflags = process.env.RUSTFLAGS?.trim() ?? "";
  // Env RUSTFLAGS overrides .cargo/config.toml, so preserve caller flags
  // while keeping static MSVC CRT linkage enabled for Windows releases.
  const hasStaticCrt = /(?:^|[=,\s])\+crt-static(?:[,\s]|$)/.test(
    existingRustflags,
  );
  command(
    "cargo",
    [
      linux ? "zigbuild" : "build",
      "--locked",
      "--release",
      "--timings",
      "--target",
      linux ? `${target}.${LINUX_GLIBC_BASELINE}` : target,
      "-p",
      "open-compute-service",
      "--bin",
      "ocd",
    ],
    {
      ...buildEnvironment,
      OPEN_COMPUTE_GIT_REVISION: revision,
      // CI may isolate release dependencies from debug/test artifacts. The
      // exact native target below still prevents selecting unrelated output.
      CARGO_TARGET_DIR: buildDirectory,
      ...(windows && !hasStaticCrt
        ? {
            RUSTFLAGS: [existingRustflags, "-C target-feature=+crt-static"]
              .filter(Boolean)
              .join(" "),
          }
        : {}),
    },
  );
  const source = join(
    buildDirectory,
    target,
    "release",
    targetExecutableName("ocd", pin.target),
  );
  const bytes = await readFile(source);
  if (linux) {
    checkGlibcBaseline(bytes, "ocd");
    checkGlibcBaseline(await readFile(pin.binary), "workerd");
  }
  if (windows) {
    checkPeX64(bytes, "ocd.exe");
    checkPeX64(await readFile(pin.binary), "workerd.exe");
    checkPeX64(await readFile(caddy), "caddy.exe");
  }
  const file = await open(temporary, "wx", windows ? 0o600 : 0o500);
  ownsTemporary = true;
  try {
    await file.writeFile(bytes);
    if (!windows) await file.chmod(0o555);
    await file.sync();
  } finally {
    await file.close();
  }
  const version = await verifyReleaseExecutable(temporary, work, revision, pin);
  if (
    command("git", ["status", "--porcelain", "--untracked-files=all"]).trim() ||
    command("git", ["rev-parse", "--verify", "HEAD"]).trim() !== revision
  ) {
    throw new Error("source changed during release packaging");
  }
  const size = bytes.length;
  await link(temporary, destination); // Atomic, same-filesystem, and refuses every existing destination.
  await unlink(temporary);
  if (process.platform !== "win32") {
    const parent = await open(dirname(destination), "r");
    try {
      await parent.sync();
    } finally {
      await parent.close();
    }
  }
  console.log(
    JSON.stringify({
      schemaVersion: 1,
      destination,
      target: pin.target,
      version,
      revision,
      workerd: pin.release,
      workerdLockSha256: pin.lockSha256,
      bytes: size,
      sha256: sha256(bytes),
    }),
  );
} finally {
  if (ownsTemporary) await rm(temporary, { force: true });
  await rm(work, { recursive: true, force: true });
}
