import { useCallback, useEffect, useMemo, useState } from "react";
import * as Dialog from "@radix-ui/react-dialog";
import {
  RefreshCw,
  Plug,
  Search,
  Database,
  Layers,
  Copy,
  CheckCircle2,
  Clock,
  X,
  ChevronRight,
  Table2,
  FileBarChart,
} from "lucide-react";
import { apiGet, apiPost } from "@/lib/api";
import type { P2ConnectorInfo, SourceSummary } from "@/types";
import { DataTable } from "@/components/DataTable";

interface SourcesPanelProps {
  tenant: string;
  onNotify: (kind: "info" | "success" | "error", msg: string) => void;
}

interface RealP2Connector {
  kind: string;
  protocol?: string;
  live_driver_bundled?: boolean;
  required_env?: string[];
  supports_incremental_watermark?: boolean;
  [key: string]: unknown;
}

function tomlSnippet(conn: RealP2Connector, tenant: string): string {
  const envHint = conn.required_env?.[0]?.split(/\s+/)[0] || `${conn.kind.toUpperCase()}_URL`;
  return `[[sources]]
name = "src_${conn.kind}"
kind = "${conn.kind}"
url_env = "${envHint}"
tenant = "${tenant || "default"}"
sample_limit = 100
max_containers = 500
timeout_secs = 15`;
}

