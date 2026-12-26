import { useCallback, useEffect, useState } from "react";
import { RefreshCw, FolderTree, Search, Play } from "lucide-react";
import { apiGet, normalizeRows } from "@/lib/api";
import { cn } from "@/lib/utils";
import { DataTable } from "@/components/DataTable";

interface SchemaTypeInfo {
  name: string;
  count?: number;
  properties: string[];
  tenants: string[];
}

interface ExplorerPanelProps {
  tenant: string;
  onInspectKoid: (koid: string) => void;
  onQueryType?: (typeName: string) => void;
  onNotify: (kind: "info" | "success" | "error", msg: string) => void;
}

export function ExplorerPanel({
  tenant,
  onInspectKoid,
  onQueryType,
  onNotify,
}: ExplorerPanelProps) {
  const [types, setTypes] = useState<SchemaTypeInfo[]>([]);
  const [filter, setFilter] = useState("");
  const [selectedType, setSelectedType] = useState<string | null>(null);
  const [rows, setRows] = useState<Record<string, unknown>[]>([]);
  const [loading, setLoading] = useState(false);

  const loadSchema = useCallback(async () => {
    setLoading(true);
    try {
      const data = await apiGet<Record<string, unknown>>("/api/schema");
      const details =
        data?.schema && typeof data.schema === "object" && !Array.isArray(data.schema)
          ? (data.schema as Record<string, unknown>)
          : null;
      const list: SchemaTypeInfo[] = [];
      if (details) {
        for (const [name, val] of Object.entries(details)) {
          if (val && typeof val === "object") {
            const obj = val as Record<string, unknown>;
            list.push({
              name,
              count: typeof obj.count === "number" ? obj.count : undefined,
              properties: Array.isArray(obj.properties)
                ? obj.properties.map(String)
                : [],
              tenants: Array.isArray(obj.tenants)
                ? obj.tenants.map(String)
                : [],
            });
          } else {
            list.push({ name, properties: [], tenants: [] });
          }
        }
      } else if (Array.isArray(data?.types)) {
        for (const item of data.types) {
          if (typeof item === "string") {
            list.push({ name: item, properties: [], tenants: [] });
          }
        }
      }
      list.sort((a, b) => (b.count ?? 0) - (a.count ?? 0));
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

  const activeInfo = types.find((t) => t.name === selectedType) ?? null;
  const visibleTypes = types.filter(
    (t) =>
      (!tenant || t.tenants.length === 0 || t.tenants.includes(tenant)) &&
      (!filter.trim() ||
        t.name.toLowerCase().includes(filter.trim().toLowerCase()))
  );

  return (
    <div className="space-y-4">
      <div className="flex items-center justify-between gap-3">
        <div>
          <h2 className="text-base font-semibold text-[var(--text-strong)]">
            Data Explorer
          </h2>
          <p className="text-xs text-[var(--muted)]">
            Browse stored types, object counts, property schemas, and jump
            straight into any object in the Inspector.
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

      <div className="grid grid-cols-1 gap-4 lg:grid-cols-[270px_1fr]">
        <div className="overflow-hidden rounded-xl border border-[var(--border)] bg-[var(--surface)]">
          <div className="flex items-center gap-2 border-b border-[var(--border)] px-3 py-2 text-xs font-semibold text-[var(--text-strong)]">
            <FolderTree className="h-3.5 w-3.5 text-[var(--accent)]" />
            Types ({visibleTypes.length})
          </div>
          <div className="border-b border-[var(--border)] p-2">
            <div className="relative">
              <Search className="pointer-events-none absolute left-2 top-1/2 h-3.5 w-3.5 -translate-y-1/2 text-[var(--muted)]" />
              <input
                type="search"
                value={filter}
                onChange={(e) => setFilter(e.target.value)}
                placeholder="Filter types..."
                className="w-full rounded-md border border-[var(--border)] bg-[var(--bg)] py-1 pl-7 pr-2 text-xs text-[var(--text-strong)] placeholder:text-[var(--muted)] focus:border-[var(--accent)] focus:outline-none"
              />
            </div>
          </div>
          <div className="max-h-[520px] overflow-y-auto p-1.5 space-y-0.5">
            {visibleTypes.length === 0 ? (
              <div className="px-2 py-6 text-center text-xs text-[var(--muted)]">
                No types match.
              </div>
            ) : (
              visibleTypes.map((t) => (
                <button
                  key={t.name}
                  type="button"
                  onClick={() => setSelectedType(t.name)}
                  className={cn(
                    "flex w-full items-center justify-between gap-2 rounded-md px-2.5 py-1.5 text-left text-xs cursor-pointer",
                    selectedType === t.name
                      ? "bg-[var(--accent-soft)] font-semibold text-[var(--accent)]"
                      : "text-[var(--text)] hover:bg-[var(--surface-elevated)]"
                  )}
                >
                  <span className="truncate font-mono">{t.name}</span>
                  {t.count !== undefined && (
                    <span className="shrink-0 rounded-full bg-[var(--surface-elevated)] px-1.5 py-0.5 font-mono text-[10px] text-[var(--muted)]">
                      {t.count}
                    </span>
                  )}
                </button>
              ))
            )}
          </div>
        </div>

        <div className="space-y-3 min-w-0">
          {activeInfo && (
            <div className="rounded-xl border border-[var(--border)] bg-[var(--surface)] p-3">
              <div className="mb-1.5 flex items-center justify-between gap-2">
                <div className="flex items-center gap-2">
                  <span className="font-mono text-xs font-semibold text-[var(--text-strong)]">
                    {activeInfo.name}
                  </span>
                  <span className="text-[11px] text-[var(--muted)]">
                    {activeInfo.properties.length} properties
                  </span>
                </div>
                <div className="flex items-center gap-2">
                  {onQueryType && (
                    <button
                      type="button"
                      onClick={() => onQueryType(activeInfo.name)}
                      className="inline-flex items-center gap-1 rounded-md bg-[var(--accent)] px-2.5 py-1 text-[11px] font-semibold text-[var(--on-accent)] hover:bg-[var(--accent-hover)] cursor-pointer"
                    >
                      <Play className="h-3 w-3" /> Query in Workbench
                    </button>
                  )}
                  <a
                    href="#/fabric"
                    className="inline-flex items-center gap-1 rounded-md border border-[var(--border)] bg-[var(--bg)] px-2.5 py-1 text-[11px] font-medium text-[var(--text-strong)] hover:border-[var(--accent)]"
                  >
                    Scan in Fabric
                  </a>
                </div>
              </div>
              {activeInfo.properties.length > 0 && (
                <div className="flex flex-wrap gap-1">
                  {activeInfo.properties.map((p) => (
                    <span
                      key={p}
                      className="rounded bg-[var(--bg)] border border-[var(--border)] px-1.5 py-0.5 font-mono text-[11px] text-[var(--text)]"
                    >
                      {p}
                    </span>
                  ))}
                </div>
              )}
            </div>
          )}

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
    </div>
  );
}
