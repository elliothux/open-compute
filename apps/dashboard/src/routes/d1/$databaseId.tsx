import {
  IconEdit,
  IconPlayerPlay,
  IconTable,
  IconTrash,
} from "@tabler/icons-react";
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { createFileRoute, useNavigate } from "@tanstack/react-router";
import { useEffect, useState } from "react";
import type { D1MigrationRequest } from "@open-compute/sdk";
import { Alert } from "../../components/ui/alert";
import { Badge } from "../../components/ui/badge";
import { Button } from "../../components/ui/button";
import {
  Card,
  CardContent,
  CardDescription,
  CardHeader,
  CardTitle,
} from "../../components/ui/card";
import { CodeViewer } from "../../components/ui/code-viewer";
import { ConfirmDialog } from "../../components/ui/confirm-dialog";
import { CopyButton } from "../../components/ui/copy-button";
import {
  DefinitionList,
  EmptyState,
  ErrorState,
  PageHeader,
  Section,
} from "../../components/ui/empty-state";
import { Input, Textarea } from "../../components/ui/input";
import { LoadingState } from "../../components/ui/spinner";
import {
  Table,
  TableBody,
  TableCell,
  TableHead,
  TableHeader,
  TableRow,
} from "../../components/ui/table";
import { formatBytes, formatDateTime } from "../../lib/format";
import { setDetailBreadcrumb } from "../../lib/navigation-store";
import { useAuth } from "../../lib/operator-auth";
import { d1DatabaseQuery, queryKeys } from "../../lib/query-keys";
import { useMutationFeedback } from "../../lib/toast-store";
import { D1TimeTravelSection } from "./-time-travel";

type D1Tab =
  "tables" | "console" | "transfer" | "migrations" | "time-travel" | "settings";

interface SchemaTableRow {
  name: string;
  type: string;
  sql: string | null;
}

export const Route = createFileRoute("/d1/$databaseId")({
  component: D1DetailPage,
});

function quoteIdentifier(identifier: string): string {
  return `"${identifier.replaceAll('"', '""')}"`;
}

function parseSqlParams(text: string): string[] | undefined {
  const trimmed = text.trim();
  if (!trimmed) return undefined;
  const parsed: unknown = JSON.parse(trimmed);
  if (!Array.isArray(parsed)) {
    throw new Error("Parameters must be a JSON array.");
  }
  return parsed.map((value) =>
    typeof value === "string" ? value : JSON.stringify(value),
  );
}

function parseMigrations(source: string): D1MigrationRequest {
  const parsed: unknown = JSON.parse(source);
  if (!Array.isArray(parsed) || parsed.length === 0) {
    throw new Error("Provide a non-empty JSON array of migrations.");
  }
  return parsed as D1MigrationRequest;
}

