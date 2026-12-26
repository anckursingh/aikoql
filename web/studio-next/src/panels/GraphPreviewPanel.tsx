import { useEffect, useRef, useState } from "react";
import { Network, Table2, ExternalLink } from "lucide-react";
import { apiGet, apiPost, normalizeRows } from "@/lib/api";
import { DataTable } from "@/components/DataTable";
import { cn } from "@/lib/utils";

declare global {
  interface Window {
    vis?: {
      Network: new (
        container: HTMLElement,
        data: { nodes: unknown[]; edges: unknown[] },
        options: Record<string, unknown>
      ) => {
        on: (event: string, cb: (params: { nodes?: string[] }) => void) => void;
        destroy: () => void;
      };
    };
  }
}

interface GraphPreviewPanelProps {
  tenant: string;
  title: string;
  description: string;
  onInspectKoid: (koid: string) => void;
  onNotify: (kind: "info" | "success" | "error", msg: string) => void;
}

function loadVisNetwork(): Promise<boolean> {
  if (window.vis?.Network) return Promise.resolve(true);
  return new Promise((resolve) => {
    const existing = document.querySelector(
      'script[src="/studio/assets/vis-network.js"]'
    );
    if (existing) {
      existing.addEventListener("load", () => resolve(!!window.vis?.Network));
      existing.addEventListener("error", () => resolve(false));
      return;
    }
    const script = document.createElement("script");
    script.src = "/studio/assets/vis-network.js";
    script.async = true;
    script.onload = () => resolve(!!window.vis?.Network);
    script.onerror = () => resolve(false);
    document.head.appendChild(script);
  });
}

