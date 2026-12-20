import { useCallback, useEffect, useState } from "react";
import * as Tabs from "@radix-ui/react-tabs";
import { RefreshCw, ShieldCheck, AlertCircle, Download } from "lucide-react";
import { apiGet, apiPost } from "@/lib/api";
import { downloadText } from "@/lib/utils";
import { DataTable } from "@/components/DataTable";

interface OntologyPanelProps {
  tenant: string;
  onNotify: (kind: "info" | "success" | "error", msg: string) => void;
}

export function OntologyPanel({ tenant, onNotify }: OntologyPanelProps) {
  const [raw, setRaw] = useState<unknown>(null);
  const [loading, setLoading] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [validation, setValidation] = useState<unknown>(null);
  const [validating, setValidating] = useState(false);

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

  useEffect(() => {
    load();
  }, [load]);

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

  const classes = Array.isArray(ontology.classes)
    ? (ontology.classes as Record<string, unknown>[])
    : [];
  const relationships = Array.isArray(ontology.relationships)
    ? (ontology.relationships as Record<string, unknown>[])
    : [];

  return (
    <div className="space-y-4">
      <div className="flex flex-wrap items-center justify-between gap-3">
        <div>
          <h2 className="text-base font-semibold text-[var(--text-strong)]">
            Ontology Studio
          </h2>
          <p className="text-xs text-[var(--muted)]">
            Active compiler ontology, governance metadata, validation, and JSON
            export.
          </p>
        </div>
        <div className="flex items-center gap-2">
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
              <Download className="h-3.5 w-3.5" /> Export JSON
            </button>
          )}
          <button
            type="button"
            onClick={load}
            disabled={loading}
            className="inline-flex items-center gap-1.5 rounded-md bg-[var(--accent)] px-3 py-1.5 text-xs font-semibold text-[var(--on-accent)] hover:bg-[var(--accent-hover)] cursor-pointer disabled:opacity-50"
          >
            <RefreshCw className={`h-3.5 w-3.5 ${loading ? "animate-spin" : ""}`} />
            Refresh
          </button>
        </div>
      </div>

      {error && (
        <div
          role="alert"
          className="flex items-start gap-2 rounded-lg border border-[var(--red)]/40 bg-[var(--red-soft)] px-3.5 py-2.5 text-xs text-[var(--red)]"
        >
          <AlertCircle className="mt-0.5 h-4 w-4 shrink-0" />
          <span>{error}</span>
        </div>
      )}

      {validation !== null && (
        <div className="overflow-hidden rounded-xl border border-[var(--green)]/30 bg-[var(--surface)]">
          <div className="flex items-center justify-between border-b border-[var(--border)] px-3.5 py-2">
            <span className="text-xs font-semibold text-[var(--green)]">
              Validation report
            </span>
            <button
              type="button"
              onClick={() => setValidation(null)}
              className="text-xs text-[var(--muted)] hover:text-[var(--text-strong)] cursor-pointer"
            >
              Dismiss
            </button>
          </div>
          <pre className="max-h-56 overflow-auto bg-[var(--bg)] p-3 font-mono text-xs text-[var(--text)]">
            {JSON.stringify(validation, null, 2)}
          </pre>
        </div>
      )}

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
            Name
          </div>
          <div className="mt-1 truncate text-sm font-semibold text-[var(--text-strong)]">
            {typeof ontology.name === "string" ? ontology.name : "—"}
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

      <Tabs.Root defaultValue="classes" className="space-y-3">
        <Tabs.List className="flex gap-1 border-b border-[var(--border)]">
          {[
            { value: "classes", label: `Classes (${classes.length})` },
            {
              value: "relationships",
              label: `Relationships (${relationships.length})`,
            },
            { value: "raw", label: "Raw JSON" },
          ].map((tab) => (
            <Tabs.Trigger
              key={tab.value}
              value={tab.value}
              className="border-b-2 border-transparent px-3 py-2 text-xs font-medium text-[var(--muted)] data-[state=active]:border-[var(--accent)] data-[state=active]:text-[var(--text-strong)] cursor-pointer"
            >
              {tab.label}
            </Tabs.Trigger>
          ))}
        </Tabs.List>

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

        <Tabs.Content value="raw">
          <pre className="max-h-[520px] overflow-auto rounded-xl border border-[var(--border)] bg-[var(--surface)] p-4 font-mono text-xs text-[var(--text)]">
            {raw ? JSON.stringify(raw, null, 2) : "No ontology loaded."}
          </pre>
        </Tabs.Content>
      </Tabs.Root>
    </div>
  );
}
