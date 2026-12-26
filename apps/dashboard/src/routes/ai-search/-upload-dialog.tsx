import {
  IconCloudUpload,
  IconFile,
  IconFolderUp,
  IconTrash,
} from "@tabler/icons-react";
import { useEffect, useRef, useState } from "react";
import { Alert } from "../../components/ui/alert";
import { Badge } from "../../components/ui/badge";
import { Button } from "../../components/ui/button";
import { Dialog } from "../../components/ui/dialog";
import { formatBytes } from "../../lib/format";
import { useAuth } from "../../lib/operator-auth";
import { useMutationFeedback } from "../../lib/toast-store";

const MAX_UPLOAD_FILES = 100;

interface QueuedFile {
  id: string;
  path: string;
  file: File;
  status: "pending" | "uploading" | "done" | "failed";
  error?: string;
}

interface DropEntryLike {
  isFile?: boolean;
  isDirectory?: boolean;
  name?: string;
  file?: (callback: (file: File) => void, onError?: () => void) => void;
  createReader?: () => {
    readEntries: (
      callback: (entries: DropEntryLike[]) => void,
      onError?: () => void,
    ) => void;
  };
}

async function readDirectoryEntries(
  entry: DropEntryLike,
): Promise<DropEntryLike[]> {
  if (!entry.createReader) return [];
  const reader = entry.createReader();
  const collected: DropEntryLike[] = [];
  while (true) {
    const batch = await new Promise<DropEntryLike[]>((resolve) => {
      reader.readEntries(resolve, () => resolve([]));
    });
    if (!batch.length) break;
    collected.push(...batch);
    if (collected.length > MAX_UPLOAD_FILES + 5) break;
  }
  return collected;
}

async function collectFromEntry(
  entry: DropEntryLike,
  parentPath: string,
  out: Array<{ path: string; file: File }>,
): Promise<void> {
  if (out.length > MAX_UPLOAD_FILES) return;
  const name = entry.name ?? "file";
  const nextPath = parentPath ? `${parentPath}/${name}` : name;
  if (entry.isFile && entry.file) {
    const file = await new Promise<File | null>((resolve) => {
      entry.file!(resolve, () => resolve(null));
    });
    if (file) out.push({ path: nextPath, file });
    return;
  }
  if (entry.isDirectory) {
    const children = await readDirectoryEntries(entry);
    for (const child of children) {
      if (out.length > MAX_UPLOAD_FILES) return;
      await collectFromEntry(child, nextPath, out);
    }
  }
}