export function GraphPreviewPanel({
  tenant,
  title,
  description,
  onInspectKoid,
  onNotify,
}: GraphPreviewPanelProps) {
  const [nodes, setNodes] = useState<Record<string, unknown>[]>([]);
  const [edges, setEdges] = useState<Record<string, unknown>[]>([]);
  const [loading, setLoading] = useState(false);
  const [viewMode, setViewMode] = useState<"canvas" | "table">("canvas");
  const [canvasError, setCanvasError] = useState<string | null>(null);
  const containerRef = useRef<HTMLDivElement | null>(null);

  useEffect(() => {
    let cancelled = false;
    const load = async () => {
      setLoading(true);
      try {
        const qs = tenant ? `?tenant=${encodeURIComponent(tenant)}` : "";
        const data = await apiGet<Record<string, unknown>>(`/api/graph${qs}`);
        if (!cancelled) {
          const norm = normalizeRows(data?.nodes ?? data);
          setNodes(norm.rows);
          setEdges(
            Array.isArray(data?.edges)
              ? (data.edges as Record<string, unknown>[])
              : []
          );
        }
      } catch {
        if (!cancelled) {
          setNodes([]);
          setEdges([]);
        }
      } finally {
        if (!cancelled) setLoading(false);
      }
    };
    load();
    return () => {
      cancelled = true;
    };
  }, [tenant]);

  useEffect(() => {
    if (viewMode !== "canvas" || !containerRef.current || nodes.length === 0) {
      return;
    }
    let network: {
      on: (event: string, cb: (params: { nodes?: string[] }) => void) => void;
      destroy: () => void;
    } | null = null;
    let cancelled = false;

    loadVisNetwork().then((ok) => {
      if (cancelled || !containerRef.current) return;
      if (!ok || !window.vis?.Network) {
        setCanvasError(
          "Interactive canvas script (/studio/assets/vis-network.js) could not be loaded."
        );
        return;
      }
      setCanvasError(null);
      const visNodes = nodes.slice(0, 120).map((n, idx) => {
        const id = String(n.koid ?? n.id ?? idx);
        const label = String(n.name ?? n.label ?? n.type ?? id.slice(0, 10));
        const group = String(n.type ?? n.class ?? "node");
        return {
          id,
          label: label.length > 26 ? `${label.slice(0, 24)}…` : label,
          title: `${group}\n${id}`,
          group,
        };
      });
      const nodeIdSet = new Set(visNodes.map((n) => n.id));
      const visEdges = edges
        .map((e, idx) => ({
          id: String(e.id ?? `e-${idx}`),
          from: String(e.from ?? e.source ?? e.src ?? ""),
          to: String(e.to ?? e.target ?? e.dst ?? ""),
          label: String(e.label ?? e.type ?? e.predicate ?? ""),
          arrows: "to",
        }))
        .filter((e) => nodeIdSet.has(e.from) && nodeIdSet.has(e.to));

      const styles = getComputedStyle(document.documentElement);
      const textColor = styles.getPropertyValue("--text-strong").trim() || "#f6f8fc";
      const mutedColor = styles.getPropertyValue("--muted").trim() || "#8e98b4";
      const borderColor = styles.getPropertyValue("--border-strong").trim() || "#39425c";

      network = new window.vis.Network(
        containerRef.current,
        { nodes: visNodes, edges: visEdges },
        {
          nodes: {
            shape: "dot",
            size: 16,
            font: { color: textColor, size: 12 },
            borderWidth: 1.5,
          },
          edges: {
            color: { color: borderColor, highlight: "#5cc3f0" },
            font: { color: mutedColor, size: 10, strokeWidth: 0 },
            smooth: false,
          },
          physics: {
            stabilization: { iterations: 35, updateInterval: 10 },
          },
          interaction: { hover: true, tooltipDelay: 120, hideEdgesOnDrag: true },
        }
      );
      network.on("click", (params) => {
        const clicked = params.nodes?.[0];
        if (clicked && /^[0-9a-f]{16,}$/i.test(clicked)) {
          onInspectKoid(clicked);
        }
      });
    });

    return () => {
      cancelled = true;
      network?.destroy();
    };
  }, [edges, nodes, onInspectKoid, viewMode]);

  return (
    <div className="space-y-4">
      <div className="flex flex-wrap items-center justify-between gap-3">
        <div>
          <h2 className="text-base font-semibold text-[var(--text-strong)]">
            {title}
          </h2>
          <p className="text-xs text-[var(--muted)]">{description}</p>
        </div>
        <div className="flex items-center gap-2">
          <div className="flex rounded-lg border border-[var(--border)] bg-[var(--surface)] p-0.5">
            <button
              type="button"
              onClick={() => setViewMode("canvas")}
              className={cn(
                "inline-flex items-center gap-1 rounded-md px-2.5 py-1 text-xs font-medium cursor-pointer",
                viewMode === "canvas"
                  ? "bg-[var(--accent-soft)] text-[var(--accent)]"
                  : "text-[var(--muted)]"
              )}
            >
              <Network className="h-3.5 w-3.5" /> Canvas
            </button>
            <button
              type="button"
              onClick={() => setViewMode("table")}
              className={cn(
                "inline-flex items-center gap-1 rounded-md px-2.5 py-1 text-xs font-medium cursor-pointer",
                viewMode === "table"
                  ? "bg-[var(--accent-soft)] text-[var(--accent)]"
                  : "text-[var(--muted)]"
              )}
            >
              <Table2 className="h-3.5 w-3.5" /> Table
            </button>
          </div>
          <a
            href="/studio"
            className="inline-flex items-center gap-1.5 rounded-md border border-[var(--border)] bg-[var(--surface-elevated)] px-3 py-1.5 text-xs font-medium text-[var(--text)] hover:border-[var(--border-strong)]"
          >
            <ExternalLink className="h-3.5 w-3.5" /> Classic
          </a>
        </div>
      </div>

      <div className="grid grid-cols-2 gap-3 sm:grid-cols-3">
        <div className="rounded-xl border border-[var(--border)] bg-[var(--surface)] p-3.5">
          <div className="text-[11px] uppercase tracking-wider text-[var(--muted)]">
            Nodes
          </div>
          <div className="mt-1 text-2xl font-semibold text-[var(--text-strong)]">
            {loading ? "…" : nodes.length}
          </div>
        </div>
        <div className="rounded-xl border border-[var(--border)] bg-[var(--surface)] p-3.5">
          <div className="text-[11px] uppercase tracking-wider text-[var(--muted)]">
            Edges
          </div>
          <div className="mt-1 text-2xl font-semibold text-[var(--text-strong)]">
            {loading ? "…" : edges.length}
          </div>
        </div>
        <div className="hidden rounded-xl border border-[var(--border)] bg-[var(--surface)] p-3.5 sm:block">
          <div className="text-[11px] uppercase tracking-wider text-[var(--muted)]">
            Interaction
          </div>
          <div className="mt-1 text-xs text-[var(--muted)]">
            Click any node to open it in the Inspector
          </div>
        </div>
      </div>

      <PathFinderBar tenant={tenant} />

      <div className="flex flex-wrap items-center gap-3 rounded-lg border border-[var(--border)]/70 bg-[var(--surface)] px-3 py-1.5 text-[11px] text-[var(--muted)]">
        <span className="font-semibold text-[var(--text)]">Legend:</span>
        <span className="inline-flex items-center gap-1"><span className="h-2 w-2 rounded-full bg-indigo-400" /> Knowledge Object</span>
        <span className="inline-flex items-center gap-1"><span className="h-2 w-2 rounded-full bg-emerald-400" /> Click node → Inspector</span>
        <span className="inline-flex items-center gap-1"><span className="h-2 w-2 rounded-full bg-amber-400" /> Path Finder uses active ontology</span>
      </div>

      {viewMode === "canvas" ? (
        <div className="overflow-hidden rounded-xl border border-[var(--border)] bg-[var(--surface)]">
          {canvasError ? (
            <div className="p-8 text-center text-xs text-[var(--muted)]">
              {canvasError} Switch to Table view to inspect rows.
            </div>
          ) : nodes.length === 0 ? (
            <div className="p-8 text-center text-xs text-[var(--muted)]">
              {loading
                ? "Loading graph..."
                : "No graph nodes loaded for the current tenant."}
            </div>
          ) : (
            <div
              ref={containerRef}
              className="h-[520px] w-full bg-[var(--bg)]"
            />
          )}
        </div>
      ) : (
        <DataTable
          rows={nodes}
          exportName="aikoql-graph-nodes"
          emptyMessage="No graph nodes loaded for the current tenant."
          onInspectKoid={onInspectKoid}
          onNotify={onNotify}
        />
      )}
    </div>
  );
}