export function SourcesPanel({ tenant, onNotify }: SourcesPanelProps) {
  const [sources, setSources] = useState<SourceSummary[]>([]);
  const [p2Catalog, setP2Catalog] = useState<RealP2Connector[]>([]);
  const [loading, setLoading] = useState(false);
  const [search, setSearch] = useState("");
  const [busyAction, setBusyAction] = useState<string | null>(null);
  const [detailOutput, setDetailOutput] = useState<{
    source: string;
    title: string;
    data: unknown;
  } | null>(null);
  const [selectedConnector, setSelectedConnector] =
    useState<RealP2Connector | null>(null);
  const [selectedSource, setSelectedSource] = useState<SourceSummary | null>(
    null
  );

  const load = useCallback(async () => {
    setLoading(true);
    try {
      const qs = tenant ? `?tenant=${encodeURIComponent(tenant)}` : "";
      const [srcRes, p2Res] = await Promise.allSettled([
        apiGet<{ data?: SourceSummary[] }>(`/api/v1/sources${qs}`),
        apiGet<{ data?: P2ConnectorInfo[] | { connectors?: RealP2Connector[] } }>(
          "/api/v1/sources/p2-connectors"
        ),
      ]);

      if (srcRes.status === "fulfilled") {
        const list = srcRes.value?.data;
        setSources(Array.isArray(list) ? list : []);
      } else {
        setSources([]);
      }

      if (p2Res.status === "fulfilled") {
        const d = p2Res.value?.data;
        if (Array.isArray(d)) {
          setP2Catalog(d as RealP2Connector[]);
        } else if (d && Array.isArray(d.connectors)) {
          setP2Catalog(d.connectors);
        } else {
          setP2Catalog([]);
        }
      } else {
        setP2Catalog([]);
      }
    } finally {
      setLoading(false);
    }
  }, [tenant]);

  useEffect(() => {
    load();
  }, [load]);

  const runSourceAction = async (
    name: string,
    action: "discover" | "schema-tables" | "profiles",
    mode?: "schema" | "sample" | "profile"
  ) => {
    const key = `${name}:${action}:${mode ?? ""}`;
    setBusyAction(key);
    try {
      const body: Record<string, unknown> = { source: name };
      if (tenant) body.tenant = tenant;
      if (mode) body.mode = mode;
      const endpoint =
        action === "discover"
          ? "/api/v1/sources/discover"
          : action === "schema-tables"
            ? "/api/v1/sources/schema-tables"
            : "/api/v1/sources/profiles";
      const res = await apiPost<{ data?: unknown }>(endpoint, body);
      setDetailOutput({
        source: name,
        title:
          action === "discover"
            ? `Discover (${mode ?? "schema"})`
            : action === "schema-tables"
              ? "Schema Tables"
              : "Column Profiles",
        data: res.data ?? res,
      });
      onNotify("success", `${action} completed for ${name}`);
    } catch (err) {
      onNotify(
        "error",
        err instanceof Error ? err.message : `${action} failed for ${name}`
      );
    } finally {
      setBusyAction(null);
    }
  };

  const copyText = async (text: string, label: string) => {
    try {
      await navigator.clipboard.writeText(text);
      onNotify("success", `Copied ${label}`);
    } catch {
      onNotify("error", "Clipboard access denied");
    }
  };

  const filteredP2 = useMemo(() => {
    const q = search.trim().toLowerCase();
    if (!q) return p2Catalog;
    return p2Catalog.filter((c) => JSON.stringify(c).toLowerCase().includes(q));
  }, [p2Catalog, search]);

  return (
    <div className="space-y-6">
      <div className="flex flex-wrap items-center justify-between gap-3">
        <div>
          <h2 className="text-base font-semibold text-[var(--text-strong)]">
            Sources &amp; Connectors
          </h2>
          <p className="text-xs text-[var(--muted)]">
            Click any configured source to discover/inspect tables, or click any
            P2 connector card for driver status and a ready-to-paste config
            snippet.
          </p>
        </div>
        <button
          type="button"
          onClick={load}
          disabled={loading}
          className="inline-flex items-center gap-1.5 rounded-md border border-[var(--border)] bg-[var(--surface-elevated)] px-3 py-1.5 text-xs font-medium text-[var(--text)] hover:border-[var(--border-strong)] hover:text-[var(--text-strong)] cursor-pointer"
        >
          <RefreshCw className={`h-3.5 w-3.5 ${loading ? "animate-spin" : ""}`} />
          Refresh
        </button>
      </div>

      {/* Configured Sources */}
      <section className="space-y-3">
        <div className="flex items-center gap-2 text-sm font-semibold text-[var(--text-strong)]">
          <Database className="h-4 w-4 text-[var(--accent)]" />
          Configured Sources ({sources.length})
        </div>

        {sources.length === 0 ? (
          <div className="rounded-xl border border-dashed border-[var(--border-strong)] bg-[var(--surface)] p-6 text-sm text-[var(--muted)]">
            No data sources configured
            {tenant ? ` for tenant "${tenant}"` : ""}. Add a{" "}
            <code className="rounded bg-[var(--bg)] px-1.5 py-0.5 text-xs text-[var(--accent)]">
              [[sources]]
            </code>{" "}
            block to <code className="font-mono text-xs">aikoql.toml</code> or
            click a P2 connector below to copy its template.
          </div>
        ) : (
          <div className="space-y-3">
            <div className="grid grid-cols-1 gap-3 md:grid-cols-2 xl:grid-cols-3">
              {sources.map((src) => (
                <div
                  key={src.name}
                  className="flex flex-col justify-between gap-3 rounded-xl border border-[var(--border)] bg-[var(--surface)] p-4 transition-colors hover:border-[var(--accent)]/60"
                >
                  <button
                    type="button"
                    onClick={() => setSelectedSource(src)}
                    className="text-left cursor-pointer group"
                  >
                    <div className="flex items-center justify-between gap-2">
                      <span className="font-semibold text-[var(--text-strong)] group-hover:text-[var(--accent)]">
                        {src.name}
                      </span>
                      <div className="flex items-center gap-1.5">
                        {src.kind && (
                          <span className="rounded-full bg-[var(--accent-soft)] px-2 py-0.5 text-[11px] font-medium text-[var(--accent)]">
                            {src.kind}
                          </span>
                        )}
                        <ChevronRight className="h-3.5 w-3.5 text-[var(--muted)] group-hover:text-[var(--accent)]" />
                      </div>
                    </div>
                    <div className="mt-2 flex flex-wrap gap-x-3 gap-y-1 text-[11px] text-[var(--muted)] font-mono">
                      <span>limit: {String(src.sample_limit ?? "—")}</span>
                      <span>timeout: {String(src.timeout_secs ?? "—")}s</span>
                      <span>max rows: {String(src.import_max_rows ?? "—")}</span>
                    </div>
                  </button>

                  <div className="flex flex-wrap items-center gap-1.5 border-t border-[var(--border)] pt-2.5">
                    <button
                      type="button"
                      disabled={busyAction !== null}
                      onClick={() => runSourceAction(src.name, "discover", "schema")}
                      className="rounded-md bg-[var(--surface-elevated)] px-2 py-1 text-[11px] font-medium text-[var(--accent)] hover:bg-[var(--accent-soft)] cursor-pointer disabled:opacity-50"
                    >
                      {busyAction === `${src.name}:discover:schema`
                        ? "Running..."
                        : "Discover"}
                    </button>
                    <button
                      type="button"
                      disabled={busyAction !== null}
                      onClick={() => runSourceAction(src.name, "schema-tables")}
                      className="inline-flex items-center gap-1 rounded-md bg-[var(--surface-elevated)] px-2 py-1 text-[11px] font-medium text-[var(--text)] hover:text-[var(--text-strong)] cursor-pointer disabled:opacity-50"
                    >
                      <Table2 className="h-3 w-3" /> Tables
                    </button>
                    <button
                      type="button"
                      disabled={busyAction !== null}
                      onClick={() => runSourceAction(src.name, "profiles")}
                      className="inline-flex items-center gap-1 rounded-md bg-[var(--surface-elevated)] px-2 py-1 text-[11px] font-medium text-[var(--text)] hover:text-[var(--text-strong)] cursor-pointer disabled:opacity-50"
                    >
                      <FileBarChart className="h-3 w-3" /> Profiles
                    </button>
                  </div>
                </div>
              ))}
            </div>
            <DataTable
              rows={sources}
              exportName="aikoql-sources"
              onNotify={onNotify}
              maxHeightClass="max-h-[260px]"
            />
          </div>
        )}

        {detailOutput && (
          <div className="overflow-hidden rounded-xl border border-[var(--border-strong)] bg-[var(--surface)]">
            <div className="flex items-center justify-between border-b border-[var(--border)] px-3.5 py-2">
              <span className="text-xs font-semibold text-[var(--text-strong)]">
                {detailOutput.source} — {detailOutput.title}
              </span>
              <div className="flex items-center gap-2">
                <button
                  type="button"
                  onClick={() =>
                    copyText(JSON.stringify(detailOutput.data, null, 2), "JSON")
                  }
                  className="text-xs text-[var(--accent)] hover:underline cursor-pointer"
                >
                  Copy JSON
                </button>
                <button
                  type="button"
                  onClick={() => setDetailOutput(null)}
                  className="text-xs text-[var(--muted)] hover:text-[var(--text-strong)] cursor-pointer"
                >
                  Close
                </button>
              </div>
            </div>
            <pre className="max-h-72 overflow-auto bg-[var(--bg)] p-3.5 font-mono text-xs text-[var(--text)]">
              {JSON.stringify(detailOutput.data, null, 2)}
            </pre>
          </div>
        )}
      </section>

      {/* P2 Connector Catalog */}
      <section className="space-y-3">
        <div className="flex flex-wrap items-center justify-between gap-2">
          <div className="flex items-center gap-2 text-sm font-semibold text-[var(--text-strong)]">
            <Plug className="h-4 w-4 text-[var(--purple)]" />
            P2 Connector Catalog ({p2Catalog.length})
          </div>
          <div className="relative w-full max-w-xs">
            <Search className="pointer-events-none absolute left-2.5 top-1/2 h-3.5 w-3.5 -translate-y-1/2 text-[var(--muted)]" />
            <input
              type="search"
              value={search}
              onChange={(e) => setSearch(e.target.value)}
              placeholder="Search connectors..."
              className="w-full rounded-md border border-[var(--border)] bg-[var(--bg)] py-1.5 pl-8 pr-3 text-xs text-[var(--text-strong)] placeholder:text-[var(--muted)] focus:border-[var(--accent)] focus:outline-none"
            />
          </div>
        </div>

        {filteredP2.length === 0 ? (
          <div className="rounded-xl border border-[var(--border)] bg-[var(--surface)] p-5 text-xs text-[var(--muted)]">
            {p2Catalog.length === 0
              ? "P2 connector catalog endpoint returned no entries."
              : "No connectors match your search."}
          </div>
        ) : (
          <div className="grid grid-cols-1 gap-3 md:grid-cols-2 xl:grid-cols-4">
            {filteredP2.map((conn) => {
              const bundled = Boolean(conn.live_driver_bundled);
              return (
                <button
                  key={conn.kind}
                  type="button"
                  onClick={() => setSelectedConnector(conn)}
                  className="group flex flex-col justify-between rounded-xl border border-[var(--border)] bg-[var(--surface)] p-4 text-left transition-all hover:border-[var(--purple)] hover:bg-[var(--surface-elevated)] cursor-pointer"
                >
                  <div>
                    <div className="flex items-start justify-between gap-2">
                      <div className="flex items-center gap-2 min-w-0">
                        <Layers className="h-4 w-4 text-[var(--purple)] shrink-0" />
                        <span className="truncate font-mono text-sm font-semibold text-[var(--text-strong)] group-hover:text-[var(--purple)]">
                          {conn.kind}
                        </span>
                      </div>
                      <span
                        className={
                          bundled
                            ? "inline-flex items-center gap-1 rounded-full bg-[var(--green-soft)] px-2 py-0.5 text-[10px] font-medium text-[var(--green)] shrink-0"
                            : "inline-flex items-center gap-1 rounded-full bg-[var(--amber-soft)] px-2 py-0.5 text-[10px] font-medium text-[var(--amber)] shrink-0"
                        }
                      >
                        {bundled ? "Bundled" : "Contract"}
                      </span>
                    </div>
                    {conn.protocol && (
                      <p className="mt-2 line-clamp-2 text-xs text-[var(--muted)]">
                        {conn.protocol}
                      </p>
                    )}
                  </div>
                  <div className="mt-3 flex items-center justify-between border-t border-[var(--border)] pt-2 text-[11px]">
                    <span className="text-[var(--muted)]">
                      {conn.supports_incremental_watermark
                        ? "Incremental watermark"
                        : "Full sync"}
                    </span>
                    <span className="font-medium text-[var(--purple)] group-hover:underline">
                      Details →
                    </span>
                  </div>
                </button>
              );
            })}
          </div>
        )}
      </section>

      {/* P2 Connector Detail Modal */}
      <Dialog.Root
        open={selectedConnector !== null}
        onOpenChange={(open) => {
          if (!open) setSelectedConnector(null);
        }}
      >
        <Dialog.Portal>
          <Dialog.Overlay className="fixed inset-0 z-50 bg-black/55 backdrop-blur-[2px]" />
          <Dialog.Content
            aria-describedby={undefined}
            className="fixed left-1/2 top-1/2 z-50 w-[min(560px,92vw)] -translate-x-1/2 -translate-y-1/2 overflow-hidden rounded-xl border border-[var(--border-strong)] bg-[var(--surface)] shadow-2xl"
          >
            {selectedConnector && (
              <>
                <div className="flex items-start justify-between gap-3 border-b border-[var(--border)] px-5 py-4">
                  <div>
                    <Dialog.Title className="flex items-center gap-2 font-mono text-base font-semibold text-[var(--text-strong)]">
                      <Layers className="h-4 w-4 text-[var(--purple)]" />
                      {selectedConnector.kind}
                    </Dialog.Title>
                    {selectedConnector.protocol && (
                      <p className="mt-1 text-xs text-[var(--muted)]">
                        {selectedConnector.protocol}
                      </p>
                    )}
                  </div>
                  <button
                    type="button"
                    aria-label="Close modal"
                    onClick={() => setSelectedConnector(null)}
                    className="rounded p-1 text-[var(--muted)] hover:bg-[var(--surface-elevated)] hover:text-[var(--text-strong)] cursor-pointer"
                  >
                    <X className="h-4 w-4" />
                  </button>
                </div>

                <div className="space-y-4 p-5 text-xs">
                  <div className="grid grid-cols-2 gap-3">
                    <div className="rounded-lg border border-[var(--border)] bg-[var(--bg)] p-3">
                      <div className="text-[10px] uppercase tracking-wider text-[var(--muted)]">
                        Driver Status
                      </div>
                      <div className="mt-1 flex items-center gap-1.5 font-semibold">
                        {selectedConnector.live_driver_bundled ? (
                          <>
                            <CheckCircle2 className="h-3.5 w-3.5 text-[var(--green)]" />
                            <span className="text-[var(--green)]">
                              Live driver bundled
                            </span>
                          </>
                        ) : (
                          <>
                            <Clock className="h-3.5 w-3.5 text-[var(--amber)]" />
                            <span className="text-[var(--amber)]">
                              Contract / discovery SQL
                            </span>
                          </>
                        )}
                      </div>
                    </div>
                    <div className="rounded-lg border border-[var(--border)] bg-[var(--bg)] p-3">
                      <div className="text-[10px] uppercase tracking-wider text-[var(--muted)]">
                        Incremental Sync
                      </div>
                      <div className="mt-1 font-semibold text-[var(--text-strong)]">
                        {selectedConnector.supports_incremental_watermark
                          ? "Watermark supported"
                          : "Full snapshot only"}
                      </div>
                    </div>
                  </div>

                  <div>
                    <div className="mb-1.5 text-[11px] font-semibold text-[var(--text-strong)]">
                      Required Environment Variables
                    </div>
                    <div className="flex flex-wrap gap-1.5">
                      {(selectedConnector.required_env ?? []).map((env) => (
                        <code
                          key={env}
                          className="rounded bg-[var(--surface-elevated)] px-2 py-1 font-mono text-[11px] text-[var(--accent)]"
                        >
                          {env}
                        </code>
                      ))}
                    </div>
                  </div>

                  <div>
                    <div className="mb-1.5 flex items-center justify-between">
                      <span className="text-[11px] font-semibold text-[var(--text-strong)]">
                        aikoql.toml Snippet
                      </span>
                      <button
                        type="button"
                        onClick={() =>
                          copyText(
                            tomlSnippet(selectedConnector, tenant),
                            `${selectedConnector.kind} config snippet`
                          )
                        }
                        className="inline-flex items-center gap-1 rounded bg-[var(--accent-soft)] px-2 py-0.5 text-[11px] font-medium text-[var(--accent)] hover:opacity-90 cursor-pointer"
                      >
                        <Copy className="h-3 w-3" /> Copy TOML
                      </button>
                    </div>
                    <pre className="overflow-auto rounded-lg border border-[var(--border)] bg-[var(--bg)] p-3 font-mono text-[11px] text-[var(--text)]">
                      {tomlSnippet(selectedConnector, tenant)}
                    </pre>
                  </div>
                </div>
              </>
            )}
          </Dialog.Content>
        </Dialog.Portal>
      </Dialog.Root>

      {/* Configured Source Detail Modal */}
      <Dialog.Root
        open={selectedSource !== null}
        onOpenChange={(open) => {
          if (!open) setSelectedSource(null);
        }}
      >
        <Dialog.Portal>
          <Dialog.Overlay className="fixed inset-0 z-50 bg-black/55 backdrop-blur-[2px]" />
          <Dialog.Content
            aria-describedby={undefined}
            className="fixed left-1/2 top-1/2 z-50 w-[min(560px,92vw)] -translate-x-1/2 -translate-y-1/2 overflow-hidden rounded-xl border border-[var(--border-strong)] bg-[var(--surface)] shadow-2xl"
          >
            {selectedSource && (
              <>
                <div className="flex items-center justify-between border-b border-[var(--border)] px-5 py-4">
                  <Dialog.Title className="flex items-center gap-2 text-base font-semibold text-[var(--text-strong)]">
                    <Database className="h-4 w-4 text-[var(--accent)]" />
                    {selectedSource.name}
                  </Dialog.Title>
                  <button
                    type="button"
                    aria-label="Close modal"
                    onClick={() => setSelectedSource(null)}
                    className="rounded p-1 text-[var(--muted)] hover:bg-[var(--surface-elevated)] cursor-pointer"
                  >
                    <X className="h-4 w-4" />
                  </button>
                </div>
                <div className="space-y-4 p-5">
                  <pre className="max-h-72 overflow-auto rounded-lg border border-[var(--border)] bg-[var(--bg)] p-3 font-mono text-xs text-[var(--text)]">
                    {JSON.stringify(selectedSource, null, 2)}
                  </pre>
                  <div className="flex flex-wrap gap-2">
                    <button
                      type="button"
                      onClick={() => {
                        const n = selectedSource.name;
                        setSelectedSource(null);
                        runSourceAction(n, "discover", "schema");
                      }}
                      className="rounded-md bg-[var(--accent)] px-3 py-1.5 text-xs font-semibold text-[var(--on-accent)] cursor-pointer"
                    >
                      Discover Schema
                    </button>
                    <button
                      type="button"
                      onClick={() => {
                        const n = selectedSource.name;
                        setSelectedSource(null);
                        runSourceAction(n, "schema-tables");
                      }}
                      className="rounded-md border border-[var(--border)] bg-[var(--surface-elevated)] px-3 py-1.5 text-xs font-medium text-[var(--text)] cursor-pointer"
                    >
                      View Tables
                    </button>
                    <button
                      type="button"
                      onClick={() => {
                        const n = selectedSource.name;
                        setSelectedSource(null);
                        runSourceAction(n, "profiles");
                      }}
                      className="rounded-md border border-[var(--border)] bg-[var(--surface-elevated)] px-3 py-1.5 text-xs font-medium text-[var(--text)] cursor-pointer"
                    >
                      View Profiles
                    </button>
                  </div>
                </div>
              </>
            )}
          </Dialog.Content>
        </Dialog.Portal>
      </Dialog.Root>
    </div>
  );
}
