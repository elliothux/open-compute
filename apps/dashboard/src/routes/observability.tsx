import { IconActivity } from "@tabler/icons-react";
import { useQuery } from "@tanstack/react-query";
import { createFileRoute, Link } from "@tanstack/react-router";
import { useMemo, useState } from "react";
import { ProductIcon } from "../components/product-icon";
import { Badge } from "../components/ui/badge";
import { Button } from "../components/ui/button";
import { Card, CardContent, StatCard } from "../components/ui/card";
import {
  CatalogToolbar,
  EmptyState,
  ErrorState,
  PageHeader,
  Section,
} from "../components/ui/empty-state";
import { LoadingState } from "../components/ui/spinner";
import {
  Table,
  TableBody,
  TableCell,
  TableHead,
  TableHeader,
  TableRow,
} from "../components/ui/table";
import { normalizeRfc3339 } from "../lib/format";
import { useAuth } from "../lib/operator-auth";
import { queryKeys } from "../lib/query-keys";

export const Route = createFileRoute("/observability")({
  component: ObservabilityPage,
});

function sourceText(value: unknown): string {
  if (typeof value === "string") return value;
  return JSON.stringify(value) ?? "null";
}

function ObservabilityPage() {
  const { client, instanceId } = useAuth();
  const enabled = client !== null && instanceId !== null;
  const [hours, setHours] = useState(1);
  const [search, setSearch] = useState("");
  const [rangeEnd, setRangeEnd] = useState(() => Date.now());
  const from = rangeEnd - hours * 60 * 60 * 1_000;

  const usage = useQuery({
    queryKey: queryKeys.observability(instanceId, "usage", hours, rangeEnd),
    queryFn: ({ signal }) =>
      client!.openCompute.workers.observability.usage(instanceId!, {
        signal,
        query: { from, to: rangeEnd },
      }),
    enabled,
    refetchInterval: 30_000,
  });

  const logs = useQuery({
    queryKey: queryKeys.observability(instanceId, "events", hours, rangeEnd),
    queryFn: ({ signal }) =>
      client!.workers.observability.telemetry.query(
        {
          account_id: instanceId!,
          queryId: "dashboard-account-observability",
          timeframe: { from, to: rangeEnd },
          view: "events",
          limit: 100,
          parameters: { datasets: ["cloudflare-workers"], filters: [] },
        },
        { signal },
      ),
    enabled,
    refetchInterval: 10_000,
  });

  const events = useMemo(() => {
    const query = search.trim().toLowerCase();
    return (logs.data?.events?.events ?? []).filter((event) => {
      const service = event.$workers?.scriptName ?? "";
      return `${service} ${event.$metadata.level ?? event.$metadata.type} ${sourceText(event.source)}`
        .toLowerCase()
        .includes(query);
    });
  }, [logs.data, search]);

  const breakdown = usage.data?.breakdown ?? [];
  const services = new Set(breakdown.map((item) => item.service)).size;
  const peak = Math.max(1, ...breakdown.map((item) => item.count));

  return (
    <div className="grid gap-6">
      <PageHeader
        title="Observability"
        description="Search persisted Workers Logs and event usage across this instance."
      />

      <CatalogToolbar
        value={search}
        onChange={setSearch}
        onRefresh={() => {
          setRangeEnd(Date.now());
          void usage.refetch();
          void logs.refetch();
        }}
        refreshing={usage.isFetching || logs.isFetching}
        placeholder="Search service, level, or message"
        actions={
          <div className="flex items-center gap-1.5" aria-label="Time range">
            {[1, 6, 24].map((value) => (
              <Button
                key={value}
                size="sm"
                variant={hours === value ? "primary" : "secondary"}
                onClick={() => {
                  setHours(value);
                  setRangeEnd(Date.now());
                }}
              >
                Last {value}h
              </Button>
            ))}
          </div>
        }
      />

      {usage.isLoading ? (
        <LoadingState rows={3} />
      ) : usage.error ? (
        <ErrorState error={usage.error} onRetry={() => void usage.refetch()} />
      ) : (
        <>
          <div className="grid gap-3 sm:grid-cols-2 lg:grid-cols-4">
            <StatCard
              label="Events"
              value={(usage.data?.events ?? 0).toLocaleString()}
            />
            <StatCard label="Services" value={services} />
            <StatCard
              label="Errors shown"
              value={
                events.filter((event) => event.$metadata.level === "error")
                  .length
              }
            />
            <StatCard label="Time range" value={`${hours}h`} />
          </div>

          <Section
            title="Events"
            description="Persisted event volume by service and UTC day."
          >
            <Card>
              <CardContent>
                <div
                  className="flex h-40 items-end gap-2 overflow-x-auto"
                  aria-label="Event volume"
                >
                  {breakdown.length > 0 ? (
                    breakdown.map((item, index) => (
                      <Link
                        key={`${item.bin}-${item.service}-${index}`}
                        to="/workers/$workerId"
                        params={{ workerId: item.service }}
                        className="group flex h-full min-w-14 flex-1 flex-col justify-end gap-2"
                        title={`${item.service}: ${item.count} events`}
                      >
                        <span
                          className="bg-accent group-hover:bg-accent-hover min-h-1 rounded-t transition-colors"
                          style={{
                            height: `${Math.max(5, (item.count / peak) * 100)}%`,
                          }}
                        />
                        <span className="text-fg-muted truncate text-center text-xs">
                          {item.service}
                        </span>
                      </Link>
                    ))
                  ) : (
                    <div className="text-fg-muted m-auto text-sm">
                      No events in this time range.
                    </div>
                  )}
                </div>
              </CardContent>
            </Card>
          </Section>
        </>
      )}

      <Section
        title="Workers Logs"
        description="The latest 100 persisted events."
      >
        {logs.isLoading ? (
          <LoadingState rows={5} />
        ) : logs.error ? (
          <ErrorState error={logs.error} onRetry={() => void logs.refetch()} />
        ) : events.length > 0 ? (
          <Card className="overflow-hidden">
            <Table className="min-w-2xl">
              <TableHeader>
                <TableRow>
                  <TableHead>Timestamp</TableHead>
                  <TableHead>Level</TableHead>
                  <TableHead>Worker</TableHead>
                  <TableHead>Message</TableHead>
                </TableRow>
              </TableHeader>
              <TableBody>
                {events.map((event, index) => {
                  const service =
                    event.$workers?.scriptName ?? "Unknown Worker";
                  const level =
                    event.$metadata.level ?? event.$metadata.type ?? "event";
                  return (
                    <TableRow
                      key={event.$metadata.id ?? `${event.timestamp}-${index}`}
                    >
                      <TableCell className="text-fg-muted font-mono text-xs whitespace-nowrap">
                        {normalizeRfc3339(event.timestamp) ?? "—"}
                      </TableCell>
                      <TableCell>
                        <Badge
                          tone={
                            level === "error"
                              ? "danger"
                              : level === "warn"
                                ? "warning"
                                : "info"
                          }
                        >
                          {level}
                        </Badge>
                      </TableCell>
                      <TableCell>
                        <Link
                          to="/workers/$workerId"
                          params={{ workerId: service }}
                          className="text-link inline-flex items-center gap-1.5 font-medium hover:underline"
                        >
                          <ProductIcon product="Workers" size={15} />
                          <span className="truncate">{service}</span>
                        </Link>
                      </TableCell>
                      <TableCell className="font-mono text-xs break-all">
                        {sourceText(event.source)}
                      </TableCell>
                    </TableRow>
                  );
                })}
              </TableBody>
            </Table>
          </Card>
        ) : (
          <EmptyState
            icon={<IconActivity size={28} />}
            title={
              search
                ? "No events match this search"
                : "No events in this time range"
            }
            description="Adjust the search query or time range to inspect persisted logs."
          />
        )}
      </Section>
    </div>
  );
}
