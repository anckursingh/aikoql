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
  History,
  CheckCircle2,
} from "lucide-react";
import { apiGet, apiPost, normalizeRows } from "@/lib/api";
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

function normalizeAsOf(raw: string): string | null {
  const trimmed = raw.trim();
  if (!trimmed) return null;
  // AikoQL AS_OF expects "YYYY-MM-DD" or "YYYY-MM-DDTHH:MM:SS" (no Z / offset / ms).
  const stripped = trimmed
    .replace(/\.\d+/, "")
    .replace(/(Z|[+-]\d{2}:\d{2})$/, "");
  if (/^\d{4}-\d{2}-\d{2}$/.test(stripped)) return stripped;
  if (/^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}$/.test(stripped)) return `${stripped}:00`;
  if (/^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}$/.test(stripped)) return stripped;
  return null;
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
  const [asOfDraft, setAsOfDraft] = useState("");
  const [asOf, setAsOf] = useState<string | null>(null);
  const [rationaleByKoid, setRationaleByKoid] = useState<Record<string, string>>({});
  const [resolvingKoid, setResolvingKoid] = useState<string | null>(null);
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
    const asOfClause = asOf ? ` AS_OF "${asOf}"` : "";
    try {
      const [memRes, lessonRes, expRes, conflictRes] = await Promise.allSettled([
        runMatch(`MATCH Memory${asOfClause} LIMIT 100 RETURN *`),
        runMatch(`MATCH aikoql:lesson${asOfClause} LIMIT 50 RETURN *`),
        runMatch(`MATCH aikoql:experience${asOfClause} LIMIT 50 RETURN *`),
        runMatch(`MATCH aikoql:conflict${asOfClause} LIMIT 50 RETURN *`),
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
  }, [runMatch, onNotify, asOf]);

  const handleApplyAsOf = () => {
    if (!asOfDraft.trim()) {
      setAsOf(null);
      return;
    }
    const normalized = normalizeAsOf(asOfDraft);
    if (!normalized) {
      onNotify(
        "error",
        'Invalid AS_OF timestamp. Use "YYYY-MM-DD" or "YYYY-MM-DDTHH:MM:SS".'
      );
      return;
    }
    setAsOf(normalized);
  };

  const handleResolveConflict = async (
    conflictKoid: string,
    decision:
      | "resolved_a_preferred"
      | "resolved_b_preferred"
      | "resolved_both_valid"
      | "by_authority"
  ) => {
    const rationale = (rationaleByKoid[conflictKoid] ?? "").trim();
    if (!rationale) {
      onNotify("error", "Rationale is required to resolve a conflict.");
      return;
    }
    setResolvingKoid(conflictKoid);
    try {
      const headers = tenant ? { "X-Aikoql-Tenant": tenant } : undefined;
      if (decision === "by_authority") {
        await apiPost(
          "/api/v1/conflicts/resolve-by-authority",
          { koid: conflictKoid, rationale },
          { skipAuthRedirect: true, headers }
        );
      } else {
        await apiPost(
          "/api/v1/conflicts/resolve",
          { koid: conflictKoid, decision, rationale },
          { skipAuthRedirect: true, headers }
        );
      }
      onNotify("success", `Conflict ${conflictKoid.slice(0, 12)}… resolved.`);
      setRationaleByKoid((prev) => {
        const next = { ...prev };
        delete next[conflictKoid];
        return next;
      });
      await load();
    } catch (err) {
      const msg =
        err instanceof Error ? err.message : "Failed to resolve conflict.";
      onNotify("error", msg);
    } finally {
      setResolvingKoid(null);
    }
  };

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

      {/* AS_OF Time-Travel Bar */}
      <div className="flex flex-wrap items-center justify-between gap-2 rounded-xl border border-[var(--border)] bg-[var(--surface)] px-3 py-2 text-xs">
        <div className="flex flex-wrap items-center gap-2">
          <History className={cn("h-3.5 w-3.5", asOf ? "text-amber-400" : "text-[var(--muted)]")} />
          <span className="font-medium text-[var(--text)]">Time Travel (AS_OF)</span>
          <input
            type="text"
            value={asOfDraft}
            onChange={(e) => setAsOfDraft(e.target.value)}
            onKeyDown={(e) => {
              if (e.key === "Enter") handleApplyAsOf();
            }}
            placeholder="YYYY-MM-DD or YYYY-MM-DDTHH:MM:SS"
            aria-label="AS_OF timestamp"
            className="w-60 rounded-md border border-[var(--border)] bg-[var(--bg)] px-2 py-1 font-mono text-[11px] text-[var(--text-strong)] placeholder:text-[var(--muted)] focus:border-[var(--accent)] focus:outline-none"
          />
          <button
            type="button"
            onClick={handleApplyAsOf}
            className="rounded-md border border-[var(--border)] bg-[var(--surface-elevated)] px-2.5 py-1 text-[11px] font-medium text-[var(--text)] hover:border-[var(--accent)] cursor-pointer"
          >
            Apply
          </button>
          {asOf && (
            <button
              type="button"
              onClick={() => {
                setAsOfDraft("");
                setAsOf(null);
              }}
              className="rounded-md px-2 py-1 text-[11px] font-medium text-amber-300 hover:bg-amber-500/15 cursor-pointer"
            >
              Return to Live
            </button>
          )}
        </div>
        {asOf ? (
          <span className="rounded bg-amber-500/15 px-2 py-0.5 font-mono text-[10px] font-semibold text-amber-300">
            HISTORICAL VIEW · AS_OF &quot;{asOf}&quot;
          </span>
        ) : (
          <span className="text-[11px] text-[var(--muted)]">Showing live head state</span>
        )}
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
                {c.resolution === "unresolved" && c.koid && !asOf && (
                  <div className="border-t border-[var(--border)] pt-2.5 space-y-2">
                    <input
                      type="text"
                      value={rationaleByKoid[c.koid] ?? ""}
                      onChange={(e) =>
                        setRationaleByKoid((prev) => ({
                          ...prev,
                          [c.koid]: e.target.value,
                        }))
                      }
                      placeholder="Required rationale for resolving this conflict..."
                      aria-label={`Resolution rationale for ${c.koid}`}
                      className="w-full rounded-md border border-[var(--border)] bg-[var(--bg)] px-2.5 py-1.5 text-[11px] text-[var(--text-strong)] placeholder:text-[var(--muted)] focus:border-[var(--accent)] focus:outline-none"
                    />
                    <div className="flex flex-wrap items-center gap-1.5">
                      {(
                        [
                          ["resolved_a_preferred", "Prefer A"],
                          ["resolved_b_preferred", "Prefer B"],
                          ["resolved_both_valid", "Both Valid"],
                          ["by_authority", "By Authority"],
                        ] as const
                      ).map(([decision, label]) => (
                        <button
                          key={decision}
                          type="button"
                          disabled={resolvingKoid === c.koid}
                          onClick={() =>
                            void handleResolveConflict(c.koid, decision)
                          }
                          className="inline-flex items-center gap-1 rounded-md border border-[var(--border)] bg-[var(--surface-elevated)] px-2.5 py-1 text-[11px] font-medium text-[var(--text)] hover:border-[var(--accent)] disabled:opacity-50 cursor-pointer"
                        >
                          <CheckCircle2 className="h-3 w-3 text-emerald-400" />
                          {label}
                        </button>
                      ))}
                    </div>
                  </div>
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
                : "No memories match this filter. Store memories via MCP remember / record_experience or CREATE Memory statements."}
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
                  <MemoryRowActions
                    koid={m.koid}
                    tenant={tenant}
                    onInspectKoid={onInspectKoid}
                    onForgotten={() => void load()}
                    onNotify={onNotify}
                  />
                )}
              </div>
            ))
          )}
        </div>
      )}

      <MemoryEvalCard tenant={tenant} onNotify={onNotify} />
    </div>
  );
}

