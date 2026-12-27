import { createV4HttpError, type ManagementClient } from "./management-client";
import {
  createAuthHeaders,
  getInstanceGeneration,
  notifyUnauthorized,
} from "./operator-auth";

const R2_PART_SIZE = 10 * 1024 * 1024;
const R2_MULTIPART_THRESHOLD = 100 * 1024 * 1024;
const R2_DASHBOARD_UPLOAD_LIMIT = 300 * 1024 * 1024;

export interface R2UploadOptions {
  client: ManagementClient;
  instanceId: string;
  bucketId: string;
  key: string;
  file: File;
  signal?: AbortSignal;
  onProgress?: (percent: number) => void;
}

/** Upload an R2 object using raw binary PUT or multipart streaming for large objects. */
export async function uploadR2Object({
  client,
  instanceId,
  bucketId,
  key,
  file,
  signal,
  onProgress,
}: R2UploadOptions): Promise<void> {
  if (file.size > R2_DASHBOARD_UPLOAD_LIMIT) {
    throw new Error("Files over 300 MB require the S3 API or a Worker.");
  }
  signal?.throwIfAborted();
  const contentType = file.type || "application/octet-stream";

  if (file.size < R2_MULTIPART_THRESHOLD) {
    await client.r2.buckets.objects.upload(
      key,
      file,
      { account_id: instanceId, bucket_name: bucketId },
      {
        headers: { "Content-Type": contentType },
        ...(signal ? { signal } : {}),
      },
    );
    onProgress?.(100);
    return;
  }

  const created = await client.openCompute.r2.multipart.create(
    instanceId,
    bucketId,
    {
      key,
      options: { httpMetadata: { contentType } },
    },
    signal ? { signal } : undefined,
  );
  try {
    const parts = [];
    const total = Math.ceil(file.size / R2_PART_SIZE);
    for (let index = 0; index < total; index += 1) {
      signal?.throwIfAborted();
      const slice = file.slice(
        index * R2_PART_SIZE,
        Math.min(file.size, (index + 1) * R2_PART_SIZE),
      );
      const part = await client.openCompute.r2.multipart.uploadPart(
        instanceId,
        bucketId,
        created.uploadId,
        String(index + 1),
        key,
        slice,
        signal ? { signal } : undefined,
      );
      parts.push(part);
      onProgress?.(Math.round(((index + 1) / total) * 100));
    }
    signal?.throwIfAborted();
    await client.openCompute.r2.multipart.complete(
      instanceId,
      bucketId,
      created.uploadId,
      key,
      { parts },
      signal ? { signal } : undefined,
    );
  } catch (error) {
    await client.openCompute.r2.multipart
      .abort(instanceId, bucketId, created.uploadId, key)
      .catch(() => undefined);
    throw error;
  }
}

function encodeR2ObjectKey(key: string): string {
  return key
    .split("/")
    .map((segment) => encodeURIComponent(segment))
    .join("/");
}

/** Fetch raw binary R2 object bytes directly via fetch, bypassing the JSON SDK parser. */
export async function fetchR2ObjectBlob(options: {
  token: string;
  instanceId: string;
  bucketId: string;
  key: string;
  signal?: AbortSignal;
}): Promise<{ blob: Blob; contentType: string }> {
  const generation = getInstanceGeneration();
  const url = `/client/v4/accounts/${encodeURIComponent(options.instanceId)}/r2/buckets/${encodeURIComponent(options.bucketId)}/objects/${encodeR2ObjectKey(options.key)}`;
  const response = await fetch(url, {
    method: "GET",
    credentials: "same-origin",
    headers: createAuthHeaders(options.token),
    ...(options.signal ? { signal: options.signal } : {}),
  });
  if (!response.ok) {
    if (response.status === 401) {
      notifyUnauthorized(generation);
    }
    throw createV4HttpError(
      response.status,
      `Unable to download object (${response.status}).`,
      undefined,
      response.headers,
    );
  }
  const blob = await response.blob();
  const contentType =
    response.headers.get("content-type") ?? "application/octet-stream";
  return { blob, contentType };
}

/** Trigger browser file download for an R2 object without buffering through JSON. */
export async function downloadR2Object(options: {
  token: string;
  instanceId: string;
  bucketId: string;
  key: string;
  filename?: string;
}): Promise<void> {
  const { blob } = await fetchR2ObjectBlob(options);
  const objectUrl = URL.createObjectURL(blob);
  const anchor = document.createElement("a");
  anchor.href = objectUrl;
  anchor.download =
    options.filename ?? options.key.split("/").filter(Boolean).at(-1) ?? "file";
  document.body.appendChild(anchor);
  anchor.click();
  anchor.remove();
  setTimeout(() => URL.revokeObjectURL(objectUrl), 1_000);
}