function D1DetailPage() {
  const { databaseId } = Route.useParams();
  const { client, instanceId } = useAuth();
  const navigate = useNavigate();
  const queryClient = useQueryClient();
  const feedback = useMutationFeedback();
  const enabled = client !== null && instanceId !== null;

  const [tab, setTab] = useState<D1Tab>("tables");
  const [selectedTable, setSelectedTable] = useState<string | null>(null);

  const [sql, setSql] = useState("");
  const [paramsInput, setParamsInput] = useState("");
  const [consoleResult, setConsoleResult] = useState<unknown>(null);

  const [exportBookmark, setExportBookmark] = useState("");
  const [exportResult, setExportResult] = useState<unknown>(null);
  const [importAction, setImportAction] = useState<"init" | "ingest" | "poll">(
    "init",
  );
  const [importEtag, setImportEtag] = useState("");
  const [importFilename, setImportFilename] = useState("");
  const [importBookmark, setImportBookmark] = useState("");
  const [importResult, setImportResult] = useState<unknown>(null);

  const [migrationJson, setMigrationJson] = useState(
    '[\n  {\n    "id": 1,\n    "name": "0001_init.sql",\n    "sha256": "",\n    "sql": "CREATE TABLE IF NOT EXISTS items (id INTEGER PRIMARY KEY, name TEXT);"\n  }\n]',
  );

  const [renaming, setRenaming] = useState(false);
  const [renameDraft, setRenameDraft] = useState("");
  const [deleteOpen, setDeleteOpen] = useState(false);

  const database = useQuery(d1DatabaseQuery(client, instanceId, databaseId));
  const name = database.data?.name ?? databaseId;

  useEffect(() => {
    setDetailBreadcrumb({
      path: `/d1/${databaseId}`,
      name,
    });
    return () => setDetailBreadcrumb(null);
  }, [databaseId, name]);

  const schemaTables = useQuery({
    queryKey: queryKeys.d1(instanceId, databaseId, "schema"),
    queryFn: async ({ signal }) => {
      const response = await client!.d1.database.query(
        databaseId,
        {
          account_id: instanceId!,
          sql: "SELECT name, type, sql FROM sqlite_master WHERE type IN ('table', 'view') AND name NOT LIKE 'sqlite_%' ORDER BY name;",
        },
        { signal },
      );
      const first = response.result[0];
      return (first?.results ?? []) as unknown as SchemaTableRow[];
    },
    enabled: enabled && tab === "tables",
  });

  const activeTableName = selectedTable ?? schemaTables.data?.[0]?.name ?? null;

  const tablePreview = useQuery({
    queryKey: queryKeys.d1(instanceId, databaseId, "table", activeTableName),
    queryFn: async ({ signal }) => {
      const response = await client!.d1.database.query(
        databaseId,
        {
          account_id: instanceId!,
          sql: `SELECT * FROM ${quoteIdentifier(activeTableName!)} LIMIT 50;`,
        },
        { signal },
      );
      return (response.result[0]?.results ?? []) as Record<string, unknown>[];
    },
    enabled: enabled && tab === "tables" && activeTableName !== null,
  });

  const migrations = useQuery({
    queryKey: queryKeys.d1(instanceId, databaseId, "migrations"),
    queryFn: ({ signal }) =>
      client!.openCompute.d1.migrations.list(instanceId!, databaseId, {
        signal,
      }),
    enabled: enabled && tab === "migrations",
  });

  const runSql = useMutation({
    mutationFn: async (rawMode: boolean) => {
      const params = parseSqlParams(paramsInput);
      const request = {
        account_id: instanceId!,
        sql: sql.trim(),
        ...(params ? { params } : {}),
      };
      const response = rawMode
        ? await client!.d1.database.raw(databaseId, request)
        : await client!.d1.database.query(databaseId, request);
      return response.result;
    },
    onSuccess: (result) => {
      setConsoleResult(result);
      void queryClient.invalidateQueries({
        queryKey: queryKeys.d1(instanceId, databaseId, "schema"),
      });
    },
    onError: (error) =>
      feedback.failure(error, "Unable to execute the SQL statement."),
  });

  const exportDatabase = useMutation({
    mutationFn: () =>
      client!.d1.database.export(databaseId, {
        account_id: instanceId!,
        output_format: "polling",
        ...(exportBookmark.trim()
          ? { current_bookmark: exportBookmark.trim() }
          : {}),
      }),
    onSuccess: (result) => {
      setExportResult(result);
      if (result.at_bookmark) setExportBookmark(result.at_bookmark);
    },
    onError: (error) =>
      feedback.failure(error, "Unable to export the database."),
  });

  const importDatabase = useMutation({
    mutationFn: () => {
      if (importAction === "init") {
        return client!.d1.database.import(databaseId, {
          account_id: instanceId!,
          action: "init",
          etag: importEtag.trim(),
        });
      }
      if (importAction === "ingest") {
        return client!.d1.database.import(databaseId, {
          account_id: instanceId!,
          action: "ingest",
          etag: importEtag.trim(),
          filename: importFilename.trim(),
        });
      }
      return client!.d1.database.import(databaseId, {
        account_id: instanceId!,
        action: "poll",
        current_bookmark: importBookmark.trim(),
      });
    },
    onSuccess: (result) => {
      setImportResult(result);
      if (result.filename) setImportFilename(result.filename);
      if (result.at_bookmark) setImportBookmark(result.at_bookmark);
    },
    onError: (error) =>
      feedback.failure(error, "Unable to continue the database import."),
  });

  const applyMigrations = useMutation({
    mutationFn: () =>
      client!.openCompute.d1.migrations.apply(
        instanceId!,
        databaseId,
        parseMigrations(migrationJson),
      ),
    onSuccess: async () => {
      await migrations.refetch();
      await queryClient.invalidateQueries({
        queryKey: queryKeys.d1(instanceId, databaseId, "schema"),
      });
      feedback.success("Migrations applied.");
    },
    onError: (error) =>
      feedback.failure(error, "Unable to apply D1 migrations."),
  });

  const renameDatabase = useMutation({
    mutationFn: () =>
      client!.openCompute.d1.rename(instanceId!, databaseId, {
        name: renameDraft.trim(),
      }),
    onSuccess: async () => {
      setRenaming(false);
      await queryClient.invalidateQueries({
        queryKey: queryKeys.d1(instanceId),
      });
      feedback.success("D1 database renamed.");
    },
    onError: (error) =>
      feedback.failure(error, "Unable to rename the D1 database."),
  });

  if (database.isLoading) return <LoadingState />;
  if (database.error) {
    return (
      <ErrorState
        error={database.error}
        onRetry={() => void database.refetch()}
      />
    );
  }

  const activeSchema = schemaTables.data?.find(
    (row) => row.name === activeTableName,
  );
  const previewRows = tablePreview.data ?? [];
  const previewColumns = previewRows[0] ? Object.keys(previewRows[0]) : [];

  return (
    <div className="grid gap-6">
      <PageHeader
        title={name}
        description={
          <span className="inline-flex flex-wrap items-center gap-2 font-mono text-xs">
            <span>{databaseId}</span>
            <CopyButton value={databaseId} label="Copy UUID" />
            <span>· {formatBytes(database.data?.file_size)}</span>
          </span>
        }
        actions={
          <div className="flex flex-wrap items-center gap-2">
            {(
              [
                ["tables", "Tables"],
                ["console", "Console"],
                ["transfer", "Export / Import"],
                ["migrations", "Migrations"],
                ["time-travel", "Time travel"],
                ["settings", "Settings"],
              ] as const
            ).map(([value, label]) => (
              <Button
                key={value}
                variant={tab === value ? "primary" : "secondary"}
                size="sm"
                onClick={() => setTab(value)}
              >
                {label}
              </Button>
            ))}
          </div>
        }
      />

      {tab === "tables" ? (
        <div className="grid gap-5 lg:grid-cols-[260px_1fr]">
          <Card className="h-fit">
            <CardHeader>
              <CardTitle>Schema</CardTitle>
              <Button
                variant="ghost"
                size="sm"
                onClick={() => void schemaTables.refetch()}
              >
                Refresh
              </Button>
            </CardHeader>
            <CardContent className="grid gap-1 p-2">
              {schemaTables.isLoading ? (
                <LoadingState rows={3} />
              ) : schemaTables.error ? (
                <ErrorState error={schemaTables.error} />
              ) : !schemaTables.data?.length ? (
                <p className="text-fg-muted px-3 py-4 text-xs">
                  No tables yet. Create one in the SQL Console or apply a
                  migration.
                </p>
              ) : (
                schemaTables.data.map((table) => (
                  <button
                    key={table.name}
                    type="button"
                    onClick={() => setSelectedTable(table.name)}
                    className={`flex w-full cursor-pointer items-center justify-between gap-2 rounded-lg px-3 py-2 text-left text-sm transition-colors ${
                      activeTableName === table.name
                        ? "bg-accent-soft text-accent font-medium"
                        : "text-fg hover:bg-subtle"
                    }`}
                  >
                    <span className="flex min-w-0 items-center gap-2">
                      <IconTable size={15} className="shrink-0" />
                      <span className="truncate font-mono text-xs">
                        {table.name}
                      </span>
                    </span>
                    <Badge tone="neutral">{table.type}</Badge>
                  </button>
                ))
              )}
            </CardContent>
          </Card>

          <div className="grid min-w-0 gap-4">
            {!activeTableName ? (
              <EmptyState
                title="No table selected"
                description="Run CREATE TABLE in the Console or apply a migration to inspect table rows."
                action={
                  <Button variant="primary" onClick={() => setTab("console")}>
                    Open Console
                  </Button>
                }
              />
            ) : (
              <>
                {activeSchema?.sql ? (
                  <Card>
                    <CardHeader>
                      <CardTitle>{activeTableName}</CardTitle>
                    </CardHeader>
                    <CardContent>
                      <CodeViewer
                        code={activeSchema.sql}
                        language="sql"
                        maxHeightClassName="max-h-40"
                      />
                    </CardContent>
                  </Card>
                ) : null}

                <Section
                  title={`Rows (first 50)`}
                  actions={
                    <Button
                      variant="secondary"
                      size="sm"
                      onClick={() => void tablePreview.refetch()}
                    >
                      Refresh
                    </Button>
                  }
                >
                  {tablePreview.isLoading ? (
                    <LoadingState rows={3} />
                  ) : tablePreview.error ? (
                    <ErrorState error={tablePreview.error} />
                  ) : previewRows.length === 0 ? (
                    <EmptyState
                      title="Table is empty"
                      description={`No rows in ${activeTableName}.`}
                    />
                  ) : (
                    <Card className="overflow-hidden">
                      <Table className="min-w-xl">
                        <TableHeader>
                          <TableRow>
                            {previewColumns.map((column) => (
                              <TableHead key={column} className="font-mono">
                                {column}
                              </TableHead>
                            ))}
                          </TableRow>
                        </TableHeader>
                        <TableBody>
                          {previewRows.map((row, index) => (
                            <TableRow key={index}>
                              {previewColumns.map((column) => (
                                <TableCell
                                  key={column}
                                  className="max-w-xs truncate font-mono text-xs"
                                >
                                  {row[column] === null ||
                                  row[column] === undefined
                                    ? "NULL"
                                    : typeof row[column] === "object"
                                      ? JSON.stringify(row[column])
                                      : String(row[column])}
                                </TableCell>
                              ))}
                            </TableRow>
                          ))}
                        </TableBody>
                      </Table>
                    </Card>
                  )}
                </Section>
              </>
            )}
          </div>
        </div>
      ) : null}

      {tab === "console" ? (
        <div className="grid gap-5">
          <Card>
            <CardHeader>
              <div>
                <CardTitle>SQL Console</CardTitle>
                <CardDescription>
                  Execute SQL statements against {name} using the query or raw
                  API.
                </CardDescription>
              </div>
            </CardHeader>
            <CardContent className="grid gap-3">
              <Textarea
                label="SQL statement"
                rows={5}
                className="font-mono text-xs"
                placeholder="SELECT name FROM sqlite_master WHERE type = 'table';"
                value={sql}
                onChange={(event) => setSql(event.target.value)}
              />
              <Input
                label="Parameters (optional JSON array)"
                placeholder='["value1", 42]'
                value={paramsInput}
                onChange={(event) => setParamsInput(event.target.value)}
              />
              <div className="flex flex-wrap items-center gap-2">
                <Button
                  variant="primary"
                  disabled={!sql.trim() || runSql.isPending}
                  loading={runSql.isPending}
                  onClick={() => runSql.mutate(false)}
                >
                  <IconPlayerPlay size={15} />
                  Execute
                </Button>
                <Button
                  variant="secondary"
                  disabled={!sql.trim() || runSql.isPending}
                  onClick={() => runSql.mutate(true)}
                >
                  Execute raw
                </Button>
              </div>
            </CardContent>
          </Card>

          {consoleResult !== null ? (
            <Section title="Query result">
              <CodeViewer
                code={JSON.stringify(consoleResult, null, 2)}
                language="json"
                maxHeightClassName="max-h-96"
              />
            </Section>
          ) : null}
        </div>
      ) : null}

      {tab === "transfer" ? (
        <div className="grid gap-5 lg:grid-cols-2">
          <Card>
            <CardHeader>
              <div>
                <CardTitle>Export SQL</CardTitle>
                <CardDescription>
                  Poll the D1 export endpoint to obtain a SQL dump bookmark and
                  signed URL.
                </CardDescription>
              </div>
            </CardHeader>
            <CardContent className="grid gap-3">
              <Input
                label="Current bookmark (optional)"
                placeholder="Returned on first poll"
                value={exportBookmark}
                onChange={(event) => setExportBookmark(event.target.value)}
              />
              <div>
                <Button
                  variant="primary"
                  loading={exportDatabase.isPending}
                  onClick={() => exportDatabase.mutate()}
                >
                  Start / poll export
                </Button>
              </div>
              {exportResult !== null ? (
                <CodeViewer
                  code={JSON.stringify(exportResult, null, 2)}
                  language="json"
                />
              ) : null}
            </CardContent>
          </Card>

          <Card>
            <CardHeader>
              <div>
                <CardTitle>Import SQL</CardTitle>
                <CardDescription>
                  Run D1 import init, ingest, or poll operations against this
                  database.
                </CardDescription>
              </div>
            </CardHeader>
            <CardContent className="grid gap-3">
              <div className="flex flex-wrap gap-2">
                {(["init", "ingest", "poll"] as const).map((action) => (
                  <Button
                    key={action}
                    variant={importAction === action ? "primary" : "secondary"}
                    size="sm"
                    onClick={() => setImportAction(action)}
                  >
                    {action}
                  </Button>
                ))}
              </div>
              {importAction !== "poll" ? (
                <Input
                  label="ETag (SHA-256 / MD5 hex)"
                  value={importEtag}
                  onChange={(event) => setImportEtag(event.target.value)}
                />
              ) : null}
              {importAction === "ingest" ? (
                <Input
                  label="Filename"
                  value={importFilename}
                  onChange={(event) => setImportFilename(event.target.value)}
                />
              ) : null}
              {importAction === "poll" ? (
                <Input
                  label="Current bookmark"
                  value={importBookmark}
                  onChange={(event) => setImportBookmark(event.target.value)}
                />
              ) : null}
              <div>
                <Button
                  variant="primary"
                  loading={importDatabase.isPending}
                  onClick={() => importDatabase.mutate()}
                >
                  Run import ({importAction})
                </Button>
              </div>
              {importResult !== null ? (
                <CodeViewer
                  code={JSON.stringify(importResult, null, 2)}
                  language="json"
                />
              ) : null}
            </CardContent>
          </Card>
        </div>
      ) : null}

      {tab === "migrations" ? (
        <div className="grid gap-5">
          <Section title="Applied migrations">
            {migrations.isLoading ? (
              <LoadingState rows={3} />
            ) : migrations.error ? (
              <ErrorState
                error={migrations.error}
                onRetry={() => void migrations.refetch()}
              />
            ) : !migrations.data?.length ? (
              <EmptyState
                title="No applied migrations"
                description="Apply SQL migrations below to track schema versions."
              />
            ) : (
              <Card className="overflow-hidden">
                <Table className="min-w-xl">
                  <TableHeader>
                    <TableRow>
                      <TableHead>ID</TableHead>
                      <TableHead>Name</TableHead>
                      <TableHead>SHA-256</TableHead>
                      <TableHead>Applied</TableHead>
                    </TableRow>
                  </TableHeader>
                  <TableBody>
                    {migrations.data.map((item) => (
                      <TableRow key={item.id}>
                        <TableCell className="font-mono text-xs">
                          {item.id}
                        </TableCell>
                        <TableCell className="font-mono text-xs font-medium">
                          {item.name}
                        </TableCell>
                        <TableCell className="text-fg-muted max-w-xs truncate font-mono text-xs">
                          {item.sha256}
                        </TableCell>
                        <TableCell className="text-fg-muted text-xs">
                          {formatDateTime(item.applied_at_ms)}
                        </TableCell>
                      </TableRow>
                    ))}
                  </TableBody>
                </Table>
              </Card>
            )}
          </Section>

          <Card>
            <CardHeader>
              <CardTitle>Apply migrations</CardTitle>
            </CardHeader>
            <CardContent className="grid gap-3">
              <Alert tone="info">
                Provide a JSON array of migration objects with <code>id</code>,{" "}
                <code>name</code>, <code>sha256</code>, and <code>sql</code>.
              </Alert>
              <Textarea
                label="Migrations JSON"
                rows={7}
                className="font-mono text-xs"
                value={migrationJson}
                onChange={(event) => setMigrationJson(event.target.value)}
              />
              <div>
                <Button
                  variant="primary"
                  loading={applyMigrations.isPending}
                  onClick={() => applyMigrations.mutate()}
                >
                  Apply migrations
                </Button>
              </div>
            </CardContent>
          </Card>
        </div>
      ) : null}

      {tab === "time-travel" ? (
        <D1TimeTravelSection databaseId={databaseId} databaseName={name} />
      ) : null}

      {tab === "settings" ? (
        <div className="grid gap-5">
          <Card>
            <CardHeader>
              <CardTitle>General</CardTitle>
              {!renaming ? (
                <Button
                  variant="secondary"
                  size="sm"
                  onClick={() => {
                    setRenameDraft(name);
                    setRenaming(true);
                  }}
                >
                  <IconEdit size={14} />
                  Rename
                </Button>
              ) : null}
            </CardHeader>
            <CardContent className="grid gap-4">
              {renaming ? (
                <form
                  className="grid max-w-md gap-3"
                  onSubmit={(event) => {
                    event.preventDefault();
                    if (
                      renameDraft.trim() &&
                      renameDraft.trim() !== name &&
                      !renameDatabase.isPending
                    ) {
                      renameDatabase.mutate();
                    }
                  }}
                >
                  <Input
                    label="Name"
                    value={renameDraft}
                    onChange={(event) => setRenameDraft(event.target.value)}
                    autoFocus
                  />
                  <div className="flex items-center gap-2">
                    <Button
                      type="submit"
                      variant="primary"
                      size="sm"
                      disabled={
                        !renameDraft.trim() ||
                        renameDraft.trim() === name ||
                        renameDatabase.isPending
                      }
                      loading={renameDatabase.isPending}
                    >
                      Save
                    </Button>
                    <Button
                      type="button"
                      variant="secondary"
                      size="sm"
                      onClick={() => setRenaming(false)}
                    >
                      Cancel
                    </Button>
                  </div>
                </form>
              ) : (
                <DefinitionList
                  items={[
                    { label: "Name", value: name },
                    {
                      label: "UUID",
                      value: (
                        <code className="font-mono text-xs">{databaseId}</code>
                      ),
                    },
                    {
                      label: "Size",
                      value: formatBytes(database.data?.file_size),
                    },
                    {
                      label: "Created",
                      value: formatDateTime(database.data?.created_at),
                    },
                  ]}
                />
              )}
            </CardContent>
          </Card>

          <Card>
            <CardHeader>
              <CardTitle>Delete database</CardTitle>
              <Button
                variant="danger"
                size="sm"
                onClick={() => setDeleteOpen(true)}
              >
                <IconTrash size={14} />
                Delete
              </Button>
            </CardHeader>
            <CardContent>
              <p className="text-fg-muted text-sm">
                Permanently delete this D1 database and its tables.
              </p>
            </CardContent>
          </Card>
        </div>
      ) : null}

      <ConfirmDialog
        open={deleteOpen}
        onOpenChange={setDeleteOpen}
        title={`Delete ${name}`}
        description="Deleting this D1 database permanently removes all tables and rows."
        confirmLabel="Delete"
        tone="danger"
        requireMatch={name}
        requireMatchLabel="Resource name"
        onConfirm={async () => {
          if (!client || !instanceId) return;
          try {
            await client.d1.database.delete(databaseId, {
              account_id: instanceId,
            });
          } catch (error) {
            feedback.failure(error, "Unable to delete the D1 database.");
            throw error;
          }
          await queryClient.invalidateQueries({
            queryKey: queryKeys.d1(instanceId),
          });
          feedback.success("D1 database deleted.");
          await navigate({ to: "/d1" });
        }}
      />
    </div>
  );
}
