export interface KvShardRow {
  value: ArrayBuffer | Uint8Array | null;
  blob: string | null;
  expiration: number | null;
  metadata: string | null;
}

export interface KvShardListRow {
  key: string;
  expiration: number | null;
  metadata: string | null;
}

export interface KvShardStub {
  read(keys: string[]): Promise<{
    version: number;
    rows: Array<KvShardRow | null>;
  }>;
  reserve(key: string, blob: string): Promise<void>;
  write(
    key: string,
    value: Uint8Array | null,
    blob: string | null,
    expiration: number | null,
    metadata: string | null,
  ): Promise<number>;
  remove(key: string): Promise<number>;
  list(prefix: string, after: string, limit: number): Promise<KvShardListRow[]>;
  collectAll(): Promise<void>;
}

export interface KvShardNamespace {
  idFromName(name: string): DurableObjectId;
  get(id: DurableObjectId): KvShardStub;
}

export interface KvBuiltinEnv {
  SHARD: KvShardNamespace;
  BLOBS: Fetcher;
}

export interface BuiltinKvHandler {
  fetch(
    request: Request,
    env: KvBuiltinEnv,
    ctx: { props?: { namespace?: string } },
  ): Promise<Response>;
}

declare const kvHandler: BuiltinKvHandler;
export default kvHandler;
