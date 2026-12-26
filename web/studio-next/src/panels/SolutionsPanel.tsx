import { useCallback, useEffect, useRef, useState } from "react";
import {
  FileCheck2,
  GitCompareArrows,
  Scale,
  ShieldAlert,
  FlaskConical,
  RefreshCw,
  TerminalSquare,
  SearchCode,
} from "lucide-react";
import { apiGet } from "@/lib/api";
import { cn } from "@/lib/utils";
import { AsOfDatePicker } from "@/components/AsOfDatePicker";

type VerticalId = "compliance" | "decisions" | "legal" | "guard" | "research";

interface VerticalMeta {
  id: VerticalId;
  label: string;
  nicheTag: string;
  typeName: string;
  description: string;
  icon: typeof FileCheck2;
  color: string;
  sampleQueries: { label: string; query: string }[];
}

const VERTICALS: VerticalMeta[] = [
  {
    id: "compliance",
    label: "Compliance Vault",
    nicheTag: "Niche #6",
    typeName: "compliance:policy",
    description: "Audit policies, linked evidence, AS_OF snapshots & GDPR erasure proofs.",
    icon: FileCheck2,
    color: "text-emerald-400",
    sampleQueries: [
      { label: "List policies", query: "MATCH compliance:policy LIMIT 50 RETURN *" },
      { label: "List evidence", query: "MATCH compliance:evidence LIMIT 50 RETURN *" },
      {
        label: "Audit AS_OF snapshot",
        query: 'MATCH compliance:policy AS_OF "2026-06-01" LIMIT 50 RETURN *',
      },
    ],
  },
  {
    id: "decisions",
    label: "Engineering ADRs",
    nicheTag: "Niche #7",
    typeName: "eng:adr",
    description: "Architecture decisions, supersession lineage & contradicting specs.",
    icon: GitCompareArrows,
    color: "text-sky-400",
    sampleQueries: [
      { label: "List ADRs", query: "MATCH eng:adr LIMIT 50 RETURN *" },
      { label: "Accepted ADRs", query: 'MATCH eng:adr WHERE status == "accepted" LIMIT 50 RETURN *' },
      { label: "Historical timeline", query: "MATCH eng:adr HISTORICAL LIMIT 50 RETURN *" },
    ],
  },
  {
    id: "legal",
    label: "Legal Redlines",
    nicheTag: "Niche #8",
    typeName: "legal:clause",
    description: "Contracts, amendments, typed amends/supersedes edges & closing-date reads.",
    icon: Scale,
    color: "text-amber-400",
    sampleQueries: [
      { label: "List clauses", query: "MATCH legal:clause LIMIT 50 RETURN *" },
      {
        label: "Closing-date AS_OF",
        query: 'MATCH legal:clause AS_OF "2026-06-01" LIMIT 50 RETURN *',
      },
    ],
  },
  {
    id: "guard",
    label: "Codebase Guard",
    nicheTag: "Niche #9",
    typeName: "guard:invariant",
    description: "AI coding-agent rules extracted from AGENTS.md / ADRs with conflict detection.",
    icon: ShieldAlert,
    color: "text-rose-400",
    sampleQueries: [
      { label: "List invariants", query: "MATCH guard:invariant LIMIT 50 RETURN *" },
      {
        label: "Blocker rules",
        query: 'MATCH guard:invariant WHERE severity == "blocker" LIMIT 50 RETURN *',
      },
    ],
  },
  {
    id: "research",
    label: "Research Tracker",
    nicheTag: "Niche #10",
    typeName: "research:claim",
    description: "Hypotheses, assay results, confidence scores & overturning evidence.",
    icon: FlaskConical,
    color: "text-purple-400",
    sampleQueries: [
      { label: "List claims", query: "MATCH research:claim LIMIT 50 RETURN *" },
      { label: "Historical beliefs", query: "MATCH research:claim HISTORICAL LIMIT 50 RETURN *" },
    ],
  },
];

interface RecordRow {
  koid?: string;
  version?: number;
  state?: string;
  properties: Record<string, unknown>;
}

function extractRows(payload: unknown): RecordRow[] {
  const raw = Array.isArray(payload)
    ? payload
    : payload && typeof payload === "object" && Array.isArray((payload as { rows?: unknown[] }).rows)
      ? (payload as { rows: unknown[] }).rows
      : [];
  return raw
    .filter((r): r is Record<string, unknown> => !!r && typeof r === "object")
    .map((r) => {
      const props =
        r.properties && typeof r.properties === "object"
          ? (r.properties as Record<string, unknown>)
          : r;
      return {
        koid: typeof r.koid === "string" ? r.koid : undefined,
        version: typeof r.version === "number" ? r.version : undefined,
        state: typeof r.state === "string" ? r.state : undefined,
        properties: props,
      };
    });
}

