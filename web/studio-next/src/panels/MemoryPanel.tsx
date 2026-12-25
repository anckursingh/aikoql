import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import {
  Brain,
  Clock,
  Sparkles,
  Wrench,
  AlertTriangle,
  RefreshCw,
  Search,
  ShieldCheck,
  ShieldAlert,
  Play,
  Layers,
} from "lucide-react";
import { apiGet, normalizeRows } from "@/lib/api";
import { cn } from "@/lib/utils";

type MemoryTab =
  | "all"
  | "working"
  | "episodic"
  | "semantic"
  | "procedural"
  | "conflicts";

interface MemoryItem {
  koid: string;
  typeName: string;
  memoryType: "working" | "episodic" | "semantic" | "procedural";
  summary: string;
  status?: string;
  trust?: string;
  authority?: string;
  raw: Record<string, unknown>;
}

interface ConflictItem {
  koid: string;
  claimA: string;
  claimB: string;
  resolution: string;
  reason?: string;
}

interface MemoryPanelProps {
  tenant: string;
  onInspectKoid: (koid: string) => void;
  onQuery?: (q: string) => void;
  onNotify: (kind: "info" | "success" | "error", msg: string) => void;
}

function unwrapProps(row: Record<string, unknown>): Record<string, unknown> {
  if (
    row.properties &&
    typeof row.properties === "object" &&
    !Array.isArray(row.properties)
  ) {
    return { ...row, ...(row.properties as Record<string, unknown>) };
  }
  return row;
}

function classifyClient(
  typeName: string,
  row: Record<string, unknown>
): "working" | "episodic" | "semantic" | "procedural" {
  const p = unwrapProps(row);
  const explicit = p.memory_type;
  if (
    explicit === "working" ||
    explicit === "episodic" ||
    explicit === "semantic" ||
    explicit === "procedural"
  ) {
    return explicit;
  }
  if (typeName === "aikoql:lesson" || typeName === "aikoql:experience") {
    return "procedural";
  }
  if (p.scope === "session" || typeof p.session_id === "string") {
    return "working";
  }
  if (
    p.kind === "episode" ||
    p.kind === "event" ||
    p.kind === "conversation"
  ) {
    return "episodic";
  }
  return "semantic";
}

function summarizeRow(row: Record<string, unknown>): string {
  const p = unwrapProps(row);
  for (const key of ["statement", "content", "summary", "lesson", "goal", "title", "name", "text"]) {
    const val = p[key];
    if (typeof val === "string" && val.trim()) return val.trim();
  }
  const preview = Object.entries(p)
    .filter(([k]) => !["koid", "type_name", "version", "properties"].includes(k))
    .slice(0, 3)
    .map(([k, v]) => `${k}: ${typeof v === "string" ? v : JSON.stringify(v)}`)
    .join(" · ");
  return preview || "(empty object)";
}