function PathFinderBar({ tenant }: { tenant: string }) {
  const [classes, setClasses] = useState<string[]>([]);
  const [from, setFrom] = useState("");
  const [to, setTo] = useState("");
  const [busy, setBusy] = useState(false);
  const [result, setResult] = useState<string | null>(null);

  useEffect(() => {
    let alive = true;
    const qs = tenant ? `?tenant=${encodeURIComponent(tenant)}` : "";
    apiGet<{ data?: { properties?: { classes?: { name?: string }[] } } }>(
      `/api/v1/ontology${qs}`
    )
      .then((res) => {
        if (!alive) return;
        const names = (res?.data?.properties?.classes ?? [])
          .map((c) => c?.name ?? "")
          .filter(Boolean);
        setClasses(names);
        if (names.length >= 2) {
          setFrom(names[0]);
          setTo(names[1]);
        }
      })
      .catch(() => {});
    return () => {
      alive = false;
    };
  }, [tenant]);

  const findPath = async () => {
    if (!from || !to) return;
    setBusy(true);
    setResult(null);
    try {
      const body = await apiPost<{ data?: { paths?: Record<string, unknown>[] } }>(
        "/api/v1/ontology/path",
        tenant ? { from, to, tenant } : { from, to }
      );
      const paths = body?.data?.paths;
      if (Array.isArray(paths) && paths.length > 0) {
        setResult(
          paths
            .slice(0, 3)
            .map((p) =>
              Array.isArray(p.edges) ? `${from} → [${p.edges.join(" → ")}] → ${to}` : JSON.stringify(p)
            )
            .join("\n")
        );
      } else {
        setResult("No relationship path found between those classes.");
      }
    } catch (e) {
      setResult(e instanceof Error ? e.message : "Path lookup failed");
    } finally {
      setBusy(false);
    }
  };

  if (classes.length < 2) return null;
  return (
    <div className="rounded-xl border border-[var(--border)] bg-[var(--surface)] px-3.5 py-2.5 space-y-2 text-xs">
      <div className="flex flex-wrap items-center gap-2">
        <span className="font-semibold text-[var(--text-strong)]">Shortest Relationship Path</span>
        <select
          aria-label="Path from class"
          value={from}
          onChange={(e) => setFrom(e.target.value)}
          className="rounded-md border border-[var(--border)] bg-[var(--bg)] px-2 py-1 text-xs text-[var(--text-strong)]"
        >
          {classes.map((c) => <option key={c} value={c}>{c}</option>)}
        </select>
        <span className="text-[var(--muted)]">→</span>
        <select
          aria-label="Path to class"
          value={to}
          onChange={(e) => setTo(e.target.value)}
          className="rounded-md border border-[var(--border)] bg-[var(--bg)] px-2 py-1 text-xs text-[var(--text-strong)]"
        >
          {classes.map((c) => <option key={c} value={c}>{c}</option>)}
        </select>
        <button
          type="button"
          disabled={busy || !from || !to}
          onClick={() => void findPath()}
          className="rounded-md bg-[var(--accent)] px-3 py-1 text-xs font-semibold text-[var(--on-accent)] hover:bg-[var(--accent-hover)] disabled:opacity-45 cursor-pointer"
        >
          {busy ? "Finding..." : "Find Path"}
        </button>
      </div>
      {result && (
        <pre className="rounded bg-[var(--bg)] px-2.5 py-1.5 font-mono text-[11px] text-[var(--accent)] whitespace-pre-wrap">
          {result}
        </pre>
      )}
    </div>
  );
}
