import { OntologyGovernance } from "@/panels/GovernanceWorkflows";
import { useCallback, useEffect, useState } from "react";
import * as Tabs from "@radix-ui/react-tabs";
import {
  RefreshCw,
  ShieldCheck,
  AlertCircle,
  Download,
  History,
  Award,
  FileCode2,
  Upload,
  PenSquare,
  RotateCcw,
} from "lucide-react";
import { ApiError, apiGet, apiPost } from "@/lib/api";
import { downloadText } from "@/lib/utils";
import { DataTable } from "@/components/DataTable";
import { OntologyEditor } from "./OntologyEditor";

interface LossEntry {
  path?: string;
  construct?: string;
  disposition?: string;
  reason_code?: string;
  explanation?: string;
}

interface OntologyPanelProps {
  tenant: string;
  onNotify: (kind: "info" | "success" | "error", msg: string) => void;
}

const EXPORT_FORMATS = [
  { id: "odcs_3_1", label: "ODCS v3.1.0", supportsYaml: true },
  { id: "odcs_3_0", label: "ODCS v3.0.0", supportsYaml: true },
  { id: "datahub", label: "DataHub", supportsYaml: false },
  { id: "openmetadata", label: "OpenMetadata", supportsYaml: false },
  { id: "ossie_0_3", label: "OSSIE 0.3", supportsYaml: true },
  { id: "dbt_1_12", label: "dbt 1.12", supportsYaml: false },
  { id: "jsonld", label: "JSON-LD", supportsYaml: false },
  { id: "rdf_turtle", label: "RDF Turtle", supportsYaml: false },
] as const;

