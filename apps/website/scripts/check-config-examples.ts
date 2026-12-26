/// <reference types="node" />
import {
  mkdtempSync,
  readdirSync,
  readFileSync,
  realpathSync,
  rmSync,
  statSync,
  symlinkSync,
  writeFileSync,
} from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join, relative, resolve } from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";

const scriptDir = dirname(fileURLToPath(import.meta.url));
const websiteRoot = dirname(scriptDir);
const repositoryRoot = dirname(dirname(websiteRoot));
const docsContentRoot = join(websiteRoot, "src/content/docs");
const englishDocsRoot = join(docsContentRoot, "docs");
const chineseDocsRoot = join(docsContentRoot, "zh/docs");

const allowedImportModules = new Set(["cf/config", "@cloudflare/config"]);
const allowedHelperNamespaces = new Set(["bindings", "exports", "triggers"]);
const allowedCallIdentifiers = new Set([
  "defineConfig",
  "defineWorker",
  "defineContainer",
]);
const disallowedIdentifiers = new Set([
  "Bun",
  "Deno",
  "Function",
  "class",
  "eval",
  "fetch",
  "function",
  "globalThis",
  "new",
  "process",
  "require",
]);

interface ConfigBlock {
  code: string;
  filePath: string;
  language: "en" | "zh";
  relativePage: string;
  startLine: number;
}

interface ValidationIssue {
  message?: string;
  path?: readonly (string | number)[];
}

interface ConfigValidationErrorLike extends Error {
  issues?: readonly ValidationIssue[];
}

interface ConfigLoaderApi {
  loadAndParseConfig: (
    configPath: string,
    ctx: { isPreview: boolean; mode: string },
  ) => Promise<{ config: unknown; dependencies?: Set<string> }>;
}

interface Token {
  kind: "ident" | "punct" | "string";
  value: string;
}

function filesBelow(directory: string): string[] {
  return readdirSync(directory)
    .flatMap((name) => {
      const path = join(directory, name);
      return statSync(path).isDirectory() ? filesBelow(path) : [path];
    })
    .sort();
}

