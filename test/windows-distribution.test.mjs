import assert from "node:assert/strict";
import { execFile } from "node:child_process";
import { realpathSync } from "node:fs";
import {
  mkdir,
  mkdtemp,
  readFile,
  rm,
  stat,
  symlink,
  writeFile,
} from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { test } from "node:test";
import { fileURLToPath, pathToFileURL } from "node:url";
import { promisify } from "node:util";
import {
  packageTargets,
  releaseTargets,
  verifyPackageArtifact,
} from "../scripts/assemble-release.ts";
import { checkPeX64, readPeImports } from "../scripts/pe-check.ts";
import { verifyReleaseExecutable } from "../scripts/verify-release-executable.ts";
import { sha256 } from "../scripts/workerd-archive.ts";

const execFileAsync = promisify(execFile);
const installPs1Path = fileURLToPath(
  new URL("../scripts/install.ps1", import.meta.url),
);

function syntheticPe({
  machine = 0x8664,
  optionalMagic = 0x020b,
  peSignature = 0x00004550,
  mzMagic = 0x5a4d,
  peOffset = 0x80,
  optionalHeaderSize = 0xf0,
} = {}) {
  const buffer = Buffer.alloc(Math.max(peOffset, 0x80) + 26);
  buffer.writeUInt16LE(mzMagic, 0);
  buffer.writeUInt32LE(peOffset, 0x3c);
  buffer.writeUInt32LE(peSignature, peOffset);
  buffer.writeUInt16LE(machine, peOffset + 4);
  buffer.writeUInt16LE(optionalHeaderSize, peOffset + 20);
  buffer.writeUInt16LE(optionalMagic, peOffset + 24);
  return buffer;
}

test("checkPeX64 validates PE32+ x64 headers and rejects invalid binaries", () => {
  assert.doesNotThrow(() => checkPeX64(syntheticPe(), "ocd.exe"));
  assert.throws(() => checkPeX64(Buffer.alloc(32), "tiny.exe"), /too small/);
  assert.throws(
    () => checkPeX64(syntheticPe({ mzMagic: 0x0000 }), "bad-mz.exe"),
    /MZ signature/,
  );
  assert.throws(
    () => checkPeX64(syntheticPe({ peOffset: 4 }), "bad-offset.exe"),
    /header offset/,
  );
  assert.throws(
    () => checkPeX64(syntheticPe({ peSignature: 0x1234 }), "bad-sig.exe"),
    /PE signature/,
  );
  assert.throws(
    () => checkPeX64(syntheticPe({ machine: 0xaa64 }), "arm64.exe"),
    /not an x64 PE/,
  );
  assert.throws(
    () => checkPeX64(syntheticPe({ machine: 0x014c }), "x86.exe"),
    /not an x64 PE/,
  );
  assert.throws(
    () => checkPeX64(syntheticPe({ optionalMagic: 0x010b }), "pe32.exe"),
    /not a PE32\+/,
  );
  assert.throws(
    () => checkPeX64(Buffer.from("\x7fELF" + "\0".repeat(128)), "linux"),
    /MZ signature/,
  );
});

