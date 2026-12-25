import { spawnSync } from "node:child_process";
import { createHash } from "node:crypto";
import { lstat, open, readFile, realpath } from "node:fs/promises";
import { dirname, isAbsolute, join, parse, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { gunzipSync } from "node:zlib";

export const repository = fileURLToPath(new URL("../", import.meta.url));
const maxArchive = 64 * 1024 * 1024;
const maxBinary = 256 * 1024 * 1024;

export function sha256(bytes: Uint8Array): string {
  return createHash("sha256").update(bytes).digest("hex");
}

export function hostTarget(): string {
  const os =
    process.platform === "darwin"
      ? "darwin"
      : process.platform === "linux"
        ? "linux"
        : process.platform === "win32"
          ? "windows"
          : "";
  const arch =
    process.arch === "arm64" ? "arm64" : process.arch === "x64" ? "x64" : "";
  if (!os || !arch) throw new Error("unsupported release host");
  return `${os}-${arch}`;
}

/** Resolve a native runtime binary file name for the selected target. */
export function targetExecutableName(
  name: string,
  target = hostTarget(),
): string {
  return target.startsWith("windows-") ? `${name}.exe` : name;
}

function record(value: unknown): Record<string, unknown> {
  if (typeof value !== "object" || value === null || Array.isArray(value))
    throw new Error("invalid workerd pin");
  return value as Record<string, unknown>;
}

function string(value: unknown): string {
  if (typeof value !== "string" || !value)
    throw new Error("invalid workerd pin field");
  return value;
}

async function formalLock(): Promise<{
  bytes: Buffer;
  lock: Record<string, unknown>;
}> {
  const bytes = await readFile(
    join(repository, "packages/runtime/workerd.lock.json"),
  );
  return {
    bytes,
    lock: record(JSON.parse(bytes.toString("utf8")) as unknown),
  };
}

export async function loadPin(target = hostTarget()) {
  if (
    ![
      "darwin-arm64",
      "darwin-x64",
      "linux-arm64",
      "linux-x64",
      "windows-x64",
    ].includes(target)
  ) {
    throw new Error("unsupported workerd target");
  }
  const { bytes, lock } = await formalLock();
  const entry = record(record(lock.targets)[target]);
  const source = record(lock.source);
  const sourceRepository = string(source.repository);
  const upstreamBase = string(source.upstreamBase);
  const buildInputs = record(source.buildInputs);
  for (const name of ["bazel", "target", "mode", "strip", "macosExecRustStrip"])
    string(buildInputs[name]);
  if (
    sourceRepository !== "https://github.com/elliothux/workerd" ||
    buildInputs.target !== "//src/workerd/server:workerd" ||
    buildInputs.mode !== "opt" ||
    buildInputs.strip !== "always" ||
    buildInputs.macosExecRustStrip !== "none" ||
    !/^[a-f0-9]{40}$/.test(upstreamBase) ||
    !/^[a-f0-9]{40}$/.test(string(lock.revision)) ||
    Object.keys(buildInputs).length > 64 ||
    Object.entries(buildInputs).some(
      ([key, value]) =>
        !key ||
        key.length > 128 ||
        typeof value !== "string" ||
        !value ||
        value.length > 2048 ||
        /[\u0000-\u001f\u007f]/.test(key + value),
    )
  ) {
    throw new Error("formal workerd pin has invalid fork provenance");
  }
  const release = string(lock.release);
  const archiveName = string(entry.archiveName);
  const archiveUrl = string(entry.archiveUrl);
  const archiveSha256 = string(entry.archiveSha256);
  const binarySha256 = string(entry.binarySha256);
  const expectedVersion = string(lock.expectedVersionOutput);
  const expectedName = `workerd-${target.replace("-x64", "-64")}.gz`;
  if (
    lock.schemaVersion !== 4 ||
    !/^[A-Za-z0-9][A-Za-z0-9._-]{0,127}$/.test(release) ||
    archiveName !== expectedName ||
    archiveUrl !==
      `${sourceRepository}/releases/download/${release}/${archiveName}` ||
    !/^[a-f0-9]{64}$/.test(archiveSha256) ||
    !/^[a-f0-9]{64}$/.test(binarySha256)
  ) {
    throw new Error(
      "formal workerd pin does not match the target/source contract",
    );
  }
  const catalog = record(lock.compatibilityCatalog);
  const catalogSchemaVersion = catalog.schemaVersion;
  const catalogSha256 = string(catalog.sha256);
  const binaryMaximumCompatibilityDate = string(
    lock.binaryMaximumCompatibilityDate,
  );
  if (
    catalogSchemaVersion !== 1 ||
    !/^[a-f0-9]{64}$/.test(catalogSha256) ||
    !/^\d{4}-\d{2}-\d{2}$/.test(binaryMaximumCompatibilityDate)
  ) {
    throw new Error("formal workerd compatibility catalog pin is invalid");
  }
  return {
    target,
    release,
    archiveName,
    archiveUrl,
    archiveSha256,
    binarySha256,
    expectedVersion,
    binaryMaximumCompatibilityDate,
    catalogSchemaVersion,
    catalogSha256,
    lockSha256: sha256(bytes),
  };
}

export async function loadPyodidePin() {
  const { lock } = await formalLock();
  const pin = record(lock.pyodideBundle);
  const source = record(lock.source);
  const buildInputs = record(source.buildInputs);
  const version = string(pin.version);
  const fileName = string(pin.fileName);
  const archiveName = string(pin.archiveName);
  const archiveSha256 = string(pin.archiveSha256);
  const bundleSha256 = string(pin.bundleSha256);
  const versionSeparator = version.indexOf("_");
  const pyodideVersion =
    versionSeparator > 0 ? version.slice(0, versionSeparator) : "";
  if (
    lock.schemaVersion !== 4 ||
    !/^[A-Za-z0-9._-]{1,128}$/.test(version) ||
    !/^\d+\.\d+\.\d+$/.test(pyodideVersion) ||
    fileName !== `pyodide_${version}.capnp.bin` ||
    archiveName !== `${fileName}.gz` ||
    !/^[a-f0-9]{64}$/.test(archiveSha256) ||
    !/^[a-f0-9]{64}$/.test(bundleSha256) ||
    buildInputs.pyodideBundleTarget !==
      `//src/pyodide:pyodide.capnp.bin@rule@${pyodideVersion}` ||
    buildInputs.pyodideBundleArchive !==
      "Bun 1.3.14 node:zlib gzipSync level 9; mtime 0; no filename; OS 255"
  ) {
    throw new Error("formal Pyodide bundle pin is invalid");
  }
  return {
    version,
    fileName,
    archiveName,
    archiveSha256,
    bundleSha256,
  };
}

export async function absoluteDestination(path: string): Promise<string> {
  if (
    !isAbsolute(path) ||
    /[\r\n]/.test(path) ||
    path.split(/[\\/]/).includes("..") ||
    parse(path).root === path
  ) {
    throw new Error(
      "destination must be an explicit absolute non-root path without '..'",
    );
  }
  let parent = dirname(path);
  const ancestors: string[] = [];
  while (parent !== parse(parent).root) {
    ancestors.push(parent);
    parent = dirname(parent);
  }
  for (const ancestor of ancestors.reverse()) {
    const metadata = await lstat(ancestor);
    const systemAlias =
      process.platform === "darwin" &&
      ["/var", "/tmp"].includes(ancestor) &&
      (await realpath(ancestor)) === `/private${ancestor}`;
    if (!metadata.isDirectory() && !systemAlias)
      throw new Error("destination must not have symlink ancestors");
  }
  try {
    await lstat(path);
  } catch (error) {
    if (error instanceof Error && "code" in error && error.code === "ENOENT")
      return resolve(path);
    throw error;
  }
  throw new Error("destination already exists; overwrite is forbidden");
}

export function cargoTargetDirectory(path: string | undefined): string {
  if (path === undefined) return join(repository, "target");
  if (!isAbsolute(path) || parse(path).root === path) {
    throw new Error("CARGO_TARGET_DIR must be an absolute non-root path");
  }
  return resolve(path);
}

export function command(
  program: string,
  args: string[],
  environment = process.env,
): string {
  const result = spawnSync(program, args, {
    cwd: repository,
    env: environment,
    encoding: "utf8",
    maxBuffer: 4 * 1024 * 1024,
  });
  process.stderr.write(result.stderr ?? "");
  if (result.error || result.status !== 0) {
    throw new Error(`${program} failed`);
  }
  return result.stdout;
}

/** Download one formally pinned bounded release asset. */
export async function downloadBounded(
  url: string,
  maximum: number,
  name: string,
): Promise<Buffer> {
  const response = await fetch(url, { signal: AbortSignal.timeout(120_000) });
  if (!response.ok || !response.body)
    throw new Error(`pinned ${name} download failed`);
  const chunks: Uint8Array[] = [];
  let total = 0;
  for await (const chunk of response.body) {
    total += chunk.byteLength;
    if (total > maximum) throw new Error(`${name} download exceeds its bound`);
    chunks.push(chunk);
  }
  return Buffer.concat(chunks);
}

export async function prepareWorkerd(
  directory: string,
  archivePath: string | undefined,
  download: boolean,
) {
  if (download && archivePath !== undefined)
    throw new Error("choose at most one of --archive ABS or --download");
  const pin = await loadPin();
  let archive: Buffer;
  if (archivePath !== undefined) {
    if (!isAbsolute(archivePath) || !(await lstat(archivePath)).isFile())
      throw new Error("archive must be an absolute regular file");
    if ((await lstat(archivePath)).size > maxArchive)
      throw new Error("archive exceeds the size bound");
    archive = await readFile(archivePath);
  } else if (download) {
    // The only runtime download path is this explicitly requested build-time operation.
    archive = await downloadBounded(
      pin.archiveUrl,
      maxArchive,
      "workerd archive",
    );
  } else
    throw new Error(
      "provide a verified --archive or explicitly use --download",
    );
  if (archive.length > maxArchive || sha256(archive) !== pin.archiveSha256)
    throw new Error("archive SHA-256 does not match the formal pin");
  const binary = gunzipSync(archive, { maxOutputLength: maxBinary });
  if (sha256(binary) !== pin.binarySha256)
    throw new Error("binary SHA-256 does not match the formal pin");
  const outputArchive = join(directory, pin.archiveName);
  const outputBinary = join(
    directory,
    targetExecutableName("workerd", pin.target),
  );
  for (const [path, bytes, mode] of [
    [outputArchive, archive, 0o400],
    [outputBinary, binary, 0o500],
  ] as const) {
    const file = await open(path, "wx", 0o600);
    try {
      await file.writeFile(bytes);
      if (process.platform !== "win32") await file.chmod(mode);
      await file.sync();
    } finally {
      await file.close();
    }
  }
  const version = spawnSync(outputBinary, ["--version"], {
    encoding: "utf8",
    timeout: 20_000,
    killSignal: "SIGKILL",
    maxBuffer: 4096,
  });
  if (
    version.error ||
    version.status !== 0 ||
    version.stdout.trim() !== pin.expectedVersion
  ) {
    throw new Error("verified workerd failed the host version probe");
  }
  return { ...pin, archive: outputArchive, binary: outputBinary };
}

export function sourceArguments(args: string[]): {
  destination: string;
  archive: string | undefined;
  download: boolean;
} {
  let destination: string | undefined;
  let archive: string | undefined;
  let download = false;
  for (let i = 0; i < args.length; i++) {
    const argument = args[i];
    if (argument === "--download" && !download) download = true;
    else if (
      (argument === "--dest" && destination === undefined) ||
      (argument === "--archive" && archive === undefined)
    ) {
      const value = args[++i];
      if (!value || !isAbsolute(value))
        throw new Error("source and destination paths must be absolute");
      if (argument === "--dest") destination = value;
      else archive = value;
    } else throw new Error("usage: --dest ABS [--archive ABS | --download]");
  }
  if (
    !destination ||
    !isAbsolute(destination) ||
    (download && archive !== undefined)
  ) {
    throw new Error("usage: --dest ABS [--archive ABS | --download]");
  }
  return { destination, archive, download };
}