export function MemoryPanel({
  tenant,
  onInspectKoid,
  onQuery,
  onNotify,
}: MemoryPanelProps) {
  const [tab, setTab] = useState<MemoryTab>("all");
  const [memories, setMemories] = useState<MemoryItem[]>([]);
  const [conflicts, setConflicts] = useState<ConflictItem[]>([]);
  const [search, setSearch] = useState("");
  const [trustFilter, setTrustFilter] = useState<"all" | "trusted" | "untrusted">("all");
  const [loading, setLoading] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const reqVerRef = useRef(0);

  const runMatch = useCallback(
    async (query: string) => {
      const params = new URLSearchParams({ query });
      if (tenant) params.set("tenant", tenant);
      const data = await apiGet<unknown>(`/api/aikoql?${params.toString()}`, {
        skipAuthRedirect: true,
      });
      return normalizeRows(data).rows;
    },
    [tenant]
  );

  const load = useCallback(async () => {
    const ver = ++reqVerRef.current;
    setLoading(true);
    setError(null);
    try {
      const [memRes, lessonRes, expRes, conflictRes] = await Promise.allSettled([
        runMatch("MATCH Memory LIMIT 100 RETURN *"),
        runMatch("MATCH aikoql:lesson LIMIT 50 RETURN *"),
        runMatch("MATCH aikoql:experience LIMIT 50 RETURN *"),
        runMatch("MATCH aikoql:conflict LIMIT 50 RETURN *"),
      ]);
      if (reqVerRef.current !== ver) return;

      const items: MemoryItem[] = [];
      const pushRows = (
        res: PromiseSettledResult<Record<string, unknown>[]>,
        fallbackType: string
      ) => {
        if (res.status !== "fulfilled") return;
        for (const row of res.value) {
          const p = unwrapProps(row);
          const typeName =
            typeof p.type_name === "string" ? p.type_name : fallbackType;
          const koid = typeof p.koid === "string" ? p.koid : "";
          items.push({
            koid,
            typeName,
            memoryType: classifyClient(typeName, p),
            summary: summarizeRow(p),
            status:
              typeof p.epistemic_status === "string"
                ? p.epistemic_status
                : typeof p.status === "string"
                ? p.status
                : undefined,
            trust: typeof p.trust === "string" ? p.trust : undefined,
            authority:
              typeof p.authority === "string" ? p.authority : undefined,
            raw: row,
          });
        }
      };

      pushRows(memRes, "Memory");
      pushRows(lessonRes, "aikoql:lesson");
      pushRows(expRes, "aikoql:experience");

      const conflictList: ConflictItem[] = [];
      if (conflictRes.status === "fulfilled") {
        for (const row of conflictRes.value) {
          const p = unwrapProps(row);
          conflictList.push({
            koid: typeof p.koid === "string" ? p.koid : "",
            claimA: typeof p.claim_a === "string" ? p.claim_a : "",
            claimB: typeof p.claim_b === "string" ? p.claim_b : "",
            resolution:
              typeof p.resolution === "string" ? p.resolution : "unresolved",
            reason: typeof p.reason === "string" ? p.reason : undefined,
          });
        }
      }

      setMemories(items);
      setConflicts(conflictList);

      if (
        memRes.status === "rejected" &&
        lessonRes.status === "rejected" &&
        expRes.status === "rejected" &&
        conflictRes.status === "rejected"
      ) {
        const msg = "Could not load agent memory objects.";
        setError(msg);
        onNotify("error", msg);
      }
    } catch (err) {
      if (reqVerRef.current !== ver) return;
      const msg = err instanceof Error ? err.message : "Failed to load memory";
      setError(msg);
      onNotify("error", msg);
    } finally {
      if (reqVerRef.current === ver) setLoading(false);
    }
  }, [runMatch, onNotify]);

  useEffect(() => {
    setMemories([]);
    setConflicts([]);
    setError(null);
    void load();
    return () => {
      reqVerRef.current++;
    };
  }, [load]);

  const counts = useMemo(() => {
    const c = { working: 0, episodic: 0, semantic: 0, procedural: 0 };
    for (const m of memories) c[m.memoryType]++;
    return c;
  }, [memories]);

  const openConflicts = useMemo(
    () => conflicts.filter((c) => c.resolution === "unresolved"),
    [conflicts]
  );

  const visibleMemories = useMemo(() => {
    const q = search.trim().toLowerCase();
    return memories.filter((m) => {
      if (tab !== "all" && tab !== "conflicts" && m.memoryType !== tab) {
        return false;
      }
      if (trustFilter === "trusted" && m.trust && m.trust !== "trusted") {
        return false;
      }
      if (trustFilter === "untrusted" && m.trust === "trusted") {
        return false;
      }
      if (!q) return true;
      return (
        m.summary.toLowerCase().includes(q) ||
        m.typeName.toLowerCase().includes(q) ||
        m.koid.toLowerCase().includes(q)
      );
    });
  }, [memories, tab, trustFilter, search]);

  const badgeForType = (t: MemoryItem["memoryType"]) => {
    switch (t) {
      case "working":
        return "bg-sky-500/15 text-sky-300";
      case "episodic":
        return "bg-purple-500/15 text-purple-300";
      case "procedural":
        return "bg-amber-500/15 text-amber-300";
      default:
        return "bg-emerald-500/15 text-emerald-300";
    }
  };

  return (
    <div className="space-y-4">
      <div className="flex flex-wrap items-center justify-between gap-3">
        <div>
          <h2 className="text-base font-semibold text-[var(--text-strong)]">
            Agent Memory
          </h2>
          <p className="text-xs text-[var(--muted)]">
            Working, episodic, semantic, and procedural memory layers with open
            contradictions, trust fencing, and provenance lineage.
          </p>
        </div>
        <div className="flex items-center gap-2">
          {onQuery && (
            <button
              type="button"
              onClick={() => onQuery("MATCH Memory LIMIT 25 RETURN *")}
              className="inline-flex items-center gap-1.5 rounded-md border border-[var(--border)] bg-[var(--surface-elevated)] px-3 py-1.5 text-xs font-medium text-[var(--text)] hover:border-[var(--accent)] cursor-pointer"
            >
              <Play className="h-3.5 w-3.5" /> Query Memories
            </button>
          )}
          <button
            type="button"
            onClick={() => void load()}
            disabled={loading}
            className="inline-flex items-center gap-1.5 rounded-md border border-[var(--border)] bg-[var(--surface-elevated)] px-3 py-1.5 text-xs font-medium text-[var(--text)] hover:border-[var(--border-strong)] cursor-pointer disabled:opacity-50"
          >
            <RefreshCw className={cn("h-3.5 w-3.5", loading && "animate-spin")} />
            Refresh
          </button>
        </div>
      </div>

      {/* KPI cards across all 4 memory layers + conflicts */}
      <div className="grid grid-cols-2 gap-3 sm:grid-cols-3 lg:grid-cols-5">
        {[
          { id: "working" as const, label: "Working", count: counts.working, icon: Clock, color: "text-sky-400" },
          { id: "episodic" as const, label: "Episodic", count: counts.episodic, icon: Layers, color: "text-purple-400" },
          { id: "semantic" as const, label: "Semantic", count: counts.semantic, icon: Brain, color: "text-emerald-400" },
          { id: "procedural" as const, label: "Procedural", count: counts.procedural, icon: Wrench, color: "text-amber-400" },
          { id: "conflicts" as const, label: "Open Conflicts", count: openConflicts.length, icon: AlertTriangle, color: openConflicts.length > 0 ? "text-red-400" : "text-[var(--muted)]" },
        ].map((card) => {
          const Icon = card.icon;
          return (
            <button
              key={card.id}
              type="button"
              onClick={() => setTab(card.id)}
              className={cn(
                "rounded-xl border bg-[var(--surface)] p-3 text-left transition cursor-pointer",
                tab === card.id
                  ? "border-[var(--accent)] ring-1 ring-[var(--accent)]/40"
                  : "border-[var(--border)] hover:border-[var(--border-strong)]"
              )}
            >
              <div className="flex items-center justify-between text-[11px] uppercase tracking-wider text-[var(--muted)]">
                <span>{card.label}</span>
                <Icon className={cn("h-3.5 w-3.5", card.color)} />
              </div>
              <div className="mt-1.5 text-xl font-bold font-mono text-[var(--text-strong)]">
                {card.count}
              </div>
            </button>
          );
        })}
      </div>

      {/* Tabs + search */}
      <div className="flex flex-wrap items-center justify-between gap-2 border-b border-[var(--border)] pb-2">
        <div className="flex flex-wrap items-center gap-1 text-xs">
          {(
            [
              ["all", "All Memories"],
              ["working", "Working"],
              ["episodic", "Episodic"],
              ["semantic", "Semantic"],
              ["procedural", "Procedural"],
              ["conflicts", `Conflicts (${conflicts.length})`],
            ] as const
          ).map(([id, label]) => (
            <button
              key={id}
              type="button"
              onClick={() => setTab(id)}
              className={cn(
                "rounded-md px-2.5 py-1 font-medium cursor-pointer",
                tab === id
                  ? "bg-[var(--accent-soft)] text-[var(--accent)]"
                  : "text-[var(--muted)] hover:bg-[var(--surface-elevated)] hover:text-[var(--text)]"
              )}
            >
              {label}
            </button>
          ))}
        </div>

        {tab !== "conflicts" && (
          <div className="flex items-center gap-2">
            <select
              value={trustFilter}
              onChange={(e) =>
                setTrustFilter(
                  e.target.value as "all" | "trusted" | "untrusted"
                )
              }
              className="rounded-md border border-[var(--border)] bg-[var(--surface)] px-2 py-1 text-xs text-[var(--text)]"
              aria-label="Filter by trust class"
            >
              <option value="all">All trust</option>
              <option value="trusted">Trusted only</option>
              <option value="untrusted">Untrusted / fenced</option>
            </select>
            <div className="relative">
              <Search className="pointer-events-none absolute left-2 top-1/2 h-3.5 w-3.5 -translate-y-1/2 text-[var(--muted)]" />
              <input
                type="search"
                value={search}
                onChange={(e) => setSearch(e.target.value)}
                placeholder="Filter memories..."
                className="rounded-md border border-[var(--border)] bg-[var(--bg)] py-1 pl-7 pr-2 text-xs text-[var(--text-strong)] placeholder:text-[var(--muted)] focus:border-[var(--accent)] focus:outline-none"
              />
            </div>
          </div>
        )}
      </div>

      {error && (
        <div className="rounded-lg border border-[var(--red)]/40 bg-[var(--red-soft)] px-3.5 py-2 text-xs text-[var(--red)]">
          {error}
        </div>
      )}

      {tab === "conflicts" ? (
        <div className="space-y-2">
          {conflicts.length === 0 ? (
            <div className="rounded-xl border border-[var(--border)] bg-[var(--surface)] p-8 text-center text-xs text-[var(--muted)]">
              <Sparkles className="mx-auto mb-2 h-5 w-5 text-emerald-400" />
              No contradiction conflicts recorded in this tenant.
            </div>
          ) : (
            conflicts.slice(0, 50).map((c) => (
              <div
                key={c.koid}
                className="rounded-xl border border-[var(--border)] bg-[var(--surface)] p-3.5 space-y-2 text-xs"
              >
                <div className="flex items-center justify-between gap-2">
                  <span
                    className={cn(
                      "rounded px-1.5 py-0.5 text-[10px] font-semibold uppercase",
                      c.resolution === "unresolved"
                        ? "bg-red-500/15 text-red-300"
                        : "bg-emerald-500/15 text-emerald-300"
                    )}
                  >
                    {c.resolution}
                  </span>
                  {c.koid && (
                    <button
                      type="button"
                      onClick={() => onInspectKoid(c.koid)}
                      className="font-mono text-[11px] text-[var(--accent)] hover:underline cursor-pointer"
                    >
                      Inspect {c.koid.slice(0, 12)}…
                    </button>
                  )}
                </div>
                <div className="grid grid-cols-1 sm:grid-cols-2 gap-2 font-mono text-[11px]">
                  <div className="rounded border border-[var(--border)] bg-[var(--bg)] p-2">
                    <div className="text-[10px] text-[var(--muted)] mb-0.5">
                      Claim A
                    </div>
                    {c.claimA || "—"}
                  </div>
                  <div className="rounded border border-[var(--border)] bg-[var(--bg)] p-2">
                    <div className="text-[10px] text-[var(--muted)] mb-0.5">
                      Claim B
                    </div>
                    {c.claimB || "—"}
                  </div>
                </div>
                {c.reason && (
                  <div className="text-[11px] text-[var(--muted)]">{c.reason}</div>
                )}
              </div>
            ))
          )}
        </div>
      ) : (
        <div className="space-y-2">
          {visibleMemories.length === 0 ? (
            <div className="rounded-xl border border-[var(--border)] bg-[var(--surface)] p-8 text-center text-xs text-[var(--muted)]">
              {loading
                ? "Loading agent memories..."
                : "No memories match this filter. Store memories via MCP `remember` / `record_experience` or CREATE Memory statements."}
            </div>
          ) : (
            visibleMemories.slice(0, 100).map((m, idx) => (
              <div
                key={m.koid || `${m.typeName}-${idx}`}
                className="flex items-start justify-between gap-3 rounded-xl border border-[var(--border)] bg-[var(--surface)] p-3 text-xs"
              >
                <div className="min-w-0 flex-1 space-y-1">
                  <div className="flex flex-wrap items-center gap-1.5">
                    <span
                      className={cn(
                        "rounded px-1.5 py-0.5 text-[10px] font-semibold uppercase",
                        badgeForType(m.memoryType)
                      )}
                    >
                      {m.memoryType}
                    </span>
                    <span className="font-mono text-[11px] text-[var(--muted)]">
                      {m.typeName}
                    </span>
                    {m.trust === "trusted" ? (
                      <span className="inline-flex items-center gap-0.5 text-[10px] text-emerald-400">
                        <ShieldCheck className="h-3 w-3" /> trusted
                      </span>
                    ) : m.trust ? (
                      <span className="inline-flex items-center gap-0.5 text-[10px] text-amber-400">
                        <ShieldAlert className="h-3 w-3" /> {m.trust}
                      </span>
                    ) : null}
                  </div>
                  <div className="text-[var(--text-strong)] break-words">
                    {m.summary}
                  </div>
                </div>
                {m.koid && (
                  <button
                    type="button"
                    onClick={() => onInspectKoid(m.koid)}
                    className="shrink-0 rounded border border-[var(--border)] bg-[var(--bg)] px-2 py-1 font-mono text-[10px] text-[var(--accent)] hover:border-[var(--accent)] cursor-pointer"
                  >
                    Inspect
                  </button>
                )}
              </div>
            ))
          )}
        </div>
      )}
    </div>
  );
}