function syntheticPeWithImports({
  imports = [],
  delayImports = [],
  importTableRvaOverride,
  delayImportAttrs = 1,
} = {}) {
  const peOffset = 0x80;
  const optionalHeaderOffset = peOffset + 24;
  const optionalHeaderSize = 0xf0;
  const sectionTableOffset = optionalHeaderOffset + optionalHeaderSize;
  const sectionRawOffset = 0x200;
  const sectionVirtualAddress = 0x1000;

  const rdataParts = [];
  let cursor = 0;
  const alloc = (buf) => {
    const rva = sectionVirtualAddress + cursor;
    rdataParts.push(buf);
    cursor += buf.length;
    return rva;
  };

  let importTableRva = 0;
  if (imports.length > 0) {
    const nameRvas = imports.map((dll) =>
      alloc(Buffer.from(`${dll}\0`, "ascii")),
    );
    const table = Buffer.alloc((imports.length + 1) * 20);
    for (let i = 0; i < imports.length; i += 1) {
      table.writeUInt32LE(nameRvas[i], i * 20 + 12);
    }
    importTableRva = alloc(table);
  }

  let delayImportTableRva = 0;
  if (delayImports.length > 0) {
    const nameRvas = delayImports.map((dll) =>
      alloc(Buffer.from(`${dll}\0`, "ascii")),
    );
    const table = Buffer.alloc((delayImports.length + 1) * 32);
    for (let i = 0; i < delayImports.length; i += 1) {
      table.writeUInt32LE(delayImportAttrs, i * 32);
      table.writeUInt32LE(nameRvas[i], i * 32 + 4);
    }
    delayImportTableRva = alloc(table);
  }

  if (importTableRvaOverride !== undefined) {
    importTableRva = importTableRvaOverride;
  }

  const rdata = Buffer.concat(rdataParts);
  const buffer = Buffer.alloc(sectionRawOffset + Math.max(rdata.length, 0x20));
  buffer.writeUInt16LE(0x5a4d, 0);
  buffer.writeUInt32LE(peOffset, 0x3c);
  buffer.writeUInt32LE(0x00004550, peOffset);
  buffer.writeUInt16LE(0x8664, peOffset + 4);
  buffer.writeUInt16LE(1, peOffset + 6);
  buffer.writeUInt16LE(optionalHeaderSize, peOffset + 20);
  buffer.writeUInt16LE(0x020b, optionalHeaderOffset);
  buffer.writeUInt32LE(16, optionalHeaderOffset + 108);
  if (importTableRva !== 0) {
    buffer.writeUInt32LE(importTableRva, optionalHeaderOffset + 112 + 8);
  }
  if (delayImportTableRva !== 0) {
    buffer.writeUInt32LE(
      delayImportTableRva,
      optionalHeaderOffset + 112 + 13 * 8,
    );
  }

  Buffer.from(".rdata\0\0", "ascii").copy(buffer, sectionTableOffset);
  buffer.writeUInt32LE(rdata.length, sectionTableOffset + 8);
  buffer.writeUInt32LE(sectionVirtualAddress, sectionTableOffset + 12);
  buffer.writeUInt32LE(rdata.length, sectionTableOffset + 16);
  buffer.writeUInt32LE(sectionRawOffset, sectionTableOffset + 20);
  rdata.copy(buffer, sectionRawOffset);
  return buffer;
}

test("checkPeX64 validates standard and delay-load import tables", () => {
  const clean = syntheticPeWithImports({
    imports: ["kernel32.dll", "api-ms-win-crt-runtime-l1-1-0.dll"],
  });
  assert.deepEqual(readPeImports(clean, "clean.exe"), [
    "kernel32.dll",
    "api-ms-win-crt-runtime-l1-1-0.dll",
  ]);
  assert.doesNotThrow(() => checkPeX64(clean, "clean.exe"));

  const inboxCpp = syntheticPeWithImports({
    imports: ["msvcp_win.dll", "msvcrt.dll"],
  });
  assert.doesNotThrow(() => checkPeX64(inboxCpp, "inbox.exe"));

  const redistCases = [
    "VCRUNTIME140.dll",
    "vcruntime140_1.dll",
    "VCRUNTIME140D.dll",
    "MSVCP140.dll",
    "msvcp140_1.dll",
    "MSVCP140_ATOMIC_WAIT.dll",
    "msvcr120.dll",
    "vcomp140.dll",
    "concrt140.dll",
    "mfc140u.dll",
  ];
  for (const dll of redistCases) {
    assert.throws(
      () =>
        checkPeX64(syntheticPeWithImports({ imports: [dll] }), `bad-${dll}`),
      new RegExp(`non-inbox MSVC redistributable DLL.*${dll}`, "i"),
    );
  }

  const delayRedist = syntheticPeWithImports({
    imports: ["kernel32.dll"],
    delayImports: ["MSVCP140.dll"],
  });
  assert.deepEqual(readPeImports(delayRedist, "delay.exe"), [
    "kernel32.dll",
    "MSVCP140.dll",
  ]);
  assert.throws(
    () => checkPeX64(delayRedist, "delay.exe"),
    /non-inbox MSVC redistributable DLL.*MSVCP140\.dll/,
  );

  const legacyDelay = syntheticPeWithImports({
    delayImports: ["kernel32.dll"],
    delayImportAttrs: 0,
  });
  assert.throws(
    () => checkPeX64(legacyDelay, "legacy-delay.exe"),
    /legacy VA delay-import/,
  );

  const malformedRva = syntheticPeWithImports({
    importTableRvaOverride: 0x99999,
  });
  assert.throws(
    () => checkPeX64(malformedRva, "bad-rva.exe"),
    /invalid PE import table RVA/,
  );
});

