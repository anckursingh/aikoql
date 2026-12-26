import { useEffect, useMemo, useRef, useState } from "react";
import { Network, Table2, ExternalLink, ArrowRight, ArrowLeft, X, Route } from "lucide-react";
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

interface PathEntry {
  kind: "relationship" | "join";
  edges?: string[];
  keys?: string[];
  reverse?: boolean;
  via?: string | null;
}

interface PathHighlight {
  from: string;
  to: string;
  paths: PathEntry[];
  classes: string[];
  edges: string[];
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
  const [highlight, setHighlight] = useState<PathHighlight | null>(null);
  const containerRef = useRef<HTMLDivElement | null>(null);

  useEffect(() => {
    setHighlight(null);
  }, [tenant]);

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

  const highlightClassSet = useMemo(
    () => new Set((highlight?.classes ?? []).map((c) => c.toLowerCase())),
    [highlight]
  );
  const highlightEdgeSet = useMemo(
    () => new Set((highlight?.edges ?? []).map((e) => e.toLowerCase())),
    [highlight]
  );

  const nodeGroup = (n: Record<string, unknown>) =>
    String(n.type_name ?? n.type ?? n.class ?? "node");

  const nodeMatchesHighlight = (n: Record<string, unknown>) => {
    const group = nodeGroup(n).toLowerCase();
    const shortGroup = group.includes(":") ? group.split(":").pop() ?? group : group;
    const label = String(n.name ?? n.label ?? "").toLowerCase();
    const shortLabel = label.includes(":") ? label.split(":").pop() ?? label : label;
    return (
      highlightClassSet.has(group) ||
      highlightClassSet.has(shortGroup) ||
      highlightClassSet.has(label) ||
      highlightClassSet.has(shortLabel)
    );
  };

  const edgeRelLabel = (e: Record<string, unknown>) =>
    String(e.rel_type ?? e.label ?? e.type ?? e.predicate ?? "");

  // Count how many canvas nodes/edges actually matched the highlighted ontology path.
  const canvasMatchCount = useMemo(() => {
    if (!highlight) return null;
    const matchedNodes = nodes.slice(0, 120).filter(nodeMatchesHighlight).length;
    const matchedEdges = edges.filter((e) =>
      highlightEdgeSet.has(edgeRelLabel(e).toLowerCase())
    ).length;
    return { matchedNodes, matchedEdges };
  }, [edges, highlight, highlightClassSet, highlightEdgeSet, nodes]);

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
      const hasHighlight = highlightClassSet.size > 0;

      const styles = getComputedStyle(document.documentElement);
      const textColor = styles.getPropertyValue("--text-strong").trim() || "#f6f8fc";
      const mutedColor = styles.getPropertyValue("--muted").trim() || "#8e98b4";
      const borderColor = styles.getPropertyValue("--border-strong").trim() || "#39425c";

      const isLight =
        document.documentElement.getAttribute("data-theme") === "light" ||
        document.documentElement.classList.contains("light");
      const hitFontColor = isLight ? "#78350f" : "#fef3c7";
      const hitBorderColor = isLight ? "#b45309" : "#fef3c7";

      const visNodes = nodes.slice(0, 120).map((n, idx) => {
        const id = String(n.koid ?? n.id ?? idx);
        const label = String(n.name ?? n.label ?? nodeGroup(n) ?? id.slice(0, 10));
        const group = nodeGroup(n);
        const isHit = hasHighlight && nodeMatchesHighlight(n);
        return {
          id,
          label: label.length > 26 ? `${label.slice(0, 24)}…` : label,
          title: `${group}\n${id}`,
          group,
          ...(hasHighlight
            ? isHit
              ? {
                  size: 24,
                  borderWidth: 3,
                  color: {
                    background: "#f59e0b",
                    border: hitBorderColor,
                    highlight: { background: "#fbbf24", border: textColor },
                  },
                  font: { color: hitFontColor, size: 13, bold: true },
                }
              : {
                  size: 11,
                  opacity: 0.25,
                  color: { background: borderColor, border: borderColor },
                  font: { color: mutedColor, size: 10 },
                }
            : {}),
        };
      });
      const nodeIdSet = new Set(visNodes.map((n) => n.id));
      const visEdges = edges
        .map((e, idx) => {
          const edgeLabel = edgeRelLabel(e);
          const isHit =
            hasHighlight && highlightEdgeSet.has(edgeLabel.toLowerCase());
          return {
            id: String(e.id ?? `e-${idx}`),
            from: String(e.from ?? e.source ?? e.src ?? ""),
            to: String(e.to ?? e.target ?? e.dst ?? ""),
            label: edgeLabel,
            arrows: "to",
            ...(hasHighlight
              ? isHit
                ? {
                    width: 3.5,
                    color: { color: "#f59e0b", highlight: "#fbbf24" },
                    font: { color: hitFontColor, size: 11, strokeWidth: 0 },
                  }
                : {
                    width: 1,
                    color: { color: borderColor, opacity: 0.2 },
                    font: { color: mutedColor, size: 9, strokeWidth: 0 },
                  }
              : {}),
          };
        })
        .filter((e) => nodeIdSet.has(e.from) && nodeIdSet.has(e.to));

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
  }, [edges, highlightClassSet, highlightEdgeSet, nodes, onInspectKoid, viewMode]);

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

      <PathFinderBar
        tenant={tenant}
        canvasMatchCount={canvasMatchCount}
        highlight={highlight}
        onHighlight={setHighlight}
      />

      <div className="flex flex-wrap items-center gap-3 rounded-lg border border-[var(--border)]/70 bg-[var(--surface)] px-3 py-1.5 text-[11px] text-[var(--muted)]">
        <span className="font-semibold text-[var(--text)]">Legend:</span>
        <span className="inline-flex items-center gap-1">
          <span className="h-2 w-2 rounded-full bg-indigo-400" /> Knowledge Object
        </span>
        <span className="inline-flex items-center gap-1">
          <span className="h-2 w-2 rounded-full bg-amber-500" /> Highlighted Path Node / Edge
        </span>
        <span className="inline-flex items-center gap-1">
          <span className="h-2 w-2 rounded-full bg-emerald-400" /> Click node → Inspector
        </span>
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

