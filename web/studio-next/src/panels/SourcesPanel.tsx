import { useCallback, useEffect, useMemo, useState } from "react";
import { RefreshCw, Plug, Search, Database, Layers } from "lucide-react";
import { apiGet, apiPost } from "@/lib/api";
import type { P2ConnectorInfo, SourceSummary } from "@/types";
import { DataTable } from "@/components/DataTable";

interface SourcesPanelProps {
  tenant: string;
  onNotify: (kind: "info" | "success" | "error", msg: string) => void;
}

export function SourcesPanel({ tenant, onNotify }: SourcesPanelProps) {
  const [sources, setSources] = useState<SourceSummary[]>([]);
  const [p2Catalog, setP2Catalog] = useState<P2ConnectorInfo[]>([]);
  const [loading, setLoading] = useState(false);
  const [search, setSearch] = useState("");
  const [discovering, setDiscovering] = useState<string | null>(null);
  const [lastDiscover, setLastDiscover] = useState<{
    source: string;
    data: unknown;
  } | null>(null);

  const load = useCallback(async () => {
    setLoading(true);
    try {
      const qs = tenant ? `?tenant=${encodeURIComponent(tenant)}` : "";
      const [srcRes, p2Res] = await Promise.allSettled([
        apiGet<{ data?: SourceSummary[] }>(`/api/v1/sources${qs}`),
        apiGet<{ data?: P2ConnectorInfo[] | { connectors?: P2ConnectorInfo[] } }>(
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
          setP2Catalog(d);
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

  const discoverSource = async (name: string) => {
    setDiscovering(name);
    try {
      const body = tenant ? { source: name, tenant } : { source: name };
      const res = await apiPost<{ data?: unknown }>(
        "/api/v1/sources/discover",
        body
      );
      setLastDiscover({ source: name, data: res.data ?? res });
      onNotify("success", `Discovered schema for ${name}`);
    } catch (err) {
      onNotify(
        "error",
        err instanceof Error ? err.message : `Discover failed for ${name}`
      );
    } finally {
      setDiscovering(null);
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
            Configured federated/ingested sources and the P2 runtime connector
            catalog.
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

      <section className="space-y-3">
        <div className="flex items-center gap-2 text-sm font-semibold text-[var(--text-strong)]">
          <Database className="h-4 w-4 text-[var(--accent)]" />
          Configured Sources ({sources.length})
        </div>

        {sources.length === 0 ? (
          <div className="rounded-xl border border-dashed border-[var(--border-strong)] bg-[var(--surface)] p-6 text-sm text-[var(--muted)]">
            No data sources configured
            {tenant ? ` for tenant "${tenant}"` : ""}. Register a source via{" "}
            <code className="rounded bg-[var(--bg)] px-1.5 py-0.5 text-xs text-[var(--accent)]">
              POST /api/v1/sources
            </code>{" "}
            or your server configuration file.
          </div>
        ) : (
          <div className="space-y-3">
            <div className="grid grid-cols-1 gap-3 md:grid-cols-2 xl:grid-cols-3">
              {sources.map((src) => (
                <div
                  key={src.name}
                  className="flex flex-col justify-between gap-3 rounded-xl border border-[var(--border)] bg-[var(--surface)] p-4"
                >
                  <div>
                    <div className="flex items-center justify-between gap-2">
                      <span className="font-semibold text-[var(--text-strong)]">
                        {src.name}
                      </span>
                      {src.kind && (
                        <span className="rounded-full bg-[var(--accent-soft)] px-2 py-0.5 text-[11px] font-medium text-[var(--accent)]">
                          {src.kind}
                        </span>
                      )}
                    </div>
                    {src.description && (
                      <p className="mt-1 text-xs text-[var(--muted)]">
                        {src.description}
                      </p>
                    )}
                  </div>
                  <div className="flex items-center justify-between border-t border-[var(--border)] pt-2.5">
                    <span className="text-[11px] text-[var(--muted)]">
                      {src.status ?? "ready"}
                    </span>
                    <button
                      type="button"
                      disabled={discovering === src.name}
                      onClick={() => discoverSource(src.name)}
                      className="rounded-md bg-[var(--surface-elevated)] px-2.5 py-1 text-xs font-medium text-[var(--accent)] hover:bg-[var(--accent-soft)] cursor-pointer disabled:opacity-50"
                    >
                      {discovering === src.name ? "Discovering..." : "Discover"}
                    </button>
                  </div>
                </div>
              ))}
            </div>
            <DataTable
              rows={sources}
              exportName="aikoql-sources"
              onNotify={onNotify}
              maxHeightClass="max-h-[280px]"
            />
          </div>
        )}

        {lastDiscover && (
          <div className="overflow-hidden rounded-xl border border-[var(--border)] bg-[var(--surface)]">
            <div className="flex items-center justify-between border-b border-[var(--border)] px-3.5 py-2">
              <span className="text-xs font-semibold text-[var(--text-strong)]">
                Discovery result: {lastDiscover.source}
              </span>
              <button
                type="button"
                onClick={() => setLastDiscover(null)}
                className="text-xs text-[var(--muted)] hover:text-[var(--text-strong)] cursor-pointer"
              >
                Close
              </button>
            </div>
            <pre className="max-h-72 overflow-auto bg-[var(--bg)] p-3.5 font-mono text-xs text-[var(--text)]">
              {JSON.stringify(lastDiscover.data, null, 2)}
            </pre>
          </div>
        )}
      </section>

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
              ? "P2 connector catalog endpoint returned no entries (or is unavailable on this server build)."
              : "No connectors match your search."}
          </div>
        ) : (
          <div className="grid grid-cols-1 gap-3 md:grid-cols-2 xl:grid-cols-4">
            {filteredP2.map((conn, idx) => (
              <div
                key={conn.id ?? conn.kind ?? conn.name ?? idx}
                className="rounded-xl border border-[var(--border)] bg-[var(--surface)] p-4"
              >
                <div className="flex items-start justify-between gap-2">
                  <div className="flex items-center gap-2">
                    <Layers className="h-4 w-4 text-[var(--purple)] shrink-0" />
                    <span className="font-semibold text-sm text-[var(--text-strong)]">
                      {conn.display_name ?? conn.name ?? conn.kind ?? "Connector"}
                    </span>
                  </div>
                  {conn.status && (
                    <span className="rounded-full bg-[var(--green-soft)] px-2 py-0.5 text-[10px] font-medium text-[var(--green)]">
                      {conn.status}
                    </span>
                  )}
                </div>
                {conn.category && (
                  <div className="mt-1 text-[11px] uppercase tracking-wider text-[var(--muted)]">
                    {conn.category}
                  </div>
                )}
                {conn.description && (
                  <p className="mt-2 text-xs text-[var(--text)]">
                    {conn.description}
                  </p>
                )}
                {Array.isArray(conn.capabilities) &&
                  conn.capabilities.length > 0 && (
                    <div className="mt-3 flex flex-wrap gap-1">
                      {conn.capabilities.slice(0, 4).map((cap) => (
                        <span
                          key={cap}
                          className="rounded bg-[var(--surface-elevated)] px-1.5 py-0.5 text-[10px] font-mono text-[var(--muted)]"
                        >
                          {cap}
                        </span>
                      ))}
                    </div>
                  )}
              </div>
            ))}
          </div>
        )}
      </section>
    </div>
  );
}