function MemoryEvalCard({
  tenant,
  onNotify,
}: {
  tenant: string;
  onNotify: (kind: "info" | "success" | "error", msg: string) => void;
}) {
  const [running, setRunning] = useState<"recall" | "staleness" | null>(null);
  const [out, setOut] = useState<string | null>(null);

  const runEval = async (kind: "recall" | "staleness") => {
    setRunning(kind);
    setOut(null);
    try {
      const body = tenant ? { tenant } : {};
      const res = await apiPost<unknown>(`/api/v1/eval/${kind}`, body);
      setOut(JSON.stringify(res, null, 2));
      onNotify("success", `Memory ${kind} eval complete`);
    } catch (err) {
      const msg = err instanceof Error ? err.message : `${kind} eval failed`;
      setOut(msg);
      onNotify("error", msg);
    } finally {
      setRunning(null);
    }
  };

  return (
    <div className="rounded-xl border border-[var(--border)] bg-[var(--surface)] p-3.5 space-y-2 text-xs">
      <div className="flex flex-wrap items-center justify-between gap-2">
        <div>
          <div className="font-semibold text-[var(--text-strong)]">
            Memory Quality Scorecard
          </div>
          <div className="text-[11px] text-[var(--muted)]">
            Run live recall and staleness evaluations against the current memory store.
          </div>
        </div>
        <div className="flex gap-2">
          <button
            type="button"
            disabled={running !== null}
            onClick={() => void runEval("recall")}
            className="rounded-md border border-[var(--border)] bg-[var(--bg)] px-2.5 py-1 text-xs font-medium text-[var(--text-strong)] hover:border-[var(--accent)] disabled:opacity-45 cursor-pointer"
          >
            {running === "recall" ? "Running..." : "Run Recall Eval"}
          </button>
          <button
            type="button"
            disabled={running !== null}
            onClick={() => void runEval("staleness")}
            className="rounded-md border border-[var(--border)] bg-[var(--bg)] px-2.5 py-1 text-xs font-medium text-[var(--text-strong)] hover:border-[var(--accent)] disabled:opacity-45 cursor-pointer"
          >
            {running === "staleness" ? "Running..." : "Run Staleness Eval"}
          </button>
        </div>
      </div>
      {out && (
        <pre className="max-h-40 overflow-auto rounded bg-[var(--bg)] p-2.5 font-mono text-[11px] text-[var(--text)]">
          {out}
        </pre>
      )}
    </div>
  );
}

