/**
 * SQLite statement splitting, classification, and identifier helpers shared by
 * the D1 runtime entrypoint and internal admin routes.
 */

const TRANSACTION_CONTROL_PATTERN =
  /^(?:BEGIN(?:\s+(?:DEFERRED|IMMEDIATE|EXCLUSIVE))?(?:\s+TRANSACTION)?|COMMIT(?:\s+TRANSACTION)?|END(?:\s+TRANSACTION)?)\s*$/i;

function isWordStart(code: number): boolean {
  return (
    (code >= 65 && code <= 90) || (code >= 97 && code <= 122) || code === 95
  );
}

function isWordPart(code: number): boolean {
  return isWordStart(code) || (code >= 48 && code <= 57);
}

/**
 * Split a SQL script into individual SQLite statements, preserving string
 * literals, quoted identifiers, comments, and `CREATE TRIGGER ... BEGIN ... END`
 * bodies, while dropping empty or comment-only segments.
 */
export function splitSqlStatements(sql: string): string[] {
  const statements: string[] = [];
  let start = 0;
  let hasContent = false;
  let inTrigger = false;
  let triggerDepth = 0;
  const firstWords: string[] = [];

  for (let i = 0; i < sql.length; i++) {
    const ch = sql[i]!;
    if (
      ch === " " ||
      ch === "\t" ||
      ch === "\r" ||
      ch === "\n" ||
      ch === "\f"
    ) {
      continue;
    }
    if (ch === "-" && sql[i + 1] === "-") {
      const nl = sql.indexOf("\n", i + 2);
      if (nl < 0) break;
      i = nl;
      continue;
    }
    if (ch === "/" && sql[i + 1] === "*") {
      const end = sql.indexOf("*/", i + 2);
      if (end < 0) break;
      i = end + 1;
      continue;
    }
    if (ch === "'" || ch === '"' || ch === "`") {
      hasContent = true;
      i++;
      while (i < sql.length) {
        if (sql[i] === ch) {
          if (sql[i + 1] === ch) {
            i += 2;
            continue;
          }
          break;
        }
        i++;
      }
      continue;
    }
    if (ch === "[") {
      hasContent = true;
      const close = sql.indexOf("]", i + 1);
      if (close < 0) break;
      i = close;
      continue;
    }
    if (ch === ";") {
      if (inTrigger && triggerDepth > 0) {
        continue;
      }
      if (hasContent) {
        const piece = sql.slice(start, i).trim();
        if (piece.length > 0) statements.push(piece);
      }
      start = i + 1;
      hasContent = false;
      inTrigger = false;
      triggerDepth = 0;
      firstWords.length = 0;
      continue;
    }
    const code = sql.charCodeAt(i);
    if (isWordStart(code)) {
      hasContent = true;
      const wordStart = i;
      while (i + 1 < sql.length && isWordPart(sql.charCodeAt(i + 1))) {
        i++;
      }
      const word = sql.slice(wordStart, i + 1).toUpperCase();
      if (firstWords.length < 3) {
        firstWords.push(word);
        if (
          (firstWords[0] === "CREATE" && firstWords[1] === "TRIGGER") ||
          (firstWords[0] === "CREATE" &&
            (firstWords[1] === "TEMP" || firstWords[1] === "TEMPORARY") &&
            firstWords[2] === "TRIGGER")
        ) {
          inTrigger = true;
        }
      }
      if (inTrigger) {
        if (word === "BEGIN" || word === "CASE") {
          triggerDepth++;
        } else if (word === "END" && triggerDepth > 0) {
          triggerDepth--;
        }
      }
      continue;
    }
    hasContent = true;
  }

  if (hasContent) {
    const tail = sql.slice(start).trim();
    if (tail.length > 0) statements.push(tail);
  }
  return statements;
}

/** Return true for standalone BEGIN/COMMIT/END transaction control wrappers. */
export function isTransactionControlStatement(statement: string): boolean {
  const stripped = stripLeadingComments(statement).trim();
  return TRANSACTION_CONTROL_PATTERN.test(stripped);
}

function stripLeadingComments(sql: string): string {
  let i = 0;
  while (i < sql.length) {
    const ch = sql[i]!;
    if (
      ch === " " ||
      ch === "\t" ||
      ch === "\r" ||
      ch === "\n" ||
      ch === "\f"
    ) {
      i++;
      continue;
    }
    if (ch === "-" && sql[i + 1] === "-") {
      const nl = sql.indexOf("\n", i + 2);
      if (nl < 0) return "";
      i = nl + 1;
      continue;
    }
    if (ch === "/" && sql[i + 1] === "*") {
      const end = sql.indexOf("*/", i + 2);
      if (end < 0) return "";
      i = end + 2;
      continue;
    }
    break;
  }
  return sql.slice(i);
}