function isCompleteConfigSnippet(code: string, fenceLang: string): boolean {
  const lang = fenceLang.split(/\s+/)[0]?.toLowerCase() ?? "";
  if (lang !== "ts" && lang !== "typescript" && lang !== "mts") return false;
  if (code.includes("cf/config") || code.includes("@cloudflare/config")) {
    return true;
  }
  const importsVite =
    /from\s+["']vite["']/.test(code) ||
    /from\s+["']@cloudflare\/vite-plugin["']/.test(code);
  return !importsVite && /\bexport\s+default\s+defineConfig\s*\(/.test(code);
}

function extractConfigBlocks(
  root: string,
  language: "en" | "zh",
): ConfigBlock[] {
  const blocks: ConfigBlock[] = [];
  for (const filePath of filesBelow(root)) {
    if (!/\.mdx?$/.test(filePath)) continue;
    const relativePage = relative(root, filePath).replaceAll("\\", "/");
    const lines = readFileSync(filePath, "utf8").split(/\r?\n/);
    let inFence = false;
    let fenceLang = "";
    let startLine = 0;
    let buffer: string[] = [];

    for (let index = 0; index < lines.length; index++) {
      const line = lines[index] ?? "";
      if (!inFence && line.startsWith("```")) {
        inFence = true;
        fenceLang = line.slice(3).trim();
        startLine = index + 1;
        buffer = [];
      } else if (inFence && /^```\s*$/.test(line)) {
        inFence = false;
        const code = buffer.join("\n");
        if (isCompleteConfigSnippet(code, fenceLang)) {
          blocks.push({
            code,
            filePath,
            language,
            relativePage,
            startLine,
          });
        }
      } else if (inFence) {
        buffer.push(line);
      }
    }
  }
  return blocks;
}

function tokenizeSnippet(code: string): { error?: string; tokens: Token[] } {
  const tokens: Token[] = [];
  let index = 0;

  while (index < code.length) {
    const ch = code[index] ?? "";
    const next = code[index + 1] ?? "";

    if (/\s/.test(ch)) {
      index++;
      continue;
    }
    if (ch === "/" && next === "/") {
      index += 2;
      while (index < code.length && code[index] !== "\n") index++;
      continue;
    }
    if (ch === "/" && next === "*") {
      const end = code.indexOf("*/", index + 2);
      if (end === -1) return { error: "unterminated block comment", tokens };
      index = end + 2;
      continue;
    }
    if (ch === "`") {
      return {
        error: "template literals are not allowed in config examples",
        tokens,
      };
    }
    if (ch === '"' || ch === "'") {
      const quote = ch;
      let end = index + 1;
      let value = "";
      while (end < code.length) {
        const cur = code[end] ?? "";
        if (cur === "\\") {
          value += code[end + 1] ?? "";
          end += 2;
          continue;
        }
        if (cur === quote) break;
        value += cur;
        end++;
      }
      if (end >= code.length) {
        return { error: "unterminated string literal", tokens };
      }
      tokens.push({ kind: "string", value });
      index = end + 1;
      continue;
    }
    if (/[A-Za-z_$]/.test(ch)) {
      let end = index + 1;
      while (end < code.length && /[A-Za-z0-9_$]/.test(code[end] ?? "")) end++;
      tokens.push({ kind: "ident", value: code.slice(index, end) });
      index = end;
      continue;
    }
    if (/[0-9]/.test(ch)) {
      let end = index + 1;
      while (end < code.length && /[0-9._]/.test(code[end] ?? "")) end++;
      index = end;
      continue;
    }
    tokens.push({ kind: "punct", value: ch });
    index++;
  }

  return { tokens };
}

/**
 * Statically inspect an extracted `cloudflare.config.ts` snippet before loading
 * it with `@cloudflare/config`. Rejects arbitrary code, dynamic imports, or
 * non-config module imports so the validator never executes ordinary snippets.
 */
function checkSnippetSafety(block: ConfigBlock): string | undefined {
  const { error, tokens } = tokenizeSnippet(block.code);
  if (error) return error;

  let hasDefaultExport = false;

  for (let i = 0; i < tokens.length; i++) {
    const token = tokens[i];
    if (!token) continue;
    const prev = tokens[i - 1];
    const next = tokens[i + 1];

    if (token.kind === "ident") {
      if (token.value === "import") {
        if (next?.kind === "punct" && next.value === "(") {
          return "dynamic import() is not allowed in config examples";
        }
        let cursor = i + 1;
        while (
          cursor < tokens.length &&
          !(
            tokens[cursor]?.kind === "ident" && tokens[cursor]?.value === "from"
          ) &&
          tokens[cursor]?.kind !== "string"
        ) {
          cursor++;
        }
        const specifier =
          tokens[cursor]?.kind === "string"
            ? tokens[cursor]
            : tokens[cursor + 1];
        if (
          specifier?.kind !== "string" ||
          !allowedImportModules.has(specifier.value)
        ) {
          return `disallowed import module ${JSON.stringify(specifier?.value ?? "")}`;
        }
      }

      if (
        token.value === "export" &&
        next?.kind === "ident" &&
        next.value === "default"
      ) {
        hasDefaultExport = true;
      }

      if (
        disallowedIdentifiers.has(token.value) &&
        !(next?.kind === "punct" && next.value === ":") &&
        !(prev?.kind === "punct" && prev.value === ".")
      ) {
        return `disallowed identifier ${JSON.stringify(token.value)} in config example`;
      }
    }

    if (token.kind === "punct" && token.value === "(") {
      if (prev?.kind === "ident") {
        const beforePrev = tokens[i - 2];
        const namespace = tokens[i - 3];
        if (beforePrev?.kind === "punct" && beforePrev.value === ".") {
          if (
            namespace?.kind !== "ident" ||
            !allowedHelperNamespaces.has(namespace.value)
          ) {
            return `disallowed member call ${namespace?.value ?? ""}.${prev.value}() in config example`;
          }
        } else if (!allowedCallIdentifiers.has(prev.value)) {
          return `disallowed call ${prev.value}() in config example`;
        }
      } else {
        return "disallowed call expression in config example";
      }
    }
  }

  if (!hasDefaultExport) {
    return "missing default export in cloudflare.config.ts example";
  }
  return undefined;
}

function formatLocation(block: ConfigBlock): string {
  return `[${block.language}] ${relative(repositoryRoot, block.filePath)}:${block.startLine}`;
}

function checkGeneratedMetadataSync(failures: string[]): void {
  const surface = JSON.parse(
    readFileSync(join(repositoryRoot, "packages/sdk/surface.json"), "utf8"),
  ) as {
    authority: { cloudflareSdkVersion: string };
    excludedOperations: readonly { operation: string }[];
    operations: readonly { path: string }[];
  };

  const capabilities = JSON.parse(
    readFileSync(
      join(repositoryRoot, "share/cloudflare-capabilities.json"),
      "utf8",
    ),
  ) as {
    products: Record<string, { members?: readonly unknown[] }>;
    source: { workers_types_version: string };
  };

  const totalMembers = Object.values(capabilities.products).reduce(
    (sum, product) => sum + (product.members?.length ?? 0),
    0,
  );
  const formattedTotal = totalMembers.toLocaleString("en-US");
  const sdkVersion = surface.authority.cloudflareSdkVersion;
  const typesVersion = capabilities.source.workers_types_version;

  const sdkDocs = [
    join(repositoryRoot, "packages/sdk/README.md"),
    join(englishDocsRoot, "platform/reference/sdk.md"),
    join(chineseDocsRoot, "platform/reference/sdk.md"),
    join(englishDocsRoot, "containers/index.md"),
    join(chineseDocsRoot, "containers/index.md"),
  ];
  for (const filePath of sdkDocs) {
    const content = readFileSync(filePath, "utf8");
    const rel = relative(repositoryRoot, filePath);
    if (!content.includes(`cloudflare@${sdkVersion}`)) {
      failures.push(
        `${rel} does not reference pinned cloudflare@${sdkVersion}`,
      );
    }
    if (
      /cloudflare@7\.2\.0|has no Container management methods|no Container methods|不暴露 Container 管理方法|all 13 route exclusions/.test(
        content,
      )
    ) {
      failures.push(`${rel} contains stale pre-7.5 Container SDK claim`);
    }
  }

  const inventoryDocs = [
    join(repositoryRoot, "README.md"),
    join(repositoryRoot, "README.zh.md"),
    join(englishDocsRoot, "platform/compatibility.md"),
    join(chineseDocsRoot, "platform/compatibility.md"),
  ];
  for (const filePath of inventoryDocs) {
    const content = readFileSync(filePath, "utf8");
    const rel = relative(repositoryRoot, filePath);
    if (!content.includes(formattedTotal)) {
      failures.push(
        `${rel} does not match generated capability inventory count ${formattedTotal}`,
      );
    }
    if (!content.includes(`@cloudflare/workers-types@${typesVersion}`)) {
      failures.push(
        `${rel} does not reference generated @cloudflare/workers-types@${typesVersion}`,
      );
    }
  }

  for (const filePath of [
    join(englishDocsRoot, "ocd/incidents/disk.md"),
    join(chineseDocsRoot, "ocd/incidents/disk.md"),
  ]) {
    const content = readFileSync(filePath, "utf8");
    const rel = relative(repositoryRoot, filePath);
    if (
      !content.includes("DISK_SOFT_LIMIT") ||
      !content.includes("DISK_HARD_LIMIT")
    ) {
      failures.push(`${rel} must document DISK_SOFT_LIMIT and DISK_HARD_LIMIT`);
    }
    if (/`DISK_SOFT`|`DISK_HARD`/.test(content)) {
      failures.push(`${rel} contains stale DISK_SOFT/DISK_HARD code name`);
    }
  }

  const changelogPath = join(
    websiteRoot,
    "src/components/changelog-section/index.tsx",
  );
  const changelogContent = readFileSync(changelogPath, "utf8");
  if (/0\.1\.[234]|wrangler\.jsonc/i.test(changelogContent)) {
    failures.push(
      `${relative(repositoryRoot, changelogPath)} contains stale 0.1.x release fallback`,
    );
  }
}

async function main(): Promise<void> {
  const failures: string[] = [];

  const cfRoot = realpathSync(join(repositoryRoot, "node_modules/cf"));
  const configRoot = resolve(cfRoot, "../@cloudflare/config");
  const loaderModule = (await import(
    pathToFileURL(resolve(configRoot, "dist/index.mjs")).href
  )) as ConfigLoaderApi;

  const enBlocks = extractConfigBlocks(englishDocsRoot, "en");
  const zhBlocks = extractConfigBlocks(chineseDocsRoot, "zh");

  if (enBlocks.length === 0 || zhBlocks.length === 0) {
    failures.push(
      `expected cloudflare.config.ts examples in both locales (found en=${enBlocks.length}, zh=${zhBlocks.length})`,
    );
  }

  // Enforce locale parity on every page containing cloudflare.config.ts examples.
  const enCounts = new Map<string, number>();
  const zhCounts = new Map<string, number>();
  for (const block of enBlocks) {
    enCounts.set(
      block.relativePage,
      (enCounts.get(block.relativePage) ?? 0) + 1,
    );
  }
  for (const block of zhBlocks) {
    zhCounts.set(
      block.relativePage,
      (zhCounts.get(block.relativePage) ?? 0) + 1,
    );
  }
  const allPages = new Set([...enCounts.keys(), ...zhCounts.keys()]);
  for (const page of [...allPages].sort()) {
    const enCount = enCounts.get(page) ?? 0;
    const zhCount = zhCounts.get(page) ?? 0;
    if (enCount !== zhCount) {
      failures.push(
        `untested or mismatched cloudflare.config.ts count on ${page}: en=${enCount}, zh=${zhCount}`,
      );
    }
  }

  const allBlocks = [...enBlocks, ...zhBlocks];
  const tempDir = mkdtempSync(join(tmpdir(), "open-compute-website-config-"));
  try {
    symlinkSync(
      join(repositoryRoot, "node_modules"),
      join(tempDir, "node_modules"),
    );

    for (let index = 0; index < allBlocks.length; index++) {
      const block = allBlocks[index];
      if (!block) continue;
      const location = formatLocation(block);

      const safetyError = checkSnippetSafety(block);
      if (safetyError) {
        failures.push(`${location}: ${safetyError}`);
        continue;
      }

      const configFile = join(tempDir, `example-${index}.config.ts`);
      writeFileSync(configFile, block.code, "utf8");

      try {
        const loaded = await loaderModule.loadAndParseConfig(configFile, {
          isPreview: false,
          mode: "production",
        });
        if (
          typeof loaded.config !== "object" ||
          loaded.config === null ||
          Array.isArray(loaded.config)
        ) {
          failures.push(`${location}: loader returned invalid config`);
        }
      } catch (error: unknown) {
        const validation = error as ConfigValidationErrorLike;
        if (Array.isArray(validation?.issues) && validation.issues.length > 0) {
          const details = validation.issues
            .map((issue) => {
              const pathLabel =
                issue.path && issue.path.length > 0
                  ? issue.path.join(".")
                  : "(root)";
              return `${pathLabel}: ${issue.message ?? "invalid"}`;
            })
            .join("; ");
          failures.push(`${location}: ${details}`);
        } else {
          const message =
            error instanceof Error ? error.message : String(error);
          failures.push(`${location}: loader failed: ${message}`);
        }
      }
    }
  } finally {
    rmSync(tempDir, { force: true, recursive: true });
  }

  checkGeneratedMetadataSync(failures);

  if (failures.length > 0) {
    for (const failure of failures) {
      console.error(`config examples check: ${failure}`);
    }
    process.exit(1);
  }

  console.log(
    `config examples check: validated ${enBlocks.length} English and ${zhBlocks.length} Chinese cloudflare.config.ts examples plus generated SDK/capability metadata`,
  );
}

await main();