function MemoryRowActions({
  koid,
  tenant,
  onInspectKoid,
  onForgotten,
  onNotify,
}: {
  koid: string;
  tenant: string;
  onInspectKoid: (koid: string) => void;
  onForgotten: () => void;
  onNotify: (kind: "info" | "success" | "error", msg: string) => void;
}) {
  const [confirming, setConfirming] = useState(false);
  const [busy, setBusy] = useState(false);

  const forget = async () => {
    setBusy(true);
    try {
      const body: Record<string, unknown> = { koid, mode: "tombstone" };
      if (tenant) body.tenant = tenant;
      await apiPost("/api/v1/forget", body);
      onNotify("success", `Forgotten memory ${koid.slice(0, 12)}…`);
      setConfirming(false);
      onForgotten();
    } catch (err) {
      onNotify("error", err instanceof Error ? err.message : "Forget failed");
    } finally {
      setBusy(false);
    }
  };

  return (
    <div className="flex shrink-0 items-center gap-1">
      <button
        type="button"
        onClick={() => onInspectKoid(koid)}
        className="rounded border border-[var(--border)] bg-[var(--bg)] px-2 py-1 font-mono text-[10px] text-[var(--accent)] hover:border-[var(--accent)] cursor-pointer"
      >
        Inspect
      </button>
      {confirming ? (
        <span className="inline-flex items-center gap-1 rounded border border-red-500/40 bg-red-500/10 px-1.5 py-0.5 text-[10px]">
          <button
            type="button"
            disabled={busy}
            onClick={() => void forget()}
            className="font-semibold text-red-500 hover:underline cursor-pointer disabled:opacity-50"
          >
            {busy ? "…" : "Forget"}
          </button>
          <button
            type="button"
            onClick={() => setConfirming(false)}
            className="text-[var(--muted)] hover:text-[var(--text-strong)] cursor-pointer"
          >
            Cancel
          </button>
        </span>
      ) : (
        <button
          type="button"
          onClick={() => setConfirming(true)}
          className="rounded border border-[var(--border)] bg-[var(--bg)] px-2 py-1 font-mono text-[10px] text-[var(--muted)] hover:border-red-500/50 hover:text-red-500 cursor-pointer"
          title="Tombstone this memory (GDPR / DPDP right to be forgotten)"
        >
          Forget
        </button>
      )}
    </div>
  );
}