test("verifyPackageArtifact supports windows-x64 .exe artifacts within the four-target releaseTargets", async () => {
  assert.deepEqual(releaseTargets, [
    "darwin-arm64",
    "linux-arm64",
    "linux-x64",
    "windows-x64",
  ]);
  assert.deepEqual(packageTargets, releaseTargets);
  const root = await mkdtemp(join(tmpdir(), "oc-win-pkg-"));
  try {
    const identity = {
      version: "1.2.3",
      revision: "0123456789abcdef0123456789abcdef01234567",
      workerd: "v1.20260830.1",
      workerdLockSha256: "a".repeat(64),
    };
    const filename = "ocd-v1.2.3-windows-x64.exe";
    const bytes = syntheticPe();
    await writeFile(join(root, filename), bytes);
    await writeFile(
      join(root, "release-report-windows-x64.json"),
      JSON.stringify({
        schemaVersion: 1,
        destination: `C:\\build\\${filename}`,
        target: "windows-x64",
        ...identity,
        bytes: bytes.length,
        sha256: sha256(bytes),
      }),
    );
    const verified = await verifyPackageArtifact(root, "windows-x64", identity);
    assert.equal(verified.report.target, "windows-x64");
    assert.equal(verified.bytes.length, bytes.length);

    const badExe = join(root, "not-pe.exe");
    await writeFile(badExe, "not a pe binary".padEnd(128, "x"));
    await assert.rejects(
      verifyReleaseExecutable(badExe, root, identity.revision, {
        expectedVersion: "v1",
        lockSha256: identity.workerdLockSha256,
      }),
      /MZ signature/,
    );
  } finally {
    await rm(root, { recursive: true, force: true });
  }
});

async function compileFakeOcdExe(
  outputPath,
  version,
  { exitCode = 0, stderr = "" } = {},
) {
  const csc = join(
    process.env.SystemRoot ?? "C:\\Windows",
    "Microsoft.NET\\Framework64\\v4.0.30319\\csc.exe",
  );
  const sourcePath = `${outputPath}.cs`;
  const escapedStderr = JSON.stringify(stderr);
  await writeFile(
    sourcePath,
    `using System;
class Program {
  static int Main(string[] args) {
    if (args.Length == 1 && args[0] == "--version") {
      if (${exitCode} != 0) {
        if (${escapedStderr}.Length > 0) {
          Console.Error.WriteLine(${escapedStderr});
        }
        return ${exitCode};
      }
      Console.WriteLine("ocd ${version}");
      return 0;
    }
    return 2;
  }
}
`,
  );
  await execFileAsync(csc, [
    "/nologo",
    "/platform:x64",
    `/out:${outputPath}`,
    sourcePath,
  ]);
  await rm(sourcePath);
}