function extractKeywordsAndEquals(statement: string): {
  keywords: string[];
  hasEquals: boolean;
} {
  const keywords: string[] = [];
  let hasEquals = false;
  for (let i = 0; i < statement.length; i++) {
    const ch = statement[i]!;
    if (ch === "-" && statement[i + 1] === "-") {
      const nl = statement.indexOf("\n", i + 2);
      if (nl < 0) break;
      i = nl;
      continue;
    }
    if (ch === "/" && statement[i + 1] === "*") {
      const end = statement.indexOf("*/", i + 2);
      if (end < 0) break;
      i = end + 1;
      continue;
    }
    if (ch === "'" || ch === '"' || ch === "`") {
      i++;
      while (i < statement.length) {
        if (statement[i] === ch) {
          if (statement[i + 1] === ch) {
            i += 2;
            continue;
          }
          break;
        }
        i++;
      }
      continue;
    }
    if (ch === "[") {
      const close = statement.indexOf("]", i + 1);
      if (close < 0) break;
      i = close;
      continue;
    }
    if (ch === "=") {
      hasEquals = true;
      continue;
    }
    if (isWordStart(statement.charCodeAt(i))) {
      const start = i;
      while (
        i + 1 < statement.length &&
        isWordPart(statement.charCodeAt(i + 1))
      ) {
        i++;
      }
      keywords.push(statement.slice(start, i + 1).toUpperCase());
    }
  }
  return { keywords, hasEquals };
}

/**
 * Conservative read-only SQL check used to enforce `permissions.write === false`
 * on read-only D1 bindings before statements reach the DO.
 */
export function isReadOnlySql(sql: string): boolean {
  const statements = splitSqlStatements(sql);
  for (const statement of statements) {
    const { keywords, hasEquals } = extractKeywordsAndEquals(statement);
    const first = keywords[0];
    if (!first) continue;
    if (first === "SELECT" || first === "VALUES" || first === "EXPLAIN") {
      continue;
    }
    if (first === "WITH") {
      if (
        keywords.some(
          (kw) =>
            kw === "INSERT" ||
            kw === "UPDATE" ||
            kw === "DELETE" ||
            kw === "REPLACE",
        )
      ) {
        return false;
      }
      continue;
    }
    if (first === "PRAGMA") {
      if (hasEquals || keywords[1] === "OPTIMIZE") {
        return false;
      }
      continue;
    }
    return false;
  }
  return true;
}

/** Quote a SQLite identifier safely using double quotes. */
export function escapeIdentifier(name: string): string {
  return `"${name.replaceAll('"', '""')}"`;
}

interface BarrierWaiter {
  kind: "shared" | "exclusive";
  resolve: () => void;
}

interface DatabaseBarrier {
  activeShared: number;
  exclusiveActive: boolean;
  pendingExclusive: number;
  waiters: BarrierWaiter[];
}

const databaseBarriers = new Map<string, DatabaseBarrier>();

function getBarrier(database: string): DatabaseBarrier {
  let barrier = databaseBarriers.get(database);
  if (!barrier) {
    barrier = {
      activeShared: 0,
      exclusiveActive: false,
      pendingExclusive: 0,
      waiters: [],
    };
    databaseBarriers.set(database, barrier);
  }
  return barrier;
}

function maybeCleanupBarrier(database: string, barrier: DatabaseBarrier): void {
  if (
    barrier.activeShared === 0 &&
    !barrier.exclusiveActive &&
    barrier.pendingExclusive === 0 &&
    barrier.waiters.length === 0
  ) {
    databaseBarriers.delete(database);
  }
}

function grantNextWaiters(barrier: DatabaseBarrier): void {
  const head = barrier.waiters[0];
  if (!head) return;
  if (head.kind === "exclusive") {
    barrier.waiters.shift();
    barrier.pendingExclusive -= 1;
    barrier.exclusiveActive = true;
    head.resolve();
    return;
  }
  // Transfer shared ownership atomically before resolving any waiter so a new
  // exclusive caller cannot observe activeShared === 0 or delete the barrier.
  const toWake: BarrierWaiter[] = [];
  while (barrier.waiters[0]?.kind === "shared") {
    toWake.push(barrier.waiters.shift()!);
  }
  barrier.activeShared += toWake.length;
  for (const waiter of toWake) {
    waiter.resolve();
  }
}

/**
 * Run a normal Worker D1 query under the per-database shared barrier so it
 * never interleaves with an active or queued exclusive restore operation.
 */
export async function withD1SharedLock<T>(
  database: string,
  fn: () => Promise<T>,
): Promise<T> {
  const barrier = getBarrier(database);
  if (
    !barrier.exclusiveActive &&
    barrier.pendingExclusive === 0 &&
    barrier.waiters.length === 0
  ) {
    barrier.activeShared += 1;
  } else {
    await new Promise<void>((resolve) => {
      barrier.waiters.push({ kind: "shared", resolve });
    });
  }
  try {
    return await fn();
  } finally {
    barrier.activeShared -= 1;
    if (barrier.activeShared === 0) {
      grantNextWaiters(barrier);
    }
    maybeCleanupBarrier(database, barrier);
  }
}

/**
 * Run an exclusive D1 management operation (such as Time Travel restore with
 * previous/result checkpoint capture) serialized against all Worker queries
 * and other exclusive operations on the same database.
 */
export async function withD1ExclusiveLock<T>(
  database: string,
  fn: () => Promise<T>,
): Promise<T> {
  const barrier = getBarrier(database);
  if (
    !barrier.exclusiveActive &&
    barrier.activeShared === 0 &&
    barrier.waiters.length === 0
  ) {
    barrier.exclusiveActive = true;
  } else {
    barrier.pendingExclusive += 1;
    await new Promise<void>((resolve) => {
      barrier.waiters.push({ kind: "exclusive", resolve });
    });
  }
  try {
    return await fn();
  } finally {
    barrier.exclusiveActive = false;
    grantNextWaiters(barrier);
    maybeCleanupBarrier(database, barrier);
  }
}
