import { useCallback, useEffect, useState } from "react";
import { RefreshCw, FolderTree } from "lucide-react";
import { apiGet, normalizeRows } from "@/lib/api";
import { cn } from "@/lib/utils";
import { DataTable } from "@/components/DataTable";

interface ExplorerPanelProps {
  tenant: string;
  onInspectKoid: (koid: string) => void;
  onNotify: (kind: "info" | "success" | "error", msg: string) => void;
}

export function ExplorerPanel({
  tenant,
  onInspectKoid,
  onNotify,
}: ExplorerPanelProps) {
  const [types, setTypes] = useState<{ name: string; count?: number }[]>([]);
  const [selectedType, setSelectedType] = useState<string | null>(null);
  const [rows, setRows] = useState<Record<string, unknown>[]>([]);
  const [loading, setLoading] = useState(false);

  const loadSchema = useCallback(async () => {
    setLoading(true);
    try {
      const data = await apiGet<Record<string, unknown>>("/api/schema");
      const rawTypes = data?.types ?? data?.classes ?? data?.schema;
      const list: { name: string; count?: number }[] = [];
      if (Array.isArray(rawTypes)) {
        for (const item of rawTypes) {
          if (typeof item === "string") {
            list.push({ name: item });
          } else if (item && typeof item === "object") {
            const obj = item as Record<string, unknown>;
            const name = String(obj.name ?? obj.type ?? "");
            if (name) {
              list.push({
                name,
                count: typeof obj.count === "number" ? obj.count : undefined,
              });
            }
          }
        }
      } else if (rawTypes && typeof rawTypes === "object") {
        for (const [name, val] of Object.entries(
          rawTypes as Record<string, unknown>
        )) {
          list.push({
            name,
            count: typeof val === "number" ? val : undefined,
          });
        }
      }
      setTypes(list);
      if (list.length > 0 && !selectedType) {
        setSelectedType(list[0].name);
      }
    } catch (err) {
      onNotify(
        "error",
        err instanceof Error ? err.message : "Failed to load schema"
      );
    } finally {
      setLoading(false);
    }
  }, [onNotify, selectedType]);

  useEffect(() => {
    loadSchema();
  }, [loadSchema]);

  useEffect(() => {
    if (!selectedType) return;
    let cancelled = false;
    const loadInstances = async () => {
      try {
        const params = new URLSearchParams({ type: selectedType });
        if (tenant) params.set("tenant", tenant);
        const data = await apiGet<unknown>(`/api/graph?${params.toString()}`);
        if (!cancelled) {
          const norm = normalizeRows(
            (data as Record<string, unknown>)?.nodes ?? data
          );
          setRows(norm.rows);
        }
      } catch {
        if (!cancelled) setRows([]);
      }
    };
    loadInstances();
    return () => {
      cancelled = true;
    };
  }, [selectedType, tenant]);

  return (
    <div className="space-y-4">
      <div className="flex items-center justify-between gap-3">
        <div>
          <h2 className="text-base font-semibold text-[var(--text-strong)]">
            Data Explorer
          </h2>
          <p className="text-xs text-[var(--muted)]">
            Browse stored types and jump straight into any object in the
            Inspector.
          </p>
        </div>
        <button
          type="button"
          onClick={loadSchema}
          disabled={loading}
          className="inline-flex items-center gap-1.5 rounded-md border border-[var(--border)] bg-[var(--surface-elevated)] px-3 py-1.5 text-xs font-medium text-[var(--text)] hover:border-[var(--border-strong)] cursor-pointer"
        >
          <RefreshCw className={`h-3.5 w-3.5 ${loading ? "animate-spin" : ""}`} />
          Refresh
        </button>
      </div>

      <div className="grid grid-cols-1 gap-4 lg:grid-cols-[240px_1fr]">
        <div className="overflow-hidden rounded-xl border border-[var(--border)] bg-[var(--surface)]">
          <div className="flex items-center gap-2 border-b border-[var(--border)] px-3 py-2 text-xs font-semibold text-[var(--text-strong)]">
            <FolderTree className="h-3.5 w-3.5 text-[var(--accent)]" />
            Types ({types.length})
          </div>
          <div className="max-h-[520px] overflow-y-auto p-1.5 space-y-0.5">
            {types.length === 0 ? (
              <div className="px-2 py-6 text-center text-xs text-[var(--muted)]">
                No types found yet.
              </div>
            ) : (
              types.map((t) => (
                <button
                  key={t.name}
                  type="button"
                  onClick={() => setSelectedType(t.name)}
                  className={cn(
                    "flex w-full items-center justify-between rounded-md px-2.5 py-1.5 text-left text-xs cursor-pointer",
                    selectedType === t.name
                      ? "bg-[var(--accent-soft)] font-semibold text-[var(--accent)]"
                      : "text-[var(--text)] hover:bg-[var(--surface-elevated)]"
                  )}
                >
                  <span className="truncate font-mono">{t.name}</span>
                  {t.count !== undefined && (
                    <span className="text-[11px] text-[var(--muted)]">
                      {t.count}
                    </span>
                  )}
                </button>
              ))
            )}
          </div>
        </div>

        <DataTable
          rows={rows}
          exportName={selectedType ? `type-${selectedType}` : "explorer"}
          emptyMessage={
            selectedType
              ? `No instances returned for "${selectedType}".`
              : "Select a type on the left to browse instances."
          }
          onInspectKoid={onInspectKoid}
          onNotify={onNotify}
        />
      </div>
    </div>
  );
}