export function OntologyPanel({ tenant, onNotify }: OntologyPanelProps) {
  const [raw, setRaw] = useState<unknown>(null);
  const [loading, setLoading] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [validation, setValidation] = useState<unknown>(null);
  const [validating, setValidating] = useState(false);

  const [exportFormat, setExportFormat] = useState<string>("odcs_3_1");
  const [exportSyntax, setExportSyntax] = useState<"json" | "yaml">("yaml");
  const [allowDrop, setAllowDrop] = useState(false);
  const [exporting, setExporting] = useState(false);
  const [exportPreview, setExportPreview] = useState<{
    format: string;
    syntax: string;
    content: string;
    losses: LossEntry[];
  } | null>(null);
  const [exportRefusedLosses, setExportRefusedLosses] = useState<
    LossEntry[] | null
  >(null);

  const [historyRows, setHistoryRows] = useState<Record<string, unknown>[]>([]);
  const [certRows, setCertRows] = useState<Record<string, unknown>[]>([]);
  const [loadingMeta, setLoadingMeta] = useState(false);

  const [importFormat, setImportFormat] = useState<string>("odcs_3_1");
  const [importText, setImportText] = useState("");
  const [importing, setImporting] = useState(false);
  const [importResult, setImportResult] = useState<unknown>(null);

  const selectedFmtMeta =
    EXPORT_FORMATS.find((f) => f.id === exportFormat) ?? EXPORT_FORMATS[0];

  const load = useCallback(async () => {
    setLoading(true);
    setError(null);
    try {
      const qs = tenant ? `?tenant=${encodeURIComponent(tenant)}` : "";
      const res = await apiGet<unknown>(`/api/v1/ontology${qs}`);
      setRaw(res);
    } catch (err) {
      setError(err instanceof Error ? err.message : "Failed to load ontology");
      setRaw(null);
    } finally {
      setLoading(false);
    }
  }, [tenant]);

  const loadHistoryAndCerts = useCallback(async () => {
    setLoadingMeta(true);
    try {
      const body = tenant ? { tenant, limit: 50 } : { limit: 50 };
      const [hRes, cRes] = await Promise.allSettled([
        apiPost<{ data?: Record<string, unknown> }>("/api/v1/ontology/history", body),
        apiPost<{ data?: { certifications?: Record<string, unknown>[] } }>(
          "/api/v1/ontology/certification",
          tenant ? { tenant } : {}
        ),
      ]);
      if (hRes.status === "fulfilled") {
        const d = hRes.value?.data;
        const list =
          (Array.isArray(d?.versions) && d.versions) ||
          (Array.isArray(d?.history) && d.history) ||
          (Array.isArray(d) ? d : []);
        setHistoryRows(list as Record<string, unknown>[]);
      } else {
        setHistoryRows([]);
      }
      if (cRes.status === "fulfilled") {
        const list = cRes.value?.data?.certifications;
        setCertRows(Array.isArray(list) ? list : []);
      } else {
        setCertRows([]);
      }
    } finally {
      setLoadingMeta(false);
    }
  }, [tenant]);

  useEffect(() => {
    setValidation(null);
    setExportPreview(null);
    setExportRefusedLosses(null);
    setImportResult(null);
    load();
    loadHistoryAndCerts();
  }, [tenant, load, loadHistoryAndCerts]);

  const validate = async () => {
    setValidating(true);
    try {
      const res = await apiPost<unknown>(
        "/api/v1/ontology/validate",
        tenant ? { tenant } : {}
      );
      setValidation(res);
      onNotify("success", "Ontology validation completed");
    } catch (err) {
      onNotify(
        "error",
        err instanceof Error ? err.message : "Validation failed"
      );
    } finally {
      setValidating(false);
    }
  };

  const extractLosses = (obj: unknown): LossEntry[] => {
    if (!obj || typeof obj !== "object") return [];
    const report = (obj as Record<string, unknown>).report;
    if (!report || typeof report !== "object") return [];
    const losses = (report as Record<string, unknown>).losses;
    return Array.isArray(losses) ? (losses as LossEntry[]) : [];
  };

  const runExport = async (dropOverride?: boolean) => {
    const drop = dropOverride ?? allowDrop;
    if (dropOverride) setAllowDrop(true);
    setExporting(true);
    setExportRefusedLosses(null);
    try {
      const syntax = selectedFmtMeta.supportsYaml ? exportSyntax : "json";
      const body: Record<string, unknown> = {
        format: exportFormat,
        syntax,
        allow_approximation: true,
        allow_drop: drop,
      };
      if (tenant) body.tenant = tenant;
      const res = await apiPost<Record<string, unknown>>(
        "/api/v1/ontology/interchange/export",
        body
      );
      const payload = (res.data ?? res) as Record<string, unknown>;
      const content =
        typeof payload.document === "string"
          ? payload.document
          : typeof payload.yaml === "string"
            ? payload.yaml
            : typeof payload.text === "string"
              ? payload.text
              : JSON.stringify(payload.document ?? payload, null, 2);
      const losses = extractLosses(payload);
      setExportPreview({ format: exportFormat, syntax, content, losses });
      onNotify(
        "success",
        losses.length > 0
          ? `Exported ${selectedFmtMeta.label} (${syntax}) with ${losses.length} reported loss(es)`
          : `Exported ${selectedFmtMeta.label} (${syntax})`
      );
    } catch (err) {
      if (err instanceof ApiError && err.status === 422) {
        const losses = extractLosses(err.body);
        if (losses.length > 0) {
          setExportPreview(null);
          setExportRefusedLosses(losses);
          onNotify(
            "error",
            `${selectedFmtMeta.label} export would drop ${losses.length} field(s) — review below or enable "Allow drop"`
          );
          return;
        }
      }
      onNotify(
        "error",
        err instanceof Error ? err.message : "Interchange export failed"
      );
    } finally {
      setExporting(false);
    }
  };

  const runImport = async () => {
    const text = importText.trim();
    if (!text) return;
    setImporting(true);
    setImportResult(null);
    try {
      const body: Record<string, unknown> = {
        format: importFormat,
        document: text,
        dry_run: true,
        allow_approximation: true,
      };
      if (tenant) body.tenant = tenant;
      const res = await apiPost<unknown>(
        "/api/v1/ontology/interchange/import",
        body
      );
      setImportResult(res);
      onNotify("success", `Import preview ready (${importFormat})`);
    } catch (err) {
      onNotify(
        "error",
        err instanceof Error ? err.message : "Interchange import failed"
      );
    } finally {
      setImporting(false);
    }
  };

  const payload =
    raw && typeof raw === "object"
      ? ((raw as Record<string, unknown>).data ?? raw)
      : raw;
  const obj =
    payload && typeof payload === "object"
      ? (payload as Record<string, unknown>)
      : {};
  const ontology =
    obj.ontology && typeof obj.ontology === "object"
      ? (obj.ontology as Record<string, unknown>)
      : obj;
  const ontologyProps =
    ontology.properties &&
    typeof ontology.properties === "object" &&
    !Array.isArray(ontology.properties)
      ? (ontology.properties as Record<string, unknown>)
      : ontology;

  const classes = Array.isArray(ontologyProps.classes)
    ? (ontologyProps.classes as Record<string, unknown>[])
    : Array.isArray(ontology.classes)
    ? (ontology.classes as Record<string, unknown>[])
    : [];
  const relationships = Array.isArray(ontologyProps.relationships)
    ? (ontologyProps.relationships as Record<string, unknown>[])
    : Array.isArray(ontology.relationships)
    ? (ontology.relationships as Record<string, unknown>[])
    : [];

  const [rollingBack, setRollingBack] = useState<number | null>(null);

  const activeVersion =
    typeof ontology.version === "number" ? ontology.version : null;
  const activeKoid =
    typeof ontology.koid === "string"
      ? ontology.koid
      : typeof obj.koid === "string"
        ? obj.koid
        : null;
  const activeSource =
    typeof obj.source === "string"
      ? obj.source
      : typeof ontology.source === "string"
        ? ontology.source
        : null;

  const [pendingRollback, setPendingRollback] = useState<number | null>(null);

  const rollbackTo = async (toVersion: number) => {
    if (activeVersion === null) return;
    setPendingRollback(null);
    setRollingBack(toVersion);
    try {
      const body: Record<string, unknown> = {
        to_version: toVersion,
        expected_version: activeVersion,
        rationale: `Rollback to v${toVersion} from Studio Next`,
      };
      if (tenant) body.tenant = tenant;
      await apiPost("/api/v1/ontology/rollback", body);
      onNotify("success", `Rolled back to ontology v${toVersion}`);
      await Promise.all([load(), loadHistoryAndCerts()]);
    } catch (err) {
      onNotify(
        "error",
        err instanceof Error ? err.message : "Rollback failed"
      );
    } finally {
      setRollingBack(null);
    }
  };

  const noActiveOntology =
    raw !== null &&
    typeof obj === "object" &&
    "active" in obj &&
    obj.active === null;

  return (
    <div className="space-y-4">
      <div className="flex flex-wrap items-center justify-between gap-3">
        <div>
          <h2 className="text-base font-semibold text-[var(--text-strong)]">
            Ontology Studio
          </h2>
          <p className="text-xs text-[var(--muted)]">
            Active ontology, validation, ODCS / DataHub / OpenMetadata
            interchange, version history, and certifications.
          </p>
        </div>
        <div className="flex flex-wrap items-center gap-2">
          <button
            type="button"
            onClick={validate}
            disabled={validating}
            className="inline-flex items-center gap-1.5 rounded-md border border-[var(--border)] bg-[var(--surface-elevated)] px-3 py-1.5 text-xs font-medium text-[var(--text)] hover:border-[var(--border-strong)] hover:text-[var(--text-strong)] cursor-pointer disabled:opacity-50"
          >
            <ShieldCheck className="h-3.5 w-3.5 text-[var(--green)]" />
            {validating ? "Validating..." : "Validate"}
          </button>
          {raw !== null && (
            <button
              type="button"
              onClick={() =>
                downloadText(
                  `ontology${tenant ? `-${tenant}` : ""}.json`,
                  JSON.stringify(raw, null, 2),
                  "application/json"
                )
              }
              className="inline-flex items-center gap-1.5 rounded-md border border-[var(--border)] bg-[var(--surface-elevated)] px-3 py-1.5 text-xs font-medium text-[var(--text)] hover:border-[var(--border-strong)] hover:text-[var(--text-strong)] cursor-pointer"
            >
              <Download className="h-3.5 w-3.5" /> Raw JSON
            </button>
          )}
          <button
            type="button"
            onClick={() => {
              load();
              loadHistoryAndCerts();
            }}
            disabled={loading || loadingMeta}
            className="inline-flex items-center gap-1.5 rounded-md bg-[var(--accent)] px-3 py-1.5 text-xs font-semibold text-[var(--on-accent)] hover:bg-[var(--accent-hover)] cursor-pointer disabled:opacity-50"
          >
            <RefreshCw
              className={`h-3.5 w-3.5 ${loading ? "animate-spin" : ""}`}
            />
            Refresh
          </button>
        </div>
      </div>

      <OntologyGovernance tenant={tenant} onChanged={() => { void load(); void loadHistoryAndCerts(); }} />

      {/* Interchange Export Bar */}
      <div className="flex flex-wrap items-center gap-2 rounded-xl border border-[var(--border)] bg-[var(--surface)] px-3.5 py-2.5">
        <FileCode2 className="h-4 w-4 text-[var(--purple)] shrink-0" />
        <span className="text-xs font-semibold text-[var(--text-strong)]">
          Interchange Export
        </span>
        <select
          aria-label="Export format"
          value={exportFormat}
          onChange={(e) => {
            const next = e.target.value;
            setExportFormat(next);
            setExportPreview(null);
            setExportRefusedLosses(null);
            const meta = EXPORT_FORMATS.find((f) => f.id === next);
            if (!meta?.supportsYaml) setExportSyntax("json");
          }}
          className="rounded-md border border-[var(--border)] bg-[var(--bg)] px-2.5 py-1 text-xs text-[var(--text-strong)]"
        >
          {EXPORT_FORMATS.map((f) => (
            <option key={f.id} value={f.id}>
              {f.label}
            </option>
          ))}
        </select>
        {selectedFmtMeta.supportsYaml && (
          <select
            aria-label="Export syntax"
            value={exportSyntax}
            onChange={(e) => {
              setExportSyntax(e.target.value === "yaml" ? "yaml" : "json");
              setExportPreview(null);
              setExportRefusedLosses(null);
            }}
            className="rounded-md border border-[var(--border)] bg-[var(--bg)] px-2 py-1 text-xs text-[var(--text-strong)]"
          >
            <option value="yaml">YAML</option>
            <option value="json">JSON</option>
          </select>
        )}
        <label className="inline-flex items-center gap-1.5 text-xs text-[var(--muted)] cursor-pointer select-none">
          <input
            type="checkbox"
            checked={allowDrop}
            onChange={(e) => setAllowDrop(e.target.checked)}
            className="h-3.5 w-3.5 rounded border-[var(--border)] accent-[var(--purple)]"
          />
          Allow drop
        </label>
        <button
          type="button"
          onClick={() => void runExport()}
          disabled={exporting}
          className="rounded-md bg-[var(--purple-soft)] px-3 py-1 text-xs font-semibold text-[var(--purple)] hover:opacity-90 cursor-pointer disabled:opacity-50"
        >
          {exporting ? "Exporting..." : "Preview Export"}
        </button>
      </div>

      {exportRefusedLosses && (
        <div className="rounded-xl border border-amber-500/40 bg-amber-500/10 p-3.5 text-xs space-y-2.5">
          <div className="flex flex-wrap items-center justify-between gap-2">
            <div className="flex items-center gap-1.5 font-semibold text-amber-800 dark:text-amber-300">
              <AlertCircle className="h-4 w-4 shrink-0" />
              <span>
                {selectedFmtMeta.label} export would drop{" "}
                {exportRefusedLosses.length} unmapped field
                {exportRefusedLosses.length === 1 ? "" : "s"}
              </span>
            </div>
            <div className="flex items-center gap-2">
              <button
                type="button"
                disabled={exporting}
                onClick={() => void runExport(true)}
                className="rounded-md bg-amber-600 px-2.5 py-1 text-[11px] font-semibold text-white hover:bg-amber-700 cursor-pointer disabled:opacity-50"
              >
                Export anyway (allow drop)
              </button>
              <button
                type="button"
                onClick={() => setExportRefusedLosses(null)}
                className="text-[11px] text-[var(--muted)] hover:text-[var(--text-strong)] cursor-pointer"
              >
                Dismiss
              </button>
            </div>
          </div>
          <ul className="max-h-40 overflow-auto space-y-1 rounded-md border border-amber-500/25 bg-[var(--bg)] p-2.5 font-mono text-[11px] text-[var(--text)]">
            {exportRefusedLosses.map((loss, idx) => (
              <li key={`${loss.path ?? idx}-${idx}`} className="break-words">
                <span className="font-semibold text-amber-700 dark:text-amber-300">
                  {loss.path ?? loss.construct ?? "field"}
                </span>
                {loss.explanation ? ` — ${loss.explanation}` : ""}
              </li>
            ))}
          </ul>
        </div>
      )}

      {exportPreview && (
        <div className="overflow-hidden rounded-xl border border-[var(--purple)]/40 bg-[var(--surface)]">
          <div className="flex items-center justify-between border-b border-[var(--border)] px-3.5 py-2">
            <span className="text-xs font-semibold text-[var(--purple)]">
              {exportPreview.format} ({exportPreview.syntax})
            </span>
            <div className="flex items-center gap-2">
              <button
                type="button"
                onClick={() =>
                  downloadText(
                    `ontology-${exportPreview.format}.${exportPreview.syntax}`,
                    exportPreview.content,
                    exportPreview.syntax === "yaml"
                      ? "application/yaml"
                      : "application/json"
                  )
                }
                className="inline-flex items-center gap-1 text-xs text-[var(--accent)] hover:underline cursor-pointer"
              >
                <Download className="h-3 w-3" /> Download
              </button>
              <button
                type="button"
                onClick={() => setExportPreview(null)}
                className="text-xs text-[var(--muted)] hover:text-[var(--text-strong)] cursor-pointer"
              >
                Close
              </button>
            </div>
          </div>
          {exportPreview.losses.length > 0 && (
            <details className="border-b border-[var(--border)] bg-amber-500/10 px-3.5 py-1.5 text-[11px] text-amber-800 dark:text-amber-300">
              <summary className="cursor-pointer font-medium">
                {exportPreview.losses.length} field
                {exportPreview.losses.length === 1 ? "" : "s"} dropped /
                approximated in this export
              </summary>
              <ul className="mt-1.5 max-h-32 overflow-auto space-y-0.5 pb-1 font-mono text-[10px]">
                {exportPreview.losses.map((loss, idx) => (
                  <li key={`${loss.path ?? idx}-${idx}`} className="break-words">
                    {loss.path ?? loss.construct ?? "field"}
                    {loss.explanation ? ` — ${loss.explanation}` : ""}
                  </li>
                ))}
              </ul>
            </details>
          )}
          <pre className="max-h-72 overflow-auto bg-[var(--bg)] p-3.5 font-mono text-xs text-[var(--text)]">
            {exportPreview.content}
          </pre>
        </div>
      )}

      {noActiveOntology && (
        <div className="rounded-xl border border-dashed border-[var(--amber)]/50 bg-[var(--amber-soft)] px-4 py-3 text-xs text-[var(--amber)]">
          No active ontology is published for{" "}
          <strong>{tenant ? `tenant "${tenant}"` : "the default scope"}</strong>{" "}
          yet. Use the <strong>Import</strong> tab to preview an ODCS / DataHub
          / OpenMetadata contract, or switch tenants in the top header.
        </div>
      )}

      {error && (
        <div
          role="alert"
          className="flex items-start gap-2 rounded-lg border border-[var(--red)]/40 bg-[var(--red-soft)] px-3.5 py-2.5 text-xs text-[var(--red)]"
        >
          <AlertCircle className="mt-0.5 h-4 w-4 shrink-0" />
          <span>{error}</span>
        </div>
      )}

      {validation !== null && (() => {
        const vRoot =
          validation && typeof validation === "object"
            ? ((validation as Record<string, unknown>).data ?? validation)
            : validation;
        const vObj =
          vRoot && typeof vRoot === "object"
            ? (vRoot as Record<string, unknown>)
            : {};
        const health =
          vObj.health && typeof vObj.health === "object"
            ? (vObj.health as {
                overall_score?: number;
                grade?: string;
                pillars?: {
                  documentation?: number;
                  mapping?: number;
                  governance?: number;
                  schema_rigor?: number;
                };
                unmapped_classes?: string[];
                issues?: {
                  severity?: string;
                  code?: string;
                  element?: string;
                  message?: string;
                }[];
              })
            : null;
        const gradeColor =
          health?.grade === "A"
            ? "bg-[var(--green-soft)] text-[var(--green)]"
            : health?.grade === "B"
              ? "bg-[var(--accent-soft)] text-[var(--accent)]"
              : health?.grade === "C"
                ? "bg-[var(--amber-soft)] text-[var(--amber)]"
                : "bg-[var(--red-soft)] text-[var(--red)]";
        const pillars = [
          { label: "Documentation", value: health?.pillars?.documentation ?? 0, max: 25 },
          { label: "Table Connections", value: health?.pillars?.mapping ?? 0, max: 30 },
          { label: "Governance & Safety", value: health?.pillars?.governance ?? 0, max: 25 },
          { label: "Schema Strictness", value: health?.pillars?.schema_rigor ?? 0, max: 20 },
        ];
        return (
          <div className="space-y-3">
            {health && typeof health.overall_score === "number" && (
              <div className="rounded-xl border border-[var(--border-strong)] bg-[var(--surface)] p-4 space-y-4">
                <div className="flex flex-wrap items-center justify-between gap-3">
                  <div className="flex items-center gap-3">
                    <span
                      className={`inline-flex h-11 w-11 items-center justify-center rounded-xl text-lg font-bold ${gradeColor}`}
                    >
                      {health.grade ?? "?"}
                    </span>
                    <div>
                      <div className="text-sm font-semibold text-[var(--text-strong)]">
                        Ontology Health Score: {health.overall_score} / 100
                      </div>
                      <div className="text-[11px] text-[var(--muted)]">
                        Higher is better • {(health.issues ?? []).length} issue(s) found
                      </div>
                    </div>
                  </div>
                  <button
                    type="button"
                    onClick={() => setValidation(null)}
                    className="text-xs text-[var(--muted)] hover:text-[var(--text-strong)] cursor-pointer"
                  >
                    Dismiss
                  </button>
                </div>

                <div className="grid grid-cols-1 gap-3 sm:grid-cols-2 lg:grid-cols-4">
                  {pillars.map((p) => {
                    const pct = Math.max(0, Math.min(100, Math.round((p.value / p.max) * 100)));
                    return (
                      <div
                        key={p.label}
                        className="rounded-lg border border-[var(--border)] bg-[var(--bg)] p-2.5"
                      >
                        <div className="flex items-center justify-between text-[11px]">
                          <span className="font-medium text-[var(--text)]">{p.label}</span>
                          <span className="font-mono font-semibold text-[var(--text-strong)]">
                            {p.value}/{p.max}
                          </span>
                        </div>
                        <div className="mt-1.5 h-1.5 w-full overflow-hidden rounded-full bg-[var(--surface-elevated)]">
                          <div
                            className="h-full rounded-full bg-[var(--accent)] transition-all"
                            style={{ width: `${pct}%` }}
                          />
                        </div>
                      </div>
                    );
                  })}
                </div>

                {Array.isArray(health.unmapped_classes) &&
                  health.unmapped_classes.length > 0 && (
                    <div className="flex flex-wrap items-center gap-1.5 text-[11px]">
                      <span className="font-medium text-[var(--amber)]">
                        Unmapped concepts:
                      </span>
                      {health.unmapped_classes.map((c) => (
                        <code
                          key={c}
                          className="rounded bg-[var(--amber-soft)] px-1.5 py-0.5 font-mono text-[var(--amber)]"
                        >
                          {c}
                        </code>
                      ))}
                    </div>
                  )}

                {Array.isArray(health.issues) && health.issues.length > 0 && (
                  <details className="rounded-lg border border-[var(--border)] bg-[var(--bg)]">
                    <summary className="cursor-pointer px-3 py-2 text-[11px] font-medium text-[var(--text)]">
                      View {health.issues.length} health issue(s)
                    </summary>
                    <ul className="divide-y divide-[var(--border)] border-t border-[var(--border)] text-[11px]">
                      {health.issues.slice(0, 25).map((iss, i) => (
                        <li key={`${iss.code}-${iss.element}-${i}`} className="flex items-start gap-2 px-3 py-1.5">
                          <span className="font-mono text-[10px] uppercase text-[var(--muted)] shrink-0">
                            {iss.severity ?? "info"}
                          </span>
                          <span className="font-mono text-[var(--accent)] shrink-0">
                            {iss.code}
                          </span>
                          <span className="text-[var(--text)]">{iss.message}</span>
                        </li>
                      ))}
                    </ul>
                  </details>
                )}
              </div>
            )}

            <div className="overflow-hidden rounded-xl border border-[var(--green)]/30 bg-[var(--surface)]">
              <div className="flex items-center justify-between border-b border-[var(--border)] px-3.5 py-2">
                <span className="text-xs font-semibold text-[var(--green)]">
                  Validation report (raw JSON)
                </span>
                {!health && (
                  <button
                    type="button"
                    onClick={() => setValidation(null)}
                    className="text-xs text-[var(--muted)] hover:text-[var(--text-strong)] cursor-pointer"
                  >
                    Dismiss
                  </button>
                )}
              </div>
              <pre className="max-h-56 overflow-auto bg-[var(--bg)] p-3 font-mono text-xs text-[var(--text)]">
                {JSON.stringify(validation, null, 2)}
              </pre>
            </div>
          </div>
        );
      })()}

      <div className="grid grid-cols-2 gap-3 sm:grid-cols-4">
        <div className="rounded-xl border border-[var(--border)] bg-[var(--surface)] p-3.5">
          <div className="text-[11px] uppercase tracking-wider text-[var(--muted)]">
            Classes
          </div>
          <div className="mt-1 text-2xl font-semibold text-[var(--text-strong)]">
            {classes.length}
          </div>
        </div>
        <div className="rounded-xl border border-[var(--border)] bg-[var(--surface)] p-3.5">
          <div className="text-[11px] uppercase tracking-wider text-[var(--muted)]">
            Relationships
          </div>
          <div className="mt-1 text-2xl font-semibold text-[var(--text-strong)]">
            {relationships.length}
          </div>
        </div>
        <div className="rounded-xl border border-[var(--border)] bg-[var(--surface)] p-3.5">
          <div className="text-[11px] uppercase tracking-wider text-[var(--muted)]">
            Versions
          </div>
          <div className="mt-1 text-2xl font-semibold text-[var(--text-strong)]">
            {historyRows.length}
          </div>
        </div>
        <div className="rounded-xl border border-[var(--border)] bg-[var(--surface)] p-3.5">
          <div className="text-[11px] uppercase tracking-wider text-[var(--muted)]">
            Version
          </div>
          <div className="mt-1 truncate font-mono text-sm font-semibold text-[var(--accent)]">
            {ontology.version !== undefined ? String(ontology.version) : "—"}
          </div>
        </div>
      </div>

      <Tabs.Root defaultValue="editor" className="space-y-3">
        <Tabs.List className="flex flex-wrap gap-1 border-b border-[var(--border)]">
          {[
            { value: "editor", label: "Editor", icon: PenSquare },
            { value: "classes", label: `Classes (${classes.length})` },
            {
              value: "relationships",
              label: `Relationships (${relationships.length})`,
            },
            {
              value: "history",
              label: `History (${historyRows.length})`,
              icon: History,
            },
            {
              value: "certifications",
              label: `Certifications (${certRows.length})`,
              icon: Award,
            },
            { value: "import", label: "Import", icon: Upload },
            { value: "raw", label: "Raw JSON" },
          ].map((tab) => {
            const Icon = "icon" in tab ? tab.icon : undefined;
            return (
              <Tabs.Trigger
                key={tab.value}
                value={tab.value}
                className="inline-flex items-center gap-1.5 border-b-2 border-transparent px-3 py-2 text-xs font-medium text-[var(--muted)] data-[state=active]:border-[var(--accent)] data-[state=active]:text-[var(--text-strong)] cursor-pointer"
              >
                {Icon && <Icon className="h-3.5 w-3.5" />}
                {tab.label}
              </Tabs.Trigger>
            );
          })}
        </Tabs.List>

        <Tabs.Content value="editor">
          <OntologyEditor
            tenant={tenant}
            activeVersion={activeVersion}
            activeKoid={activeKoid}
            activeSource={activeSource}
            ontologyProps={ontologyProps}
            onPublished={() => {
              void load();
              void loadHistoryAndCerts();
            }}
            onNotify={onNotify}
          />
        </Tabs.Content>

        <Tabs.Content value="classes">
          <DataTable
            rows={classes}
            exportName="ontology-classes"
            emptyMessage="No classes defined in the active ontology."
            onNotify={onNotify}
          />
        </Tabs.Content>

        <Tabs.Content value="relationships">
          <DataTable
            rows={relationships}
            exportName="ontology-relationships"
            emptyMessage="No relationships defined in the active ontology."
            onNotify={onNotify}
          />
        </Tabs.Content>

        <Tabs.Content value="history" className="space-y-3">
          {activeVersion !== null && historyRows.length > 1 && (
            <div className="flex flex-wrap items-center gap-2 rounded-xl border border-[var(--border)] bg-[var(--surface)] px-3.5 py-2.5 text-xs">
              <RotateCcw className="h-3.5 w-3.5 text-[var(--muted)]" />
              <span className="font-medium text-[var(--text)]">Quick rollback:</span>
              {historyRows
                .map((r) => (typeof r.version === "number" ? r.version : null))
                .filter((v): v is number => v !== null && v !== activeVersion)
                .slice(0, 6)
                .map((v) =>
                  pendingRollback === v ? (
                    <span
                      key={v}
                      className="inline-flex items-center gap-1.5 rounded-md border border-amber-500/45 bg-amber-500/10 px-2 py-1"
                    >
                      <span className="font-mono text-[11px] text-amber-500">
                        Reinstate v{v}?
                      </span>
                      <button
                        type="button"
                        disabled={rollingBack !== null}
                        onClick={() => void rollbackTo(v)}
                        className="rounded bg-amber-500 px-2 py-0.5 text-[10px] font-semibold text-black hover:bg-amber-400 cursor-pointer"
                      >
                        Confirm
                      </button>
                      <button
                        type="button"
                        onClick={() => setPendingRollback(null)}
                        className="rounded border border-[var(--border)] px-1.5 py-0.5 text-[10px] text-[var(--muted)] hover:text-[var(--text-strong)] cursor-pointer"
                      >
                        Cancel
                      </button>
                    </span>
                  ) : (
                    <button
                      key={v}
                      type="button"
                      disabled={rollingBack !== null}
                      onClick={() => setPendingRollback(v)}
                      className="rounded-md border border-[var(--border)] bg-[var(--bg)] px-2.5 py-1 font-mono text-[11px] text-[var(--text-strong)] hover:border-[var(--accent)] disabled:opacity-45 cursor-pointer"
                    >
                      {rollingBack === v ? `Restoring v${v}...` : `Restore v${v}`}
                    </button>
                  )
                )}
            </div>
          )}
          <DataTable
            rows={historyRows}
            exportName="ontology-history"
            emptyMessage="No ontology version history recorded yet."
            onNotify={onNotify}
          />
        </Tabs.Content>

        <Tabs.Content value="certifications">
          <DataTable
            rows={certRows}
            exportName="ontology-certifications"
            emptyMessage="No ontology certifications found."
            onNotify={onNotify}
          />
        </Tabs.Content>

        <Tabs.Content value="import" className="space-y-3">
          <div className="rounded-xl border border-[var(--border)] bg-[var(--surface)] p-4 space-y-3">
            <div className="flex flex-wrap items-center justify-between gap-2">
              <div className="flex items-center gap-2">
                <span className="text-xs font-semibold text-[var(--text-strong)]">
                  Source Format
                </span>
                <select
                  aria-label="Import format"
                  value={importFormat}
                  onChange={(e) => setImportFormat(e.target.value)}
                  className="rounded-md border border-[var(--border)] bg-[var(--bg)] px-2.5 py-1 text-xs text-[var(--text-strong)]"
                >
                  {EXPORT_FORMATS.map((f) => (
                    <option key={f.id} value={f.id}>
                      {f.label}
                    </option>
                  ))}
                </select>
              </div>
              <button
                type="button"
                disabled={importing || !importText.trim()}
                onClick={runImport}
                className="inline-flex items-center gap-1.5 rounded-md bg-[var(--accent)] px-3 py-1.5 text-xs font-semibold text-[var(--on-accent)] hover:bg-[var(--accent-hover)] cursor-pointer disabled:opacity-50"
              >
                <Upload className="h-3.5 w-3.5" />
                {importing ? "Previewing..." : "Preview Import (dry run)"}
              </button>
            </div>
            <textarea
              value={importText}
              onChange={(e) => setImportText(e.target.value)}
              rows={8}
              spellCheck={false}
              placeholder="Paste ODCS v3.1/v3.0/v2.2, DataHub, OpenMetadata, OSSIE, dbt, JSON-LD, or RDF Turtle document..."
              className="w-full rounded-lg border border-[var(--border)] bg-[var(--bg)] p-3 font-mono text-xs text-[var(--text-strong)] placeholder:text-[var(--muted)] focus:border-[var(--accent)] focus:outline-none"
            />
          </div>
          {importResult !== null && (
            <div className="overflow-hidden rounded-xl border border-[var(--green)]/30 bg-[var(--surface)]">
              <div className="border-b border-[var(--border)] px-3.5 py-2 text-xs font-semibold text-[var(--green)]">
                Import preview result
              </div>
              <pre className="max-h-72 overflow-auto bg-[var(--bg)] p-3.5 font-mono text-xs text-[var(--text)]">
                {JSON.stringify(importResult, null, 2)}
              </pre>
            </div>
          )}
        </Tabs.Content>

        <Tabs.Content value="raw">
          <pre className="max-h-[520px] overflow-auto rounded-xl border border-[var(--border)] bg-[var(--surface)] p-4 font-mono text-xs text-[var(--text)]">
            {raw ? JSON.stringify(raw, null, 2) : "No ontology loaded."}
          </pre>
        </Tabs.Content>
      </Tabs.Root>
    </div>
  );
}
