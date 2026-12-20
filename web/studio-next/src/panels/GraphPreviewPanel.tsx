import { useEffect, useState } from "react";
import { Network, ExternalLink } from "lucide-react";
import { apiGet, normalizeRows } from "@/lib/api";
import { DataTable } from "@/components/DataTable";

interface GraphPreviewPanelProps {
  tenant: string;
  title: string;
  description: string;
  onInspectKoid: (koid: string) => void;
  onNotify: (kind: "info" | "success" | "error", msg: string) => void;
}

export function GraphPreviewPanel({
  tenant,
  title,
  description,
  onInspectKoid,
  onNotify,
}: GraphPreviewPanelProps) {
  const [nodes, setNodes] = useState<Record<string, unknown>[]>([]);
  const [edgeCount, setEdgeCount] = useState(0);
  const [loading, setLoading] = useState(false);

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
          setEdgeCount(Array.isArray(data?.edges) ? data.edges.length : 0);
        }
      } catch {
        if (!cancelled) {
          setNodes([]);
          setEdgeCount(0);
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

  return (
    <div className="space-y-4">
      <div className="flex flex-wrap items-center justify-between gap-3">
        <div>
          <h2 className="text-base font-semibold text-[var(--text-strong)]">
            {title}
          </h2>
          <p className="text-xs text-[var(--muted)]">{description}</p>
        </div>
        <a
          href="/studio"
          className="inline-flex items-center gap-1.5 rounded-md border border-[var(--border)] bg-[var(--surface-elevated)] px-3 py-1.5 text-xs font-medium text-[var(--text)] hover:border-[var(--border-strong)]"
        >
          <ExternalLink className="h-3.5 w-3.5" /> Open classic canvas
        </a>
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
            {loading ? "…" : edgeCount}
          </div>
        </div>
        <div className="hidden rounded-xl border border-[var(--border)] bg-[var(--surface)] p-3.5 sm:block">
          <div className="text-[11px] uppercase tracking-wider text-[var(--muted)]">
            View Mode
          </div>
          <div className="mt-1 flex items-center gap-1.5 text-sm font-medium text-[var(--accent)]">
            <Network className="h-4 w-4" /> Structured table preview
          </div>
        </div>
      </div>

      <DataTable
        rows={nodes}
        exportName="aikoql-graph-nodes"
        emptyMessage="No graph nodes loaded for the current tenant."
        onInspectKoid={onInspectKoid}
        onNotify={onNotify}
      />
    </div>
  );
}
