import type { WorkerEntrypoint } from "cloudflare:workers";

export interface D1Meta {
  served_by?: string;
  served_by_primary?: boolean;
  served_by_region?: string;
  served_by_colo?: string;
  total_attempts?: number;
  timings?: { sql_duration_ms: number };
  duration: number;
  changes: number;
  last_row_id: number;
  changed_db: boolean;
  size_after: number;
  rows_read: number;
  rows_written: number;
}

export interface D1RunQuery {
  sql: string;
  params?: unknown[];
}

export interface D1RunStatementResult {
  columns: string[];
  rows: unknown[][];
  meta: D1Meta;
}

export interface D1DatabaseStub {
  run(
    queries: D1RunQuery[],
    bookmarked?: boolean,
  ): Promise<{
    results: D1RunStatementResult[];
    bookmark?: string;
  }>;
  dump(
    noSchema: boolean | number,
    noData: boolean | number,
    ...tables: string[]
  ): Promise<string[]>;
}

export interface D1DatabaseNamespace {
  idFromName(name: string): DurableObjectId;
  get(id: DurableObjectId): D1DatabaseStub;
}

export interface D1BuiltinEnv {
  DATABASE: D1DatabaseNamespace;
}

export interface D1ExecutionLimits {
  maxResultRows?: number;
  maxResultBytes?: number;
  maxDatabaseBytes?: number;
}

export interface D1BuiltinProps {
  database: string;
  permissions?: {
    read: boolean;
    write: boolean;
  };
  limits?: D1ExecutionLimits;
}

export interface BuiltinD1QueryRequest {
  queries: D1RunQuery[];
  bookmark?: string;
}

export interface BuiltinD1QueryResponse {
  results: Array<{
    meta: D1Meta;
    data: { kind: "raw"; columns: string[]; rows: unknown[][] };
  }>;
  bookmark?: string;
}

declare class BuiltinD1Worker extends WorkerEntrypoint<
  D1BuiltinEnv,
  D1BuiltinProps
> {
  query(request: BuiltinD1QueryRequest): Promise<BuiltinD1QueryResponse>;
  fetch(request: Request): Promise<Response>;
}

export default BuiltinD1Worker;