test(
  "install.ps1 passes AST parse, dry-run, guardrails, and offline file:// install lifecycle",
  { skip: process.platform !== "win32" },
  async () => {
    const { stdout: parseResult } = await execFileAsync("powershell.exe", [
      "-NoProfile",
      "-NonInteractive",
      "-Command",
      `$t = $null; $e = $null; [void][System.Management.Automation.Language.Parser]::ParseFile('${installPs1Path}', [ref]$t, [ref]$e); Write-Output $e.Count`,
    ]);
    assert.equal(parseResult.trim(), "0");

    const root = realpathSync.native(
      await mkdtemp(join(tmpdir(), "oc-install-ps1-")),
    );
    try {
      const localAppData = join(root, "LocalAppData");
      const customDest = join(root, "custom", "ocd.exe");
      const ocdRoot = join(localAppData, "OpenCompute");
      const receiptPath = join(ocdRoot, "install-receipt.json");
      const runInstall = (args, extraEnv = {}) =>
        execFileAsync(
          "powershell.exe",
          [
            "-NoProfile",
            "-NonInteractive",
            "-ExecutionPolicy",
            "Bypass",
            "-File",
            installPs1Path,
            ...args,
          ],
          {
            env: {
              ...process.env,
              LOCALAPPDATA: localAppData,
              ...extraEnv,
            },
          },
        );

      // Dry-run prints plan without creating files.
      const dryRun = await runInstall(["-Tag", "v1.2.3", "-DryRun"]);
      assert.match(dryRun.stderr, /dry-run: target=windows-x64 tag=v1\.2\.3/);
      assert.match(dryRun.stderr, /dry-run: method=install\.ps1/);
      assert.match(dryRun.stderr, /ocd-v1\.2\.3-windows-x64\.exe/);
      await assert.rejects(stat(ocdRoot), { code: "ENOENT" });

      // Reject prerelease tag and unsupported channel.
      await assert.rejects(
        runInstall(["-Tag", "v1.2.3-rc.1", "-DryRun"]),
        /stable SemVer/,
      );
      await assert.rejects(
        runInstall(["-Tag", "v1.2.3", "-Channel", "nightly", "-DryRun"]),
        /unsupported channel/,
      );

      // Reject foreign existing file without receipt.
      await mkdir(join(root, "custom"), { recursive: true });
      await writeFile(customDest, "foreign");
      await assert.rejects(
        runInstall(["-Tag", "v1.2.3", "-InstallDest", customDest, "-DryRun"]),
        /without a matching install receipt/,
      );
      await rm(customDest);

      // Reject symlink / reparse point destination.
      const linkTarget = join(root, "target.exe");
      await writeFile(linkTarget, "target");
      await symlink(linkTarget, customDest);
      await assert.rejects(
        runInstall(["-Tag", "v1.2.3", "-InstallDest", customDest, "-DryRun"]),
        /reparse point/,
      );
      await rm(customDest);

      // Reject package-manager-owned receipt.
      await mkdir(ocdRoot, { recursive: true });
      await writeFile(
        receiptPath,
        JSON.stringify({
          schema_version: 1,
          version: "1.2.3",
          target: "windows-x64",
          binary_path: customDest,
          method: "winget",
          source: "winget",
          installed_at_ms: 1,
        }),
      );
      await assert.rejects(
        runInstall(["-Tag", "v1.2.4", "-InstallDest", customDest, "-DryRun"]),
        /package-manager-owned/,
      );
      await rm(receiptPath);

      // Build offline file:// release fixtures for v1.2.3 and v1.2.4.
      const releases = join(root, "releases");
      const downloadBase = pathToFileURL(releases).href;
      const writeRelease = async (version, options = {}) => {
        const tag = `v${version}`;
        const asset = `ocd-${tag}-windows-x64.exe`;
        const dir = join(releases, tag);
        await mkdir(dir, { recursive: true });
        const exePath = join(dir, asset);
        if (options.nonPe) {
          await writeFile(exePath, "not a pe executable".padEnd(128, "x"));
        } else {
          await compileFakeOcdExe(exePath, version, {
            exitCode: options.exitCode ?? 0,
            stderr: options.stderr ?? "",
          });
        }
        const binBytes = await readFile(exePath);
        const manifest = Buffer.from(
          JSON.stringify(
            {
              schemaVersion: 1,
              tag,
              version,
              artifacts: [
                {
                  target: "windows-x64",
                  filename: asset,
                  bytes: options.badBytes
                    ? binBytes.length + 1
                    : binBytes.length,
                  sha256: sha256(binBytes),
                },
              ],
            },
            null,
            2,
          ) + "\n",
        );
        await writeFile(join(dir, "release.json"), manifest);
        const binHash = options.badChecksum ? "0".repeat(64) : sha256(binBytes);
        await writeFile(
          join(dir, "SHA256SUMS"),
          `${sha256(manifest)}  release.json\n${binHash}  ${asset}\n`,
        );
      };

      // Reject bad checksum before modifying destination.
      await writeRelease("1.2.3", { badChecksum: true });
      await assert.rejects(
        runInstall([
          "-Tag",
          "v1.2.3",
          "-InstallDest",
          customDest,
          "-DownloadBase",
          downloadBase,
        ]),
        /checksum mismatch/,
      );
      await assert.rejects(stat(customDest), { code: "ENOENT" });

      // Reject non-PE binary even when checksum matches.
      await rm(join(releases, "v1.2.3"), { recursive: true });
      await writeRelease("1.2.3", { nonPe: true });
      await assert.rejects(
        runInstall([
          "-Tag",
          "v1.2.3",
          "-InstallDest",
          customDest,
          "-DownloadBase",
          downloadBase,
        ]),
        /MZ signature/,
      );
      await assert.rejects(stat(customDest), { code: "ENOENT" });

      // Surface hex exit code and stderr snippet when staged --version fails.
      await rm(join(releases, "v1.2.3"), { recursive: true });
      await writeRelease("1.2.3", {
        exitCode: -1073741515,
        stderr: "missing runtime dll\nsecond line",
      });
      await assert.rejects(
        runInstall([
          "-Tag",
          "v1.2.3",
          "-InstallDest",
          customDest,
          "-DownloadBase",
          downloadBase,
        ]),
        /staged ocd --version failed \(exit 0xC0000135\): missing runtime dll second line/,
      );
      await assert.rejects(stat(customDest), { code: "ENOENT" });

      // Valid install of v1.2.3 records UTF-8 (no BOM) receipt.
      await rm(join(releases, "v1.2.3"), { recursive: true });
      await writeRelease("1.2.3");
      await runInstall([
        "-Tag",
        "v1.2.3",
        "-InstallDest",
        customDest,
        "-DownloadBase",
        downloadBase,
      ]);
      const receiptBytes = await readFile(receiptPath);
      assert.notEqual(
        receiptBytes[0],
        0xef,
        "receipt must not have a UTF-8 BOM",
      );
      const receipt = JSON.parse(receiptBytes.toString("utf8"));
      assert.equal(receipt.schema_version, 1);
      assert.equal(receipt.version, "1.2.3");
      assert.equal(receipt.target, "windows-x64");
      assert.equal(receipt.binary_path, customDest);
      assert.equal(receipt.method, "install.ps1");
      assert.equal(typeof receipt.installed_at_ms, "number");
      assert.ok(receipt.installed_at_ms > 0);
      assert.equal(
        (await execFileAsync(customDest, ["--version"])).stdout.trim(),
        "ocd 1.2.3",
      );

      // Upgrade to v1.2.4 succeeds.
      await writeRelease("1.2.4");
      await runInstall([
        "-Tag",
        "v1.2.4",
        "-InstallDest",
        customDest,
        "-DownloadBase",
        downloadBase,
      ]);
      assert.equal(
        (await execFileAsync(customDest, ["--version"])).stdout.trim(),
        "ocd 1.2.4",
      );
      assert.equal(
        JSON.parse(await readFile(receiptPath, "utf8")).version,
        "1.2.4",
      );

      // Refuse downgrade back to v1.2.3 and preserve v1.2.4.
      await assert.rejects(
        runInstall([
          "-Tag",
          "v1.2.3",
          "-InstallDest",
          customDest,
          "-DownloadBase",
          downloadBase,
        ]),
        /refusing to downgrade from 1\.2\.4 to 1\.2\.3/,
      );
      assert.equal(
        (await execFileAsync(customDest, ["--version"])).stdout.trim(),
        "ocd 1.2.4",
      );
    } finally {
      await rm(root, { recursive: true, force: true });
    }
  },
);
