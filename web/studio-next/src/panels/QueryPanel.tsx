import { useCallback, useEffect, useRef, useState } from "react";
import {
  Play,
  GitBranch,
  Bookmark,
  History,
  Trash2,
  Clock,
  AlertCircle,
  PanelLeftOpen,
  PanelLeftClose,
} from "lucide-react";
import { apiGet, normalizeRows } from "@/lib/api";
import {
  cn,
  formatRelativeTime,
  storageGet,
  storageSet,
} from "@/lib/utils";
import type { QueryHistoryItem, SavedQuery } from "@/types";
import { DataTable } from "@/components/DataTable";
import { SchemaSidebar } from "@/components/SchemaSidebar";

const DEFAULT_QUERY = "MATCH aikoql:ontology LIMIT 25 RETURN *";

interface QueryPanelProps {
  tenant: string;
  workspace: string;
  onInspectKoid: (koid: string) => void;
  onNotify: (kind: "info" | "success" | "error", msg: string) => void;
}

export function QueryPanel({
  tenant,
  workspace,
  onInspectKoid,
  onNotify,
}: QueryPanelProps) {
  const draftKey = `${workspace}.draft`;
  const historyKey = `${workspace}.history`;
  const savedKey = `${workspace}.saved`;
  const [query, setQuery] = useState(() =>
    storageGet<string>(draftKey, DEFAULT_QUERY)
  );
  const [rawNames, setRawNames] = useState(false);
  const [showSchema, setShowSchema] = useState(true);
  const [running, setRunning] = useState(false);
  const [mode, setMode] = useState<"results" | "explain">("results");
  const [rows, setRows] = useState<Record<string, unknown>[]>([]);
  const [columns, setColumns] = useState<string[]>([]);
  const [explainData, setExplainData] = useState<unknown>(null);
  const [elapsedMs, setElapsedMs] = useState<number | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [sideTab, setSideTab] = useState<"history" | "saved">("history");
  const [saveName, setSaveName] = useState("");
  const [showSaveBar, setShowSaveBar] = useState(false);
  const textareaRef = useRef<HTMLTextAreaElement | null>(null);
  const reqVerRef = useRef(0);

  const [history, setHistory] = useState<QueryHistoryItem[]>(() =>
    storageGet<QueryHistoryItem[]>(historyKey, [])
  );
  const [saved, setSaved] = useState<SavedQuery[]>(() =>
    storageGet<SavedQuery[]>(savedKey, [])
  );

const AIKOQL_KEYWORDS = [
  "MATCH",
  "WHERE",
  "LIMIT",
  "RETURN",
  "EXPLAIN",
  "AS_OF",
  "HISTORICAL",
  "EPISTEMIC",
  "AND",
  "OR",
  "NOT",
  "ORDER BY",
  "GROUP BY",
  "CONTAINS",
  "EXISTS",
  "DISTINCT",
];

type CompletionItem = { label: string; kind: "kw" | "class" | "prop" | "alias"; insert: string };

  useEffect(() => {
    storageSet(draftKey, query);
  }, [draftKey, query]);

  useEffect(() => () => { reqVerRef.current++; }, []);

  const [ontoTokens, setOntoTokens] = useState<CompletionItem[]>([]);
  const [cursorPos, setCursorPos] = useState(0);

  useEffect(() => {
    let alive = true;
    const qs = tenant ? `?tenant=${encodeURIComponent(tenant)}` : "";
    apiGet<{ data?: { properties?: Record<string, unknown> } }>(`/api/v1/ontology${qs}`)
      .then((res) => {
        if (!alive) return;
        const props = res?.data?.properties ?? {};
        const items: CompletionItem[] = [];
        const seen = new Set<string>();
        const push = (label: string, kind: CompletionItem["kind"], insert = label) => {
          const key = `${kind}:${label.toLowerCase()}`;
          if (!label || seen.has(key)) return;
          seen.add(key);
          items.push({ label, kind, insert });
        };
        if (Array.isArray(props.classes)) {
          for (const c of props.classes as Record<string, unknown>[]) {
            if (typeof c?.name === "string") push(c.name, "class");
            if (Array.isArray(c?.properties)) {
              for (const p of c.properties) {
                if (typeof p === "string") push(p, "prop");
              }
            }
          }
        }
        if (Array.isArray(props.terms)) {
          for (const t of props.terms as Record<string, unknown>[]) {
            const st = String(t?.status ?? "").toLowerCase();
            if (st !== "published" && st !== "certified") continue;
            const ref = t?.refers_to as Record<string, unknown> | undefined;
            const cls = typeof ref?.class === "string" ? ref.class : "";
            if (!cls) continue;
            if (typeof t?.label === "string") push(`${t.label} → ${cls}`, "alias", cls);
            if (Array.isArray(t?.aliases)) {
              for (const a of t.aliases) {
                const text =
                  typeof a === "string"
                    ? a
                    : typeof (a as Record<string, unknown>)?.text === "string"
                      ? ((a as Record<string, unknown>).text as string)
                      : "";
                if (text) push(`${text} → ${cls}`, "alias", cls);
              }
            }
          }
        }
        setOntoTokens(items);
      })
      .catch(() => {
        if (alive) setOntoTokens([]);
      });
    return () => {
      alive = false;
    };
  }, [tenant]);

  const activePrefix = (() => {
    const before = query.slice(0, cursorPos);
    const m = before.match(/[A-Za-z0-9_:]+$/);
    return m ? m[0] : "";
  })();

  const suggestions: CompletionItem[] = (() => {
    if (!activePrefix || activePrefix.length < 1) return [];
    const low = activePrefix.toLowerCase();
    const pool: CompletionItem[] = [
      ...ontoTokens,
      ...AIKOQL_KEYWORDS.map((kw) => ({ label: kw, kind: "kw" as const, insert: kw })),
    ];
    return pool
      .filter((it) => it.label.toLowerCase().includes(low) && it.insert.toLowerCase() !== low)
      .slice(0, 8);
  })();

  const applySuggestion = (item: CompletionItem) => {
    const start = cursorPos - activePrefix.length;
    const next = query.slice(0, start) + item.insert + query.slice(cursorPos);
    const nextPos = start + item.insert.length;
    setQuery(next);
    setCursorPos(nextPos);
    requestAnimationFrame(() => {
      if (textareaRef.current) {
        textareaRef.current.focus();
        textareaRef.current.setSelectionRange(nextPos, nextPos);
      }
    });
  };

  const buildUrl = useCallback(
    (endpoint: string, q: string) => {
      const params = new URLSearchParams({ query: q });
      if (tenant) params.set("tenant", tenant);
      if (rawNames && endpoint === "/api/aikoql") params.set("mode", "raw");
      return `${endpoint}?${params.toString()}`;
    },
    [rawNames, tenant]
  );

  const executeQuery = useCallback(
    async (rawQuery: string, kind: "results" | "explain") => {
      const q = rawQuery.trim();
      if (!q) return;
      const ver = ++reqVerRef.current;
      setRunning(true);
      setError(null);
      setMode(kind);
      const t0 = performance.now();
      try {
        const endpoint = kind === "explain" ? "/api/explain" : "/api/aikoql";
        const data = await apiGet<unknown>(buildUrl(endpoint, q));
        if (reqVerRef.current !== ver) return;
        const ms = Math.round(performance.now() - t0);
        setElapsedMs(ms);

        if (kind === "explain") {
          setExplainData(data);
          onNotify("success", `Plan ready in ${ms} ms`);
        } else {
          const normalized = normalizeRows(data);
          setRows(normalized.rows);
          setColumns(normalized.columns);
          const item: QueryHistoryItem = {
            id: `${Date.now()}-${Math.random().toString(36).slice(2, 7)}`,
            query: q,
            tenant,
            elapsedMs: ms,
            rowCount: normalized.rows.length,
            ok: true,
            timestamp: Date.now(),
          };
          setHistory((prev) => {
            const next = [item, ...prev].slice(0, 50);
            storageSet(historyKey, next);
            return next;
          });
          onNotify(
            "success",
            `${normalized.rows.length} row${normalized.rows.length === 1 ? "" : "s"} in ${ms} ms`
          );
        }
      } catch (err) {
        if (reqVerRef.current !== ver) return;
        const ms = Math.round(performance.now() - t0);
        const msg = err instanceof Error ? err.message : "Query failed";
        setElapsedMs(ms);
        setError(msg);
        if (kind === "results") {
          const item: QueryHistoryItem = {
            id: `${Date.now()}-${Math.random().toString(36).slice(2, 7)}`,
            query: q,
            tenant,
            elapsedMs: ms,
            rowCount: 0,
            ok: false,
            error: msg,
            timestamp: Date.now(),
          };
          setHistory((prev) => {
            const next = [item, ...prev].slice(0, 50);
            storageSet(historyKey, next);
            return next;
          });
        }
        onNotify("error", msg);
      } finally {
        if (reqVerRef.current === ver) setRunning(false);
      }
    },
    [buildUrl, historyKey, onNotify, tenant]
  );

  const execute = useCallback(
    (kind: "results" | "explain") => executeQuery(query, kind),
    [executeQuery, query]
  );

  const insertAtCursor = useCallback((text: string) => {
    const el = textareaRef.current;
    if (!el) {
      setQuery((prev) => (prev ? `${prev} ${text}` : text));
      return;
    }
    const start = el.selectionStart ?? el.value.length;
    const end = el.selectionEnd ?? el.value.length;
    setQuery((prev) => prev.slice(0, start) + text + prev.slice(end));
    window.requestAnimationFrame(() => {
      el.focus();
      const pos = start + text.length;
      el.setSelectionRange(pos, pos);
    });
  }, []);

  const saveCurrent = () => {
    const q = query.trim();
    const name = saveName.trim() || q.slice(0, 40);
    if (!q) return;
    const entry: SavedQuery = {
      id: `${Date.now()}-${Math.random().toString(36).slice(2, 7)}`,
      name,
      query: q,
      savedAt: Date.now(),
    };
    setSaved((prev) => {
      const next = [entry, ...prev];
      storageSet(savedKey, next);
      return next;
    });
    setSaveName("");
    setShowSaveBar(false);
    setSideTab("saved");
    onNotify("success", `Saved "${name}"`);
  };

  return (
    <div
      className={cn(
        "grid h-full grid-cols-1 gap-4",
        showSchema
          ? "xl:grid-cols-[260px_1fr_270px]"
          : "xl:grid-cols-[1fr_270px]"
      )}
    >
      {showSchema && (
        <SchemaSidebar
          tenant={tenant}
          onRunQuery={(q) => {
            setQuery(q);
            void executeQuery(q, "results");
          }}
          onExplainQuery={(q) => {
            setQuery(q);
            void executeQuery(q, "explain");
          }}
          onInsertText={insertAtCursor}
          onNotify={onNotify}
        />
      )}

      <div className="flex min-w-0 flex-col gap-3">
        <div className="overflow-hidden rounded-xl border border-[var(--border)] bg-[var(--surface)]">
          <div className="flex flex-wrap items-center justify-between gap-2 border-b border-[var(--border)] px-3.5 py-2">
            <div className="flex items-center gap-2">
              <button
                type="button"
                onClick={() => setShowSchema((s) => !s)}
                title={
                  showSchema
                    ? "Hide Knowledge Base explorer"
                    : "Show Knowledge Base explorer"
                }
                className="inline-flex items-center gap-1 rounded-md border border-[var(--border)] bg-[var(--surface-elevated)] px-2 py-1 text-xs text-[var(--text)] hover:border-[var(--border-strong)] cursor-pointer"
              >
                {showSchema ? (
                  <PanelLeftClose className="h-3.5 w-3.5" />
                ) : (
                  <PanelLeftOpen className="h-3.5 w-3.5" />
                )}
                <span className="hidden sm:inline">KB</span>
              </button>
              <span className="text-xs font-semibold text-[var(--text-strong)]">
                AIKOQL Query
              </span>
              {tenant ? (
                <span className="rounded-full bg-[var(--purple-soft)] px-2 py-0.5 text-[11px] font-medium text-[var(--purple)]">
                  tenant: {tenant}
                </span>
              ) : (
                <span className="rounded-full bg-[var(--surface-elevated)] px-2 py-0.5 text-[11px] text-[var(--muted)]">
                  default tenant
                </span>
              )}
            </div>
            <div className="flex flex-wrap items-center gap-2">
              <label className="flex items-center gap-1 text-xs text-[var(--muted)]">
                <input type="checkbox" checked={rawNames} onChange={(event) => setRawNames(event.target.checked)} />
                Raw column names
              </label>
              <button
                type="button"
                onClick={() => setShowSaveBar((s) => !s)}
                className="inline-flex items-center gap-1 rounded-md border border-[var(--border)] bg-[var(--surface-elevated)] px-2.5 py-1 text-xs font-medium text-[var(--text)] hover:border-[var(--border-strong)] hover:text-[var(--text-strong)] cursor-pointer"
                title="Save named query (Ctrl+S)"
              >
                <Bookmark className="h-3.5 w-3.5" /> Save
              </button>
              <button
                type="button"
                disabled={running}
                onClick={() => execute("explain")}
                className="inline-flex items-center gap-1 rounded-md border border-[var(--border)] bg-[var(--surface-elevated)] px-2.5 py-1 text-xs font-medium text-[var(--text)] hover:border-[var(--border-strong)] hover:text-[var(--text-strong)] disabled:opacity-50 cursor-pointer"
              >
                <GitBranch className="h-3.5 w-3.5" /> Explain
              </button>
              <button
                type="button"
                disabled={running}
                onClick={() => execute("results")}
                className="inline-flex items-center gap-1 rounded-md bg-[var(--accent)] px-3 py-1 text-xs font-semibold text-[var(--on-accent)] hover:bg-[var(--accent-hover)] disabled:opacity-50 cursor-pointer"
                title="Run query (Ctrl+Enter)"
              >
                <Play className="h-3.5 w-3.5" />
                {running ? "Running..." : "Run"}
              </button>
            </div>
          </div>

          {showSaveBar && (
            <div className="flex items-center gap-2 border-b border-[var(--border)] bg-[var(--surface-elevated)] px-3.5 py-2">
              <input
                autoFocus
                value={saveName}
                onChange={(e) => setSaveName(e.target.value)}
                onKeyDown={(e) => {
                  if (e.key === "Enter") saveCurrent();
                  if (e.key === "Escape") setShowSaveBar(false);
                }}
                placeholder="Query name (e.g. Active services)"
                className="flex-1 rounded-md border border-[var(--border)] bg-[var(--bg)] px-2.5 py-1 text-xs text-[var(--text-strong)] placeholder:text-[var(--muted)] focus:border-[var(--accent)] focus:outline-none"
              />
              <button
                type="button"
                onClick={saveCurrent}
                className="rounded-md bg-[var(--accent)] px-2.5 py-1 text-xs font-semibold text-[var(--on-accent)] cursor-pointer"
              >
                Save query
              </button>
            </div>
          )}

          <div className="flex flex-wrap items-center gap-1.5 border-b border-[var(--border)] bg-[var(--surface-elevated)]/60 px-3.5 py-1.5">
            <span className="text-[10px] font-semibold uppercase tracking-wider text-[var(--muted)] mr-1">
              Templates:
            </span>
            {[
              { label: "Ontologies", q: "MATCH aikoql:ontology LIMIT 25 RETURN *" },
              { label: "Memories", q: "MATCH aikoql:memory LIMIT 25 RETURN *" },
              {
                label: "Contradictions",
                q: "MATCH aikoql:contradiction LIMIT 25 RETURN *",
              },
              {
                label: "Explain",
                q: "MATCH aikoql:ontology LIMIT 25 RETURN EXPLAIN",
              },
            ].map((tpl) => (
              <button
                key={tpl.label}
                type="button"
                onClick={() => setQuery(tpl.q)}
                className="rounded border border-[var(--border)] bg-[var(--bg)] px-2 py-0.5 font-mono text-[11px] text-[var(--text)] hover:border-[var(--accent)] hover:text-[var(--accent)] cursor-pointer"
              >
                {tpl.label}
              </button>
            ))}
          </div>

          {suggestions.length > 0 && (
            <div className="flex flex-wrap items-center gap-1 border-b border-[var(--border)] bg-[var(--surface-elevated)]/60 px-3 py-1.5 text-[11px]">
              <span className="mr-1 text-[10px] font-semibold uppercase tracking-wider text-[var(--muted)]">
                Tab:
              </span>
              {suggestions.map((s) => (
                <button
                  key={`${s.kind}:${s.label}`}
                  type="button"
                  onMouseDown={(e) => {
                    e.preventDefault();
                    applySuggestion(s);
                  }}
                  className="inline-flex items-center gap-1 rounded border border-[var(--border)] bg-[var(--bg)] px-2 py-0.5 font-mono text-[11px] text-[var(--text-strong)] hover:border-[var(--accent)] cursor-pointer"
                >
                  <span
                    className={cn(
                      "rounded px-1 text-[9px] uppercase font-sans font-semibold",
                      s.kind === "class"
                        ? "bg-emerald-500/15 text-emerald-500"
                        : s.kind === "alias"
                          ? "bg-[var(--accent)]/15 text-[var(--accent)]"
                          : s.kind === "prop"
                            ? "bg-sky-500/15 text-sky-500"
                            : "bg-[var(--surface)] text-[var(--muted)]"
                    )}
                  >
                    {s.kind}
                  </span>
                  {s.label}
                </button>
              ))}
            </div>
          )}

          <textarea
            ref={textareaRef}
            value={query}
            onChange={(e) => {
              setQuery(e.target.value);
              setCursorPos(e.target.selectionStart ?? e.target.value.length);
            }}
            onClick={(e) =>
              setCursorPos(
                (e.target as HTMLTextAreaElement).selectionStart ?? query.length
              )
            }
            onKeyUp={(e) =>
              setCursorPos(
                (e.target as HTMLTextAreaElement).selectionStart ?? query.length
              )
            }
            onKeyDown={(e) => {
              if (e.key === "Tab" && suggestions.length > 0) {
                e.preventDefault();
                applySuggestion(suggestions[0]);
              } else if ((e.ctrlKey || e.metaKey) && e.key === "Enter") {
                e.preventDefault();
                execute("results");
              } else if ((e.ctrlKey || e.metaKey) && e.key.toLowerCase() === "s") {
                e.preventDefault();
                setShowSaveBar(true);
              }
            }}
            spellCheck={false}
            rows={6}
            aria-label="AIKOQL query editor"
            placeholder="MATCH Service WHERE status == 'active' LIMIT 50"
            className="w-full resize-y bg-[var(--bg)] p-3.5 font-mono text-sm text-[var(--text-strong)] placeholder:text-[var(--muted)] focus:outline-none"
          />
          <div className="flex items-center justify-between border-t border-[var(--border)] px-3.5 py-1.5 text-[11px] text-[var(--muted)]">
            <span>
              Draft persists locally ·{" "}
              <kbd className="font-mono">Ctrl+Enter</kbd> Run ·{" "}
              <kbd className="font-mono">Ctrl+S</kbd> Save
            </span>
            {elapsedMs !== null && (
              <span className="inline-flex items-center gap-1 font-mono">
                <Clock className="h-3 w-3" /> {elapsedMs} ms
              </span>
            )}
          </div>
        </div>

        {error && (
          <div
            role="alert"
            className="flex items-start gap-2 rounded-lg border border-[var(--red)]/40 bg-[var(--red-soft)] px-3.5 py-2.5 text-xs text-[var(--red)]"
          >
            <AlertCircle className="mt-0.5 h-4 w-4 shrink-0" />
            <span className="font-mono break-all">{error}</span>
          </div>
        )}

        {mode === "explain" && explainData !== null ? (
          <div className="overflow-hidden rounded-xl border border-[var(--border)] bg-[var(--surface)]">
            <div className="flex items-center justify-between border-b border-[var(--border)] px-3.5 py-2">
              <span className="text-xs font-semibold text-[var(--text-strong)]">
                Execution Plan
              </span>
              <button
                type="button"
                onClick={() => setMode("results")}
                className="text-xs text-[var(--accent)] hover:underline cursor-pointer"
              >
                Back to results
              </button>
            </div>
            <pre className="max-h-[460px] overflow-auto bg-[var(--bg)] p-3.5 font-mono text-xs text-[var(--text)]">
              {JSON.stringify(explainData, null, 2)}
            </pre>
          </div>
        ) : (
          <DataTable
            rows={rows}
            columns={columns}
            exportName="aikoql-query-results"
            emptyMessage="Run a query to inspect results here."
            onInspectKoid={onInspectKoid}
            onNotify={onNotify}
          />
        )}
      </div>

      <aside className="flex flex-col overflow-hidden rounded-xl border border-[var(--border)] bg-[var(--surface)]">
        <div className="flex border-b border-[var(--border)]">
          <button
            type="button"
            onClick={() => setSideTab("history")}
            className={cn(
              "flex flex-1 items-center justify-center gap-1.5 py-2.5 text-xs font-medium cursor-pointer",
              sideTab === "history"
                ? "border-b-2 border-[var(--accent)] text-[var(--text-strong)]"
                : "text-[var(--muted)] hover:text-[var(--text)]"
            )}
          >
            <History className="h-3.5 w-3.5" /> History ({history.length})
          </button>
          <button
            type="button"
            onClick={() => setSideTab("saved")}
            className={cn(
              "flex flex-1 items-center justify-center gap-1.5 py-2.5 text-xs font-medium cursor-pointer",
              sideTab === "saved"
                ? "border-b-2 border-[var(--accent)] text-[var(--text-strong)]"
                : "text-[var(--muted)] hover:text-[var(--text)]"
            )}
          >
            <Bookmark className="h-3.5 w-3.5" /> Saved ({saved.length})
          </button>
        </div>

        <div className="flex-1 overflow-y-auto p-2 space-y-1.5 max-h-[600px]">
          {sideTab === "history" ? (
            history.length === 0 ? (
              <p className="px-2 py-6 text-center text-xs text-[var(--muted)]">
                Executed queries appear here (up to 50).
              </p>
            ) : (
              history.map((item) => (
                <button
                  key={item.id}
                  type="button"
                  onClick={() => setQuery(item.query)}
                  className="w-full rounded-lg border border-[var(--border)] bg-[var(--bg)] p-2.5 text-left hover:border-[var(--accent)] cursor-pointer"
                >
                  <div className="line-clamp-2 font-mono text-xs text-[var(--text-strong)]">
                    {item.query}
                  </div>
                  <div className="mt-1.5 flex items-center justify-between text-[11px] text-[var(--muted)]">
                    <span
                      className={
                        item.ok ? "text-[var(--green)]" : "text-[var(--red)]"
                      }
                    >
                      {item.ok ? `${item.rowCount} rows` : "error"}
                    </span>
                    <span>
                      {item.elapsedMs}ms · {formatRelativeTime(item.timestamp)}
                    </span>
                  </div>
                </button>
              ))
            )
          ) : saved.length === 0 ? (
            <p className="px-2 py-6 text-center text-xs text-[var(--muted)]">
              No saved queries yet. Press <kbd className="font-mono">Ctrl+S</kbd>{" "}
              to save one.
            </p>
          ) : (
            saved.map((item) => (
              <div
                key={item.id}
                className="group flex items-start gap-2 rounded-lg border border-[var(--border)] bg-[var(--bg)] p-2.5 hover:border-[var(--accent)]"
              >
                <button
                  type="button"
                  onClick={() => setQuery(item.query)}
                  className="min-w-0 flex-1 text-left cursor-pointer"
                >
                  <div className="truncate text-xs font-semibold text-[var(--text-strong)]">
                    {item.name}
                  </div>
                  <div className="mt-0.5 line-clamp-2 font-mono text-[11px] text-[var(--muted)]">
                    {item.query}
                  </div>
                </button>
                <button
                  type="button"
                  aria-label={`Delete saved query ${item.name}`}
                  onClick={() => {
                    setSaved((prev) => {
                      const next = prev.filter((s) => s.id !== item.id);
                      storageSet(savedKey, next);
                      return next;
                    });
                  }}
                  className="text-[var(--muted)] hover:text-[var(--red)] cursor-pointer"
                >
                  <Trash2 className="h-3.5 w-3.5" />
                </button>
              </div>
            ))
          )}
        </div>
      </aside>
    </div>
  );
}