export function AiSearchUploadDialog({
  open,
  onOpenChange,
  namespaceName,
  instanceId,
  onUploaded,
}: {
  open: boolean;
  onOpenChange: (open: boolean) => void;
  namespaceName: string;
  instanceId: string;
  onUploaded: () => Promise<void>;
}) {
  const { client, instanceId: accountId } = useAuth();
  const feedback = useMutationFeedback();
  const folderInputRef = useRef<HTMLInputElement>(null);

  const [files, setFiles] = useState<QueuedFile[]>([]);
  const [alertMessage, setAlertMessage] = useState<string | null>(null);
  const [uploading, setUploading] = useState(false);
  const [batchCompleted, setBatchCompleted] = useState(false);

  useEffect(() => {
    const input = folderInputRef.current;
    if (!input) return;
    input.setAttribute("webkitdirectory", "");
    input.setAttribute("directory", "");
  }, [open]);

  function resetState() {
    setFiles([]);
    setAlertMessage(null);
    setUploading(false);
    setBatchCompleted(false);
  }

  function handleOpenChange(next: boolean) {
    if (uploading) return;
    if (!next) resetState();
    onOpenChange(next);
  }

  function stageCandidates(candidates: Array<{ path: string; file: File }>) {
    setBatchCompleted(false);
    if (candidates.length > MAX_UPLOAD_FILES) {
      setAlertMessage(
        `You can upload up to ${MAX_UPLOAD_FILES} files at once.`,
      );
      return;
    }
    const emptyFiles = candidates.filter((item) => item.file.size === 0);
    if (emptyFiles.length > 0) {
      setAlertMessage("Files must be nonempty to be indexed.");
      return;
    }
    setAlertMessage(null);
    setFiles(
      candidates.map((item) => ({
        id: crypto.randomUUID(),
        path: item.path,
        file: new File([item.file], item.path, {
          type: item.file.type || "application/octet-stream",
        }),
        status: "pending",
      })),
    );
  }

  async function handleDrop(dataTransfer: DataTransfer) {
    const items = Array.from(dataTransfer.items ?? []);
    const collected: Array<{ path: string; file: File }> = [];
    const entries: DropEntryLike[] = [];
    for (const item of items) {
      const getter = (
        item as unknown as {
          webkitGetAsEntry?: () => DropEntryLike | null;
        }
      ).webkitGetAsEntry;
      const entry = getter ? getter.call(item) : null;
      if (entry) entries.push(entry);
    }

    if (entries.length > 0) {
      for (const entry of entries) {
        await collectFromEntry(entry, "", collected);
        if (collected.length > MAX_UPLOAD_FILES) break;
      }
      stageCandidates(collected);
      return;
    }

    const rawFiles = Array.from(dataTransfer.files ?? []);
    stageCandidates(
      rawFiles.map((file) => ({
        path: file.webkitRelativePath || file.name,
        file,
      })),
    );
  }

  async function handleUpload() {
    if (!client || !accountId || !files.length || uploading) return;
    setUploading(true);
    setAlertMessage(null);
    let succeeded = 0;
    try {
      for (const item of files) {
        setFiles((current) =>
          current.map((row) =>
            row.id === item.id ? { ...row, status: "uploading" } : row,
          ),
        );
        try {
          await client.aiSearch.namespaces.instances.items.upload(instanceId, {
            account_id: accountId,
            namespace: namespaceName,
            file: { file: item.file },
          });
          succeeded += 1;
          setFiles((current) =>
            current.map((row) =>
              row.id === item.id ? { ...row, status: "done" } : row,
            ),
          );
        } catch (error) {
          setFiles((current) =>
            current.map((row) =>
              row.id === item.id
                ? {
                    ...row,
                    status: "failed",
                    error:
                      error instanceof Error ? error.message : "Upload failed.",
                  }
                : row,
            ),
          );
        }
      }
      setBatchCompleted(true);
      if (succeeded > 0) {
        await onUploaded();
        feedback.success(
          `${succeeded} file${succeeded === 1 ? "" : "s"} uploaded for indexing.`,
        );
      }
    } finally {
      setUploading(false);
    }
  }

  const doneCount = files.filter(
    (item) => item.status === "done" || item.status === "failed",
  ).length;
  const succeededCount = files.filter((item) => item.status === "done").length;
  const failedCount = files.filter((item) => item.status === "failed").length;
  const pendingCount = files.filter((item) => item.status === "pending").length;

  return (
    <Dialog
      open={open}
      onOpenChange={handleOpenChange}
      title="Upload files"
      description="Upload up to 100 nonempty files or folders to index into built-in storage."
      size="lg"
      footer={
        <>
          <Button
            variant="secondary"
            disabled={uploading}
            onClick={() => handleOpenChange(false)}
          >
            Close
          </Button>
          <Button
            variant="primary"
            disabled={pendingCount === 0 || uploading || batchCompleted}
            loading={uploading}
            onClick={() => void handleUpload()}
          >
            Upload files
          </Button>
        </>
      }
    >
      <div className="grid gap-4">
        <div
          aria-label="Drop files or folders"
          className="border-line-strong bg-subtle/50 flex flex-col items-center justify-center gap-3 rounded-xl border border-dashed px-4 py-7 text-center"
          onDragOver={(event) => event.preventDefault()}
          onDrop={(event) => {
            event.preventDefault();
            void handleDrop(event.dataTransfer);
          }}
        >
          <IconCloudUpload size={24} className="text-fg-muted" />
          <p className="text-fg text-sm font-medium">
            Drop files or folders here
          </p>
          <div className="flex flex-wrap items-center justify-center gap-2">
            <label className="border-line-strong bg-surface text-fg hover:bg-subtle inline-flex h-9 cursor-pointer items-center gap-2 rounded-lg border px-3.5 text-sm font-medium">
              <IconFile size={15} />
              <span>Choose files</span>
              <input
                type="file"
                multiple
                aria-label="Choose files"
                className="sr-only"
                disabled={uploading}
                onChange={(event) => {
                  const picked = Array.from(event.target.files ?? []);
                  event.target.value = "";
                  stageCandidates(
                    picked.map((file) => ({ path: file.name, file })),
                  );
                }}
              />
            </label>
            <label className="border-line-strong bg-surface text-fg hover:bg-subtle inline-flex h-9 cursor-pointer items-center gap-2 rounded-lg border px-3.5 text-sm font-medium">
              <IconFolderUp size={15} />
              <span>Choose a folder</span>
              <input
                ref={folderInputRef}
                type="file"
                multiple
                aria-label="Choose a folder"
                className="sr-only"
                disabled={uploading}
                onChange={(event) => {
                  const picked = Array.from(event.target.files ?? []);
                  event.target.value = "";
                  stageCandidates(
                    picked.map((file) => ({
                      path: file.webkitRelativePath || file.name,
                      file,
                    })),
                  );
                }}
              />
            </label>
          </div>
        </div>

        {alertMessage ? <Alert tone="danger">{alertMessage}</Alert> : null}

        {doneCount > 0 || uploading ? (
          <div
            aria-label="Upload progress"
            className="border-line bg-subtle/50 text-fg flex flex-wrap items-center justify-between gap-2 rounded-lg border px-3 py-2 text-xs"
          >
            <span className="font-medium">
              Uploaded {doneCount}/{files.length}
            </span>
            <span className="text-fg-muted">
              {succeededCount} succeeded, {failedCount} failed
            </span>
          </div>
        ) : null}

        {files.length > 0 ? (
          <ul className="grid max-h-56 gap-1.5 overflow-y-auto">
            {files.map((item) => (
              <li
                key={item.id}
                className="border-line flex items-center justify-between gap-2 rounded-lg border px-3 py-2 text-xs"
              >
                <span
                  title={item.path}
                  className="text-fg min-w-0 flex-1 truncate font-mono"
                >
                  {item.path}
                </span>
                <span className="text-fg-muted">
                  {formatBytes(item.file.size)}
                </span>
                {item.status === "done" ? (
                  <Badge tone="success">Uploaded</Badge>
                ) : item.status === "failed" ? (
                  <Badge tone="danger">{item.error ?? "Failed"}</Badge>
                ) : item.status === "uploading" ? (
                  <Badge tone="info">Uploading</Badge>
                ) : (
                  <Button
                    variant="ghost"
                    size="icon"
                    aria-label={`Remove ${item.path}`}
                    disabled={uploading}
                    onClick={() =>
                      setFiles((current) =>
                        current.filter((entry) => entry.id !== item.id),
                      )
                    }
                  >
                    <IconTrash size={14} />
                  </Button>
                )}
              </li>
            ))}
          </ul>
        ) : null}
      </div>
    </Dialog>
  );
}
