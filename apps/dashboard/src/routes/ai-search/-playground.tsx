import {
  IconChevronDown,
  IconChevronRight,
  IconFilter,
  IconSearch,
  IconSend,
  IconTrash,
} from "@tabler/icons-react";
import { useMutation } from "@tanstack/react-query";
import { useRef, useState } from "react";
import { Badge } from "../../components/ui/badge";
import { Button } from "../../components/ui/button";
import { Card, CardContent } from "../../components/ui/card";
import { Dialog } from "../../components/ui/dialog";
import { Input, Textarea } from "../../components/ui/input";
import { Tabs } from "../../components/ui/tabs";
import { useAuth } from "../../lib/operator-auth";
import { useMutationFeedback } from "../../lib/toast-store";

interface PlaygroundChunk {
  id: string;
  text: string;
  score?: number;
  item?: { key?: string; timestamp?: number };
  scoring_details?: {
    vector_score?: number;
    keyword_score?: number;
    reranking_score?: number;
  };
}

interface ChatMessage {
  id: string;
  role: "user" | "assistant";
  content: string;
  chunks?: PlaygroundChunk[];
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

function parseStreamChunks(raw: unknown): PlaygroundChunk[] {
  if (!Array.isArray(raw)) return [];
  return raw.filter(isRecord).map((entry, idx) => ({
    id: typeof entry.id === "string" ? entry.id : `chunk-${idx}`,
    text: typeof entry.text === "string" ? entry.text : "",
    ...(typeof entry.score === "number" ? { score: entry.score } : {}),
    ...(isRecord(entry.item)
      ? {
          item: {
            ...(typeof entry.item.key === "string"
              ? { key: entry.item.key }
              : {}),
            ...(typeof entry.item.timestamp === "number"
              ? { timestamp: entry.item.timestamp }
              : {}),
          },
        }
      : {}),
    ...(isRecord(entry.scoring_details)
      ? {
          scoring_details: {
            ...(typeof entry.scoring_details.vector_score === "number"
              ? { vector_score: entry.scoring_details.vector_score }
              : {}),
            ...(typeof entry.scoring_details.keyword_score === "number"
              ? { keyword_score: entry.scoring_details.keyword_score }
              : {}),
            ...(typeof entry.scoring_details.reranking_score === "number"
              ? { reranking_score: entry.scoring_details.reranking_score }
              : {}),
          },
        }
      : {}),
  }));
}

async function readChatStream(
  response: Response,
  onChunks: (chunks: PlaygroundChunk[]) => void,
  onDelta: (delta: string) => void,
): Promise<void> {
  if (!response.body) throw new Error("Chat response has no stream.");
  const reader = response.body.getReader();
  const decoder = new TextDecoder();
  let buffer = "";
  let done = false;
  try {
    while (true) {
      const next = await reader.read();
      buffer += decoder.decode(next.value, { stream: !next.done });
      buffer = buffer.replaceAll("\r\n", "\n");
      while (true) {
        const end = buffer.indexOf("\n\n");
        if (end === -1) break;
        const frame = buffer.slice(0, end);
        buffer = buffer.slice(end + 2);
        const lines = frame.split("\n");
        const kind = lines.find((line) => line.startsWith("event: "))?.slice(7);
        const data = lines
          .filter((line) => line.startsWith("data: "))
          .map((line) => line.slice(6))
          .join("\n");
        if (data === "[DONE]") {
          done = true;
          break;
        }
        if (!data) continue;
        const parsed: unknown = JSON.parse(data);
        if (kind === "chunks") {
          onChunks(parseStreamChunks(parsed));
        } else if (isRecord(parsed) && Array.isArray(parsed.choices)) {
          const first = parsed.choices[0];
          if (
            isRecord(first) &&
            isRecord(first.delta) &&
            typeof first.delta.content === "string"
          ) {
            onDelta(first.delta.content);
          }
        }
      }
      if (next.done || done) break;
    }
  } finally {
    await reader.cancel().catch(() => undefined);
  }
}

function ChunkCard({ chunk }: { chunk: PlaygroundChunk }) {
  const [expanded, setExpanded] = useState(false);
  return (
    <Card>
      <CardContent className="grid gap-2 p-4">
        <div className="flex flex-wrap items-center justify-between gap-2">
          <span className="text-fg font-mono text-xs font-medium">
            {chunk.item?.key ?? chunk.id}
          </span>
          {chunk.score !== undefined ? (
            <Button
              variant="outline"
              size="sm"
              onClick={() => setExpanded((open) => !open)}
            >
              Score {chunk.score.toFixed(3)}
            </Button>
          ) : null}
        </div>
        <p className="text-fg text-sm">{chunk.text}</p>
        {expanded && chunk.scoring_details ? (
          <div className="bg-subtle/60 text-fg-muted flex flex-wrap gap-3 rounded-lg px-3 py-2 text-xs">
            {chunk.scoring_details.vector_score !== undefined ? (
              <span>
                Vector score: {chunk.scoring_details.vector_score.toFixed(3)}
              </span>
            ) : null}
            {chunk.scoring_details.keyword_score !== undefined ? (
              <span>
                Keyword score: {chunk.scoring_details.keyword_score.toFixed(3)}
              </span>
            ) : null}
            {chunk.scoring_details.reranking_score !== undefined ? (
              <span>
                Reranking score:{" "}
                {chunk.scoring_details.reranking_score.toFixed(3)}
              </span>
            ) : null}
          </div>
        ) : null}
      </CardContent>
    </Card>
  );
}

export function AiSearchPlayground({
  namespaceName,
  instanceId,
  namespaceInstanceIds = [],
  defaultMaxResults,
  defaultScoreThreshold,
  customMetadataFields,
}: {
  namespaceName: string;
  instanceId?: string;
  namespaceInstanceIds?: readonly string[];
  defaultMaxResults: number;
  defaultScoreThreshold: number;
  customMetadataFields: readonly string[];
}) {
  const { client, instanceId: accountId } = useAuth();
  const feedback = useMutationFeedback();
  const abortRef = useRef<AbortController | null>(null);

  const [mode, setMode] = useState<"search" | "chat">("search");
  const [maxResults, setMaxResults] = useState(defaultMaxResults);
  const [matchThreshold, setMatchThreshold] = useState(defaultScoreThreshold);
  const [filtersOpen, setFiltersOpen] = useState(false);
  const [filterField, setFilterField] = useState(
    customMetadataFields[0] ?? "folder",
  );
  const [filterValue, setFilterValue] = useState("");
  const [appliedFilter, setAppliedFilter] = useState<{
    field: string;
    value: string;
  } | null>(null);

  const [searchInput, setSearchInput] = useState("");
  const [searchChunks, setSearchChunks] = useState<PlaygroundChunk[] | null>(
    null,
  );

  const [chatInput, setChatInput] = useState("");
  const [messages, setMessages] = useState<ChatMessage[]>([]);
  const [streaming, setStreaming] = useState(false);
  const [openSources, setOpenSources] = useState<Record<string, boolean>>({});

  function buildSearchOptions() {
    return {
      retrieval: {
        match_threshold: matchThreshold,
        max_num_results: maxResults,
        ...(appliedFilter
          ? {
              filters: {
                type: "eq" as const,
                key: appliedFilter.field,
                value: appliedFilter.value,
              },
            }
          : {}),
      },
    };
  }

  const runSearch = useMutation({
    mutationFn: async (query: string) => {
      const options = buildSearchOptions();
      if (instanceId) {
        return client!.aiSearch.namespaces.instances.search(instanceId, {
          account_id: accountId!,
          namespace: namespaceName,
          messages: [{ role: "user" as const, content: query }],
          ai_search_options: options,
        });
      }
      return client!.aiSearch.namespaces.search(namespaceName, {
        account_id: accountId!,
        messages: [{ role: "user" as const, content: query }],
        ai_search_options: {
          ...options,
          instance_ids: [...namespaceInstanceIds],
        },
      });
    },
    onSuccess: (result) => {
      setSearchChunks(parseStreamChunks(result.chunks));
    },
    onError: (error) => feedback.failure(error, "Search failed."),
  });

  async function sendChat() {
    const prompt = chatInput.trim();
    if (!prompt || streaming || !client || !accountId) return;
    const userMessage: ChatMessage = {
      id: crypto.randomUUID(),
      role: "user",
      content: prompt,
    };
    const assistantId = crypto.randomUUID();
    const nextHistory = [...messages, userMessage];
    setChatInput("");
    setMessages([
      ...nextHistory,
      { id: assistantId, role: "assistant", content: "", chunks: [] },
    ]);
    setStreaming(true);

    const controller = new AbortController();
    abortRef.current = controller;
    try {
      const options = buildSearchOptions();
      const chatMessages = nextHistory.map((msg) => ({
        role: msg.role,
        content: msg.content,
      }));
      const response = instanceId
        ? await client.aiSearch.namespaces.instances
            .chatCompletions(
              instanceId,
              {
                account_id: accountId,
                namespace: namespaceName,
                stream: true,
                messages: chatMessages,
                ai_search_options: options,
              },
              { signal: controller.signal },
            )
            .asResponse()
        : await client.aiSearch.namespaces
            .chatCompletions(
              namespaceName,
              {
                account_id: accountId,
                stream: true,
                messages: chatMessages,
                ai_search_options: {
                  ...options,
                  instance_ids: [...namespaceInstanceIds],
                },
              },
              { signal: controller.signal },
            )
            .asResponse();

      await readChatStream(
        response,
        (chunks) => {
          setMessages((current) =>
            current.map((msg) =>
              msg.id === assistantId ? { ...msg, chunks } : msg,
            ),
          );
        },
        (delta) => {
          setMessages((current) =>
            current.map((msg) =>
              msg.id === assistantId
                ? { ...msg, content: msg.content + delta }
                : msg,
            ),
          );
        },
      );
    } catch (error) {
      if (!(error instanceof DOMException && error.name === "AbortError")) {
        feedback.failure(error, "Chat request failed.");
      }
    } finally {
      abortRef.current = null;
      setStreaming(false);
    }
  }

  return (
    <div className="grid gap-5">
      <div className="flex flex-wrap items-center justify-between gap-3">
        <Tabs
          value={mode}
          onValueChange={(next) => setMode(next === "chat" ? "chat" : "search")}
          items={[
            { value: "search", label: "Search" },
            { value: "chat", label: "Chat" },
          ]}
          className="w-auto"
        />

        <div className="text-fg-muted flex flex-wrap items-center gap-2 text-xs">
          <Badge tone="neutral">
            Top {maxResults} · Score ≥ {matchThreshold}
          </Badge>
          {appliedFilter ? (
            <Badge tone="info">
              {appliedFilter.field} = {appliedFilter.value}
            </Badge>
          ) : null}
          <Button
            variant="secondary"
            size="sm"
            onClick={() => setFiltersOpen(true)}
          >
            <IconFilter size={14} />
            Edit
          </Button>
        </div>
      </div>

      {mode === "search" ? (
        <div className="grid gap-4">
          <form
            className="flex flex-wrap items-end gap-2"
            onSubmit={(event) => {
              event.preventDefault();
              if (searchInput.trim() && !runSearch.isPending) {
                runSearch.mutate(searchInput.trim());
              }
            }}
          >
            <div className="min-w-60 flex-1">
              <Input
                aria-label="Search your documents"
                placeholder="Search your documents"
                value={searchInput}
                onChange={(event) => setSearchInput(event.target.value)}
              />
            </div>
            <Button
              type="submit"
              variant="primary"
              disabled={!searchInput.trim() || runSearch.isPending}
              loading={runSearch.isPending}
            >
              <IconSearch size={15} />
              Search
            </Button>
          </form>

          {searchChunks !== null ? (
            searchChunks.length === 0 ? (
              <Card>
                <CardContent className="text-fg-muted py-10 text-center text-sm">
                  No matching chunks returned.
                </CardContent>
              </Card>
            ) : (
              <div className="grid gap-3">
                {searchChunks.map((chunk) => (
                  <ChunkCard key={chunk.id} chunk={chunk} />
                ))}
              </div>
            )
          ) : null}
        </div>
      ) : (
        <div className="grid gap-4">
          <div className="flex justify-end">
            <Button
              variant="secondary"
              size="sm"
              disabled={messages.length === 0}
              onClick={() => {
                abortRef.current?.abort();
                setMessages([]);
                setOpenSources({});
              }}
            >
              <IconTrash size={14} />
              Clear conversation
            </Button>
          </div>

          {messages.length === 0 ? (
            <Card>
              <CardContent className="py-12 text-center">
                <h3 className="text-fg text-base font-semibold">
                  Ask your documents
                </h3>
                <p className="text-fg-muted mt-1 text-sm">
                  Send a question to retrieve relevant chunks and stream an
                  answer.
                </p>
              </CardContent>
            </Card>
          ) : (
            <div className="grid gap-3">
              {messages.map((message) => {
                const sources = message.chunks ?? [];
                const sourcesVisible = Boolean(openSources[message.id]);
                return (
                  <Card key={message.id}>
                    <CardContent className="grid gap-3 p-4">
                      <div className="flex items-center justify-between gap-2">
                        <Badge
                          tone={message.role === "user" ? "neutral" : "accent"}
                        >
                          {message.role === "user" ? "You" : "Assistant"}
                        </Badge>
                        {sources.length > 0 ? (
                          <Button
                            variant="outline"
                            size="sm"
                            onClick={() =>
                              setOpenSources((current) => ({
                                ...current,
                                [message.id]: !current[message.id],
                              }))
                            }
                          >
                            {sourcesVisible ? (
                              <IconChevronDown size={14} />
                            ) : (
                              <IconChevronRight size={14} />
                            )}
                            Sources ({sources.length})
                          </Button>
                        ) : null}
                      </div>
                      <p className="text-fg text-sm whitespace-pre-wrap">
                        {message.content || (streaming ? "…" : "")}
                      </p>
                      {sourcesVisible && sources.length > 0 ? (
                        <div className="border-line grid gap-2 border-t pt-3">
                          {sources.map((chunk) => (
                            <ChunkCard key={chunk.id} chunk={chunk} />
                          ))}
                        </div>
                      ) : null}
                    </CardContent>
                  </Card>
                );
              })}
            </div>
          )}

          <form
            className="flex flex-wrap items-end gap-2"
            onSubmit={(event) => {
              event.preventDefault();
              void sendChat();
            }}
          >
            <div className="min-w-60 flex-1">
              <Textarea
                aria-label="Enter your message"
                placeholder="Enter your message"
                rows={2}
                value={chatInput}
                onChange={(event) => setChatInput(event.target.value)}
              />
            </div>
            <Button
              type="submit"
              variant="primary"
              disabled={!chatInput.trim() || streaming}
              loading={streaming}
            >
              <IconSend size={15} />
              Send message
            </Button>
          </form>
        </div>
      )}

      <Dialog
        open={filtersOpen}
        onOpenChange={setFiltersOpen}
        title="Metadata filters"
        description="Configure retrieval thresholds and optional metadata equality filtering."
        size="sm"
        footer={
          <>
            <Button variant="secondary" onClick={() => setFiltersOpen(false)}>
              Cancel
            </Button>
            <Button
              variant="primary"
              onClick={() => {
                if (filterField.trim() && filterValue.trim()) {
                  setAppliedFilter({
                    field: filterField.trim(),
                    value: filterValue.trim(),
                  });
                } else {
                  setAppliedFilter(null);
                }
                setFiltersOpen(false);
              }}
            >
              Apply
            </Button>
          </>
        }
      >
        <div className="grid gap-3">
          <Input
            label="Maximum results"
            type="number"
            min={1}
            max={50}
            value={String(maxResults)}
            onChange={(event) =>
              setMaxResults(Math.max(1, Number(event.target.value) || 10))
            }
          />
          <Input
            label="Match threshold"
            type="number"
            min={0}
            max={1}
            step={0.05}
            value={String(matchThreshold)}
            onChange={(event) =>
              setMatchThreshold(Number(event.target.value) || 0)
            }
          />
          <Input
            label="Metadata field"
            value={filterField}
            onChange={(event) => setFilterField(event.target.value)}
          />
          <Input
            label="Metadata value"
            placeholder="Leave empty for no filter"
            value={filterValue}
            onChange={(event) => setFilterValue(event.target.value)}
          />
        </div>
      </Dialog>
    </div>
  );
}
