import type { ReactNode } from "react";
import { cn } from "./cn";
import { CopyButton } from "./copy-button";

export type CodeLanguage = "json" | "javascript" | "sql" | "bash" | "text";

interface Token {
  text: string;
  className?: string;
}

const JS_KEYWORDS = new Set([
  "async",
  "await",
  "const",
  "default",
  "else",
  "export",
  "for",
  "from",
  "function",
  "if",
  "import",
  "let",
  "new",
  "null",
  "return",
  "throw",
  "true",
  "false",
  "try",
  "catch",
  "typeof",
  "undefined",
  "var",
]);

const SQL_KEYWORDS = new Set([
  "SELECT",
  "FROM",
  "WHERE",
  "INSERT",
  "INTO",
  "VALUES",
  "UPDATE",
  "SET",
  "DELETE",
  "CREATE",
  "TABLE",
  "DROP",
  "ALTER",
  "INDEX",
  "PRIMARY",
  "KEY",
  "NOT",
  "NULL",
  "AND",
  "OR",
  "ORDER",
  "BY",
  "LIMIT",
  "OFFSET",
  "JOIN",
  "LEFT",
  "INNER",
  "ON",
  "GROUP",
  "AS",
  "TEXT",
  "INTEGER",
  "REAL",
  "BLOB",
]);

function tokenizeLine(line: string, language: CodeLanguage): Token[] {
  if (language === "text") return [{ text: line }];

  if (language === "bash") {
    const trimmed = line.trimStart();
    if (trimmed.startsWith("#")) {
      return [{ text: line, className: "syntax-comment" }];
    }
  }

  const pattern =
    language === "json"
      ? /("(?:\\.|[^"\\])*")(\s*:)?|(-?\d+(?:\.\d+)?(?:[eE][+-]?\d+)?)|\b(true|false|null)\b/g
      : language === "sql"
        ? /(--.*$)|('(?:''|[^'])*')|(\b\d+(?:\.\d+)?\b)|(\b[A-Za-z_][A-Za-z0-9_]*\b)/g
        : /(\/\/.*$)|("(?:\\.|[^"\\])*"|'(?:\\.|[^'\\])*'|`(?:\\.|[^`\\])*`)|(\b\d+(?:\.\d+)?\b)|(\b[A-Za-z_$][A-Za-z0-9_$]*\b)/g;

  const tokens: Token[] = [];
  let cursor = 0;

  for (const match of line.matchAll(pattern)) {
    const index = match.index ?? 0;
    if (index > cursor) {
      tokens.push({ text: line.slice(cursor, index) });
    }
    const raw = match[0];
    if (language === "json") {
      if (match[1] !== undefined && match[2] !== undefined) {
        tokens.push({ text: match[1], className: "syntax-key" });
        tokens.push({ text: match[2] });
      } else if (match[1] !== undefined) {
        tokens.push({ text: raw, className: "syntax-string" });
      } else if (match[3] !== undefined) {
        tokens.push({ text: raw, className: "syntax-number" });
      } else {
        tokens.push({ text: raw, className: "syntax-keyword" });
      }
    } else if (language === "sql") {
      if (match[1] !== undefined) {
        tokens.push({ text: raw, className: "syntax-comment" });
      } else if (match[2] !== undefined) {
        tokens.push({ text: raw, className: "syntax-string" });
      } else if (match[3] !== undefined) {
        tokens.push({ text: raw, className: "syntax-number" });
      } else if (SQL_KEYWORDS.has(raw.toUpperCase())) {
        tokens.push({ text: raw, className: "syntax-keyword" });
      } else {
        tokens.push({ text: raw });
      }
    } else {
      if (match[1] !== undefined) {
        tokens.push({ text: raw, className: "syntax-comment" });
      } else if (match[2] !== undefined) {
        tokens.push({ text: raw, className: "syntax-string" });
      } else if (match[3] !== undefined) {
        tokens.push({ text: raw, className: "syntax-number" });
      } else if (JS_KEYWORDS.has(raw)) {
        tokens.push({ text: raw, className: "syntax-keyword" });
      } else {
        tokens.push({ text: raw });
      }
    }
    cursor = index + raw.length;
  }

  if (cursor < line.length) {
    tokens.push({ text: line.slice(cursor) });
  }
  return tokens;
}

/** Lightweight zero-WASM syntax-highlighted code viewer. */
export function CodeViewer({
  code,
  language = "text",
  copy = false,
  className,
  maxHeightClassName,
}: {
  code: string;
  language?: CodeLanguage;
  copy?: boolean;
  className?: string;
  maxHeightClassName?: string;
}) {
  const lines = code.split("\n");
  const rendered: ReactNode[] = lines.map((line, lineIndex) => {
    const tokens = tokenizeLine(line, language);
    return (
      <span key={lineIndex} className="block">
        {tokens.length === 0
          ? "\n"
          : tokens.map((token, tokenIndex) =>
              token.className ? (
                <span key={tokenIndex} className={token.className}>
                  {token.text}
                </span>
              ) : (
                <span key={tokenIndex}>{token.text}</span>
              ),
            )}
      </span>
    );
  });

  return (
    <div
      className={cn(
        "border-line bg-code relative overflow-hidden rounded-lg border",
        className,
      )}
    >
      {copy ? (
        <div className="absolute top-2 right-2 z-10">
          <CopyButton value={code} variant="secondary" size="icon" />
        </div>
      ) : null}
      <pre
        className={cn(
          "text-fg overflow-auto p-3.5 font-mono text-xs leading-5",
          copy && "pr-11",
          maxHeightClassName,
        )}
      >
        <code>{rendered}</code>
      </pre>
    </div>
  );
}