function previewRow(props: Record<string, unknown>): string {
  const text = Object.entries(props)
    .filter(([k]) => !["koid", "version", "state", "type_name"].includes(k))
    .slice(0, 4)
    .map(([k, v]) => `${k}: ${typeof v === "string" ? v : JSON.stringify(v)}`)
    .join(" · ");
  return text || "(empty object)";
}

interface SolutionsPanelProps {
  tenant: string;
  onInspectKoid: (koid: string) => void;
  onQuery: (query: string) => void;
  onNotify: (kind: "info" | "success" | "error", msg: string) => void;
}

export function SolutionsPanel({
  tenant,
  onInspectKoid,
  onQuery,
  onNotify,
}: SolutionsPanelProps) {
  const [activeId, setActiveId] = useState<VerticalId>("compliance");
  const [asOfDraft, setAsOfDraft] = useState("");
  const [asOf, setAsOf] = useState<string | null>(null);
  const [rows, setRows] = useState<RecordRow[]>([]);
  const [loading, setLoading] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const reqVerRef = useRef(0);

  const meta = VERTICALS.find((v) => v.id === activeId) ?? VERTICALS[0];

  const load = useCallback(async () => {
    const reqId = ++reqVerRef.current;
    setLoading(true);
    setError(null);
    setRows([]);
    try {
      const asOfClause = asOf ? ` AS_OF "${asOf}"` : "";
      const query = `MATCH ${meta.typeName}${asOfClause} LIMIT 50 RETURN *`;
      const params = new URLSearchParams({ query });
      if (tenant) params.set("tenant", tenant);
      const data = await apiGet<unknown>(`/api/aikoql?${params.toString()}`, {
        skipAuthRedirect: true,
      });
      if (reqVerRef.current !== reqId) return;
      setRows(extractRows(data));
    } catch (e) {
      if (reqVerRef.current !== reqId) return;
      const msg = e instanceof Error ? e.message : String(e);
      if (msg.includes("UNKNOWN_ONTOLOGY_CONCEPT")) {
        setRows([]);
        setError(null);
      } else {
        setError(msg);
      }
    } finally {
      if (reqVerRef.current === reqId) setLoading(false);
    }
  }, [meta.typeName, tenant, asOf]);

  useEffect(() => {
    void load();
  }, [load]);

  const Icon = meta.icon;

  return (
    <div className="mx-auto max-w-6xl space-y-5">
      <div className="flex flex-wrap items-start justify-between gap-3">
        <div>
          <h2 className="text-lg font-semibold text-[var(--text-strong)]">
            Vertical Solutions (Niches #6–#10)
          </h2>
          <p className="mt-1 text-xs text-[var(--muted)]">
            Browse domain Knowledge Objects, run time-travel AS_OF snapshots, and jump into Query
            Workbench or Inspector.
          </p>
        </div>
        <button
          type="button"
          onClick={() => void load()}
          disabled={loading}
          className="inline-flex items-center gap-1.5 rounded-lg border border-[var(--border)] bg-[var(--surface)] px-3 py-1.5 text-xs font-medium text-[var(--text)] hover:border-[var(--accent)] disabled:opacity-50 cursor-pointer"
        >
          <RefreshCw className={cn("h-3.5 w-3.5", loading && "animate-spin")} />
          Refresh
        </button>
      </div>

      {/* Niche selector cards */}
      <div className="grid grid-cols-1 gap-2 sm:grid-cols-2 lg:grid-cols-5">
        {VERTICALS.map((v) => {
          const VIcon = v.icon;
          const active = v.id === activeId;
          return (
            <button
              key={v.id}
              type="button"
              onClick={() => {
                ++reqVerRef.current;
                setRows([]);
                setError(null);
                setActiveId(v.id);
              }}
              className={cn(
                "flex flex-col items-start rounded-xl border p-3 text-left transition cursor-pointer",
                active
                  ? "border-[var(--accent)] bg-[var(--surface-elevated)]"
                  : "border-[var(--border)] bg-[var(--surface)] hover:border-[var(--border-strong)]"
              )}
            >
              <div className="flex w-full items-center justify-between">
                <VIcon className={cn("h-4 w-4", v.color)} />
                <span className="font-mono text-[10px] text-[var(--muted)]">{v.nicheTag}</span>
              </div>
              <span className="mt-2 text-xs font-semibold text-[var(--text-strong)]">
                {v.label}
              </span>
              <span className="mt-0.5 font-mono text-[10px] text-[var(--muted)]">
                {v.typeName}
              </span>
            </button>
          );
        })}
      </div>

      {/* AS_OF Date Picker */}
      <AsOfDatePicker
        draft={asOfDraft}
        applied={asOf}
        onDraftChange={setAsOfDraft}
        onApply={(norm) => setAsOf(norm)}
        onReset={() => {
          setAsOfDraft("");
          setAsOf(null);
        }}
        onInvalid={() =>
          onNotify("error", 'Invalid AS_OF timestamp. Pick a date/time in UTC.')
        }
      />

      {/* Active vertical header + starter queries */}
      <div className="rounded-xl border border-[var(--border)] bg-[var(--surface)] p-4">
        <div className="flex flex-wrap items-center justify-between gap-3">
          <div className="flex items-center gap-2.5">
            <Icon className={cn("h-5 w-5", meta.color)} />
            <div>
              <h3 className="text-sm font-semibold text-[var(--text-strong)]">
                {meta.label}{" "}
                <span className="ml-1 font-mono text-[11px] font-normal text-[var(--muted)]">
                  ({meta.typeName})
                </span>
              </h3>
              <p className="text-xs text-[var(--muted)]">{meta.description}</p>
            </div>
          </div>
          <div className="flex flex-wrap gap-1.5">
            {meta.sampleQueries.map((sq) => (
              <button
                key={sq.label}
                type="button"
                onClick={() => {
                  onQuery(sq.query);
                  onNotify("info", `Loaded "${sq.label}" into Query Workbench`);
                }}
                className="inline-flex items-center gap-1 rounded-md border border-[var(--border)] bg-[var(--bg)] px-2.5 py-1 text-[11px] font-medium text-[var(--text)] hover:border-[var(--accent)] cursor-pointer"
              >
                <TerminalSquare className="h-3 w-3 text-[var(--muted)]" />
                {sq.label}
              </button>
            ))}
          </div>
        </div>

        <div className="mt-4">
          {error ? (
            <div className="rounded-lg border border-rose-500/30 bg-rose-500/10 p-3 text-xs text-rose-300">
              {error}
            </div>
          ) : loading ? (
            <p className="py-6 text-center text-xs text-[var(--muted)]">
              Loading {meta.typeName} records…
            </p>
          ) : rows.length === 0 ? (
            <div className="rounded-lg border border-dashed border-[var(--border)] p-6 text-center text-xs text-[var(--muted)]">
              No <code className="font-mono text-[var(--text)]">{meta.typeName}</code> objects
              found for tenant <code className="font-mono text-[var(--text)]">{tenant || "default"}</code>
              {asOf ? ` as of "${asOf}"` : ""}. Use the starter queries above or ingest records via
              the SDK (`ComplianceVault`, `DecisionMemory`, `ContractGraph`, `GuardStore`,
              `ResearchTracker`).
            </div>
          ) : (
            <div className="divide-y divide-[var(--border)] rounded-lg border border-[var(--border)]">
              {rows.map((row, idx) => (
                <div
                  key={row.koid ?? `${meta.typeName}-${idx}`}
                  className="flex flex-wrap items-center justify-between gap-2 px-3 py-2.5 text-xs"
                >
                  <div className="min-w-0 flex-1">
                    <p className="truncate font-medium text-[var(--text-strong)]">
                      {previewRow(row.properties)}
                    </p>
                    <p className="mt-0.5 font-mono text-[10px] text-[var(--muted)]">
                      {row.koid ?? "(no koid)"}
                      {row.version ? ` · v${row.version}` : ""}
                      {row.state ? ` · ${row.state}` : ""}
                    </p>
                  </div>
                  {row.koid && (
                    <button
                      type="button"
                      onClick={() => onInspectKoid(row.koid!)}
                      className="inline-flex items-center gap-1 rounded-md border border-[var(--border)] bg-[var(--bg)] px-2 py-1 text-[11px] font-medium text-[var(--text)] hover:border-[var(--accent)] cursor-pointer"
                    >
                      <SearchCode className="h-3 w-3" />
                      Inspect
                    </button>
                  )}
                </div>
              ))}
            </div>
          )}
        </div>
      </div>
    </div>
  );
}