function PathFinderBar({
  tenant,
  highlight,
  canvasMatchCount,
  onHighlight,
}: {
  tenant: string;
  highlight: PathHighlight | null;
  canvasMatchCount: { matchedNodes: number; matchedEdges: number } | null;
  onHighlight: (h: PathHighlight | null) => void;
}) {
  const [classes, setClasses] = useState<string[]>([]);
  const [from, setFrom] = useState("");
  const [to, setTo] = useState("");
  const [busy, setBusy] = useState(false);
  const [errorMsg, setErrorMsg] = useState<string | null>(null);
  const [noPath, setNoPath] = useState(false);

  useEffect(() => {
    let alive = true;
    setErrorMsg(null);
    setNoPath(false);
    const qs = tenant ? `?tenant=${encodeURIComponent(tenant)}` : "";
    apiGet<{ data?: { properties?: { classes?: { name?: string }[] } } }>(
      `/api/v1/ontology${qs}`
    )
      .then((res) => {
        if (!alive) return;
        const names = (res?.data?.properties?.classes ?? [])
          .map((c) => c?.name ?? "")
          .filter(Boolean)
          .sort();
        setClasses(names);
        if (names.length >= 2) {
          setFrom(names.includes("Order") ? "Order" : names[0]);
          setTo(names.includes("Customer") ? "Customer" : names[1]);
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
    setErrorMsg(null);
    setNoPath(false);
    try {
      const body = await apiPost<{ data?: { paths?: PathEntry[] } }>(
        "/api/v1/ontology/path",
        tenant ? { from, to, tenant } : { from, to }
      );
      const paths = Array.isArray(body?.data?.paths) ? body.data.paths : [];
      if (paths.length === 0) {
        onHighlight(null);
        setNoPath(true);
        return;
      }
      const clsSet = new Set<string>([from, to]);
      const edgeSet = new Set<string>();
      for (const p of paths) {
        if (p.via) clsSet.add(p.via);
        if (Array.isArray(p.edges)) {
          for (const e of p.edges) edgeSet.add(e);
        }
      }
      onHighlight({
        from,
        to,
        paths: paths.slice(0, 6),
        classes: Array.from(clsSet),
        edges: Array.from(edgeSet),
      });
    } catch (e) {
      onHighlight(null);
      setErrorMsg(e instanceof Error ? e.message : "Path lookup failed");
    } finally {
      setBusy(false);
    }
  };

  if (classes.length < 2) return null;
  return (
    <div className="rounded-xl border border-[var(--border)] bg-[var(--surface)] px-3.5 py-3 space-y-2.5 text-xs">
      <div className="flex flex-wrap items-center gap-2">
        <span className="inline-flex items-center gap-1.5 font-semibold text-[var(--text-strong)]">
          <Route className="h-3.5 w-3.5 text-amber-400" />
          Shortest Relationship Path
        </span>
        <select
          aria-label="Path from class"
          value={from}
          onChange={(e) => setFrom(e.target.value)}
          className="rounded-md border border-[var(--border)] bg-[var(--bg)] px-2 py-1 text-xs text-[var(--text-strong)]"
        >
          {classes.map((c) => (
            <option key={c} value={c}>
              {c}
            </option>
          ))}
        </select>
        <ArrowRight className="h-3.5 w-3.5 text-[var(--muted)]" />
        <select
          aria-label="Path to class"
          value={to}
          onChange={(e) => setTo(e.target.value)}
          className="rounded-md border border-[var(--border)] bg-[var(--bg)] px-2 py-1 text-xs text-[var(--text-strong)]"
        >
          {classes.map((c) => (
            <option key={c} value={c}>
              {c}
            </option>
          ))}
        </select>
        <button
          type="button"
          disabled={busy || !from || !to}
          onClick={() => void findPath()}
          className="rounded-md bg-[var(--accent)] px-3 py-1 text-xs font-semibold text-[var(--on-accent)] hover:bg-[var(--accent-hover)] disabled:opacity-45 cursor-pointer"
        >
          {busy ? "Finding..." : "Find Path"}
        </button>
        {highlight && (
          <button
            type="button"
            onClick={() => {
              onHighlight(null);
              setNoPath(false);
            }}
            className="inline-flex items-center gap-1 rounded-md border border-[var(--border)] bg-[var(--bg)] px-2.5 py-1 text-xs text-[var(--muted)] hover:text-[var(--text-strong)] cursor-pointer"
          >
            <X className="h-3 w-3" /> Clear
          </button>
        )}
      </div>

      {errorMsg && (
        <div className="rounded bg-red-500/10 border border-red-500/30 px-2.5 py-1.5 text-[11px] text-red-400">
          {errorMsg}
        </div>
      )}

      {noPath && (
        <div className="rounded bg-[var(--bg)] border border-[var(--border)] px-2.5 py-1.5 text-[11px] text-[var(--muted)]">
          No relationship path found between <strong className="text-[var(--text)]">{from}</strong> and{" "}
          <strong className="text-[var(--text)]">{to}</strong> in the active ontology.
        </div>
      )}

      {highlight && (
        <div className="space-y-2">
          <div className="flex flex-wrap items-center justify-between gap-2 text-[10px] text-[var(--muted)]">
            <span className="font-semibold uppercase tracking-wider">
              {highlight.paths.length} visual path{highlight.paths.length === 1 ? "" : "s"} found
            </span>
            {canvasMatchCount && (
              <span className="font-mono">
                Canvas highlighted: {canvasMatchCount.matchedNodes} node(s), {canvasMatchCount.matchedEdges} edge(s)
              </span>
            )}
          </div>
          <div className="space-y-1.5">
            {highlight.paths.map((p, idx) => (
              <VisualPathRow
                key={idx}
                from={highlight.from}
                to={highlight.to}
                path={p}
              />
            ))}
          </div>
        </div>
      )}
    </div>
  );
}

function VisualPathRow({
  from,
  to,
  path,
}: {
  from: string;
  to: string;
  path: PathEntry;
}) {
  const nodeClass =
    "inline-flex items-center rounded-lg border border-amber-500/60 bg-amber-500/15 px-2.5 py-1 font-mono text-[11px] font-semibold text-amber-800 dark:text-amber-300";
  const edgeClass =
    "inline-flex items-center gap-1 rounded-full border border-[var(--border-strong)] bg-[var(--surface-elevated)] px-2 py-0.5 font-mono text-[10px] text-[var(--text-strong)]";

  if (path.kind === "join") {
    const keys = (path.keys ?? []).join(", ");
    return (
      <div className="flex flex-wrap items-center gap-2 rounded-lg border border-amber-500/30 bg-[var(--bg)] px-3 py-2">
        <span className="rounded bg-sky-500/15 px-1.5 py-0.5 text-[9px] font-semibold uppercase text-sky-700 dark:text-sky-400">
          key join
        </span>
        <span className={nodeClass}>{from}</span>
        <span className="h-0.5 w-4 bg-amber-500/60" />
        <span className={edgeClass}>ON {keys}</span>
        <span className="h-0.5 w-4 bg-amber-500/60" />
        <span className={nodeClass}>{to}</span>
      </div>
    );
  }

  const edges = path.edges ?? [];
  const hops = edges.length;
  const isTwoHop = hops === 2 && path.via && path.via !== to;

  return (
    <div className="flex flex-wrap items-center gap-2 rounded-lg border border-amber-500/30 bg-[var(--bg)] px-3 py-2">
      <span className="rounded bg-amber-500/20 px-1.5 py-0.5 text-[9px] font-semibold uppercase text-amber-800 dark:text-amber-300">
        {hops} hop{hops === 1 ? "" : "s"}
      </span>
      <span className={nodeClass}>{from}</span>
      {isTwoHop ? (
        <>
          <span className={edgeClass}>
            {edges[0]} <ArrowRight className="h-3 w-3 text-amber-600 dark:text-amber-400" />
          </span>
          <span className="inline-flex items-center rounded-lg border border-amber-500/45 bg-amber-500/10 px-2.5 py-1 font-mono text-[11px] font-medium text-amber-900 dark:text-amber-200">
            {path.via}
          </span>
          <span className={edgeClass}>
            {edges[1]} <ArrowRight className="h-3 w-3 text-amber-600 dark:text-amber-400" />
          </span>
        </>
      ) : (
        <span className={edgeClass}>
          {path.reverse ? (
            <ArrowLeft className="h-3 w-3 text-amber-600 dark:text-amber-400" />
          ) : null}
          {edges[0] ?? "related"}
          {!path.reverse ? (
            <ArrowRight className="h-3 w-3 text-amber-600 dark:text-amber-400" />
          ) : null}
        </span>
      )}
      <span className={nodeClass}>{to}</span>
    </div>
  );
}
