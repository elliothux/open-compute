import {
  IconCircleCheck,
  IconCloudUpload,
  IconFile,
  IconFolderUp,
  IconX,
} from "@tabler/icons-react";
import { useEffect, useRef, useState } from "react";
import { Alert } from "../../components/ui/alert";
import { Badge } from "../../components/ui/badge";
import { Button } from "../../components/ui/button";
import {
  Card,
  CardContent,
  CardHeader,
  CardTitle,
} from "../../components/ui/card";
import { formatBytes } from "../../lib/format";
import { useAuth } from "../../lib/operator-auth";
import { uploadR2Object } from "../../lib/r2-transfer";

interface UploadEntry {
  id: string;
  key: string;
  file: File;
  progress: number;
  status: "queued" | "uploading" | "done" | "failed";
  error?: string;
}

export function R2UploadPanel({
  bucketId,
  prefix,
  onClose,
  onUploaded,
}: {
  bucketId: string;
  prefix: string;
  onClose: () => void;
  onUploaded: () => Promise<void>;
}) {
  const { client, instanceId } = useAuth();
  const folderInputRef = useRef<HTMLInputElement>(null);
  const activeRef = useRef(false);
  const abortRef = useRef<AbortController | null>(null);
  const mountedRef = useRef(true);
  const [entries, setEntries] = useState<UploadEntry[]>([]);
  const [uploading, setUploading] = useState(false);

  useEffect(() => {
    const input = folderInputRef.current;
    if (!input) return;
    input.setAttribute("webkitdirectory", "");
    input.setAttribute("directory", "");
  }, []);

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
      abortRef.current?.abort();
      abortRef.current = null;
    };
  }, [instanceId]);

  const doneCount = entries.filter((entry) => entry.status === "done").length;
  const failedCount = entries.filter(
    (entry) => entry.status === "failed",
  ).length;
  const allSucceeded =
    entries.length > 0 && !uploading && doneCount === entries.length;

  function updateEntry(id: string, patch: Partial<UploadEntry>) {
    if (!mountedRef.current) return;
    setEntries((current) =>
      current.map((entry) =>
        entry.id === id ? { ...entry, ...patch } : entry,
      ),
    );
  }

  async function uploadFiles(files: File[]) {
    if (!files.length || activeRef.current || !client || !instanceId) return;
    const controller = new AbortController();
    abortRef.current = controller;
    const batch: UploadEntry[] = files.map((file) => ({
      id: crypto.randomUUID(),
      key: `${prefix}${file.webkitRelativePath || file.name}`,
      file,
      progress: 0,
      status: "queued",
    }));
    activeRef.current = true;
    setUploading(true);
    setEntries((current) => [...current, ...batch]);
    let changed = false;
    try {
      for (const entry of batch) {
        if (controller.signal.aborted) {
          updateEntry(entry.id, { status: "failed", error: "Canceled" });
          continue;
        }
        updateEntry(entry.id, { status: "uploading" });
        try {
          await uploadR2Object({
            client,
            instanceId,
            bucketId,
            key: entry.key,
            file: entry.file,
            signal: controller.signal,
            onProgress: (progress) => updateEntry(entry.id, { progress }),
          });
          updateEntry(entry.id, { status: "done", progress: 100 });
          changed = true;
        } catch (error) {
          const canceled =
            controller.signal.aborted ||
            (error instanceof DOMException && error.name === "AbortError");
          updateEntry(entry.id, {
            status: "failed",
            error: canceled
              ? "Canceled"
              : error instanceof Error
                ? error.message
                : "Upload failed.",
          });
          if (canceled) break;
        }
      }
      if (changed && mountedRef.current && !controller.signal.aborted) {
        await onUploaded();
      }
    } finally {
      if (abortRef.current === controller) {
        abortRef.current = null;
      }
      activeRef.current = false;
      if (mountedRef.current) setUploading(false);
    }
  }

  return (
    <Card>
      <CardHeader>
        <div>
          <CardTitle>Upload objects</CardTitle>
          <p className="text-fg-muted mt-0.5 text-xs">
            Destination prefix:{" "}
            <code className="font-mono">{prefix || "/"}</code> · Objects 100 MB
            or larger stream via multipart upload (300 MB browser limit).
          </p>
        </div>
        <Button
          variant="secondary"
          size="sm"
          disabled={uploading}
          onClick={onClose}
        >
          <IconX size={14} />
          Close
        </Button>
      </CardHeader>
      <CardContent className="grid gap-4">
        <div
          className="border-line-strong bg-subtle/50 flex flex-col items-center justify-center gap-3 rounded-xl border border-dashed px-4 py-8 text-center"
          onDragOver={(event) => event.preventDefault()}
          onDrop={(event) => {
            event.preventDefault();
            void uploadFiles(Array.from(event.dataTransfer.files));
          }}
        >
          <IconCloudUpload size={26} className="text-fg-muted" />
          <p className="text-fg text-sm font-medium">
            Drop files here or choose files or a folder to upload
          </p>
          <div className="flex flex-wrap items-center justify-center gap-2">
            <label className="border-line-strong bg-surface text-fg hover:bg-subtle inline-flex h-9 cursor-pointer items-center gap-2 rounded-lg border px-3.5 text-sm font-medium">
              <IconFile size={15} />
              <span>Choose files to upload</span>
              <input
                type="file"
                multiple
                aria-label="Choose files to upload"
                className="sr-only"
                disabled={uploading}
                onChange={(event) => {
                  const files = Array.from(event.target.files ?? []);
                  event.target.value = "";
                  void uploadFiles(files);
                }}
              />
            </label>
            <label className="border-line-strong bg-surface text-fg hover:bg-subtle inline-flex h-9 cursor-pointer items-center gap-2 rounded-lg border px-3.5 text-sm font-medium">
              <IconFolderUp size={15} />
              <span>Choose folder to upload</span>
              <input
                ref={folderInputRef}
                type="file"
                multiple
                aria-label="Choose folder to upload"
                className="sr-only"
                disabled={uploading}
                onChange={(event) => {
                  const files = Array.from(event.target.files ?? []);
                  event.target.value = "";
                  void uploadFiles(files);
                }}
              />
            </label>
          </div>
        </div>

        {entries.length > 0 ? (
          <div className="grid gap-3">
            <div className="text-fg-muted flex flex-wrap items-center justify-between gap-2 text-xs">
              <span>
                {doneCount}/{entries.length} files uploaded
              </span>
              {failedCount > 0 ? (
                <Badge tone="danger">{failedCount} failed</Badge>
              ) : null}
            </div>

            {allSucceeded ? (
              <Alert tone="success">
                <span className="inline-flex items-center gap-1.5">
                  <IconCircleCheck size={15} />
                  All files uploaded successfully.
                </span>
              </Alert>
            ) : null}

            <ul className="grid gap-1.5">
              {entries.map((entry) => (
                <li
                  key={entry.id}
                  className="border-line flex flex-wrap items-center justify-between gap-2 rounded-lg border px-3 py-2 text-xs"
                >
                  <span className="text-fg min-w-0 flex-1 truncate font-mono">
                    {entry.key}
                  </span>
                  <span className="text-fg-muted">
                    {formatBytes(entry.file.size)}
                  </span>
                  {entry.status === "done" ? (
                    <Badge tone="success">Uploaded</Badge>
                  ) : entry.status === "failed" ? (
                    <Badge tone="danger">{entry.error ?? "Failed"}</Badge>
                  ) : entry.status === "uploading" ? (
                    <Badge tone="info">{entry.progress}%</Badge>
                  ) : (
                    <Badge tone="neutral">Queued</Badge>
                  )}
                </li>
              ))}
            </ul>
          </div>
        ) : null}
      </CardContent>
    </Card>
  );
}
