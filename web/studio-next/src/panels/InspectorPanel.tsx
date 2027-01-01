import { useCallback, useEffect, useState } from "react";
import { Search, AlertCircle, GitCommit, Shield } from "lucide-react";
import { apiGet } from "@/lib/api";

interface InspectorPanelProps {
  tenant: string;
  initialKoid: string;
  onNotify: (kind: "info" | "success" | "error", msg: string) => void;
}

export function InspectorPanel({ tenant, initialKoid, onNotify }: InspectorPanelProps) {
  const [koid, setKoid] = useState(initialKoid);
  const [loading, setLoading] = useState(false);
  const [detail, setDetail] = useState<unknown>(null);
  const [trace, setTrace] = useState<unknown>(null);
  const [proof, setProof] = useState<unknown>(null);
  const [error, setError] = useState<string | null>(null);

  const scope = tenant ? `tenant=${encodeURIComponent(tenant)}` : "";
  const inspect = useCallback(
    async (target: string) => {
      const id = target.trim();
      if (!id) return;
      setLoading(true);
      setError(null);
      setTrace(null);
      setProof(null);
      try {
        const data = await apiGet<unknown>(
          `/api/graph?koid=${encodeURIComponent(id)}&detail=1${scope ? `&${scope}` : ""}`
        );
        setDetail(data);
      } catch (err) {
        setDetail(null);
        setError(err instanceof Error ? err.message : "Lookup failed");
      } finally {
        setLoading(false);
      }
    },
    [scope]
  );

  useEffect(() => {
    if (initialKoid) {
      setKoid(initialKoid);
      inspect(initialKoid);
    }
  }, [initialKoid, inspect]);

  const loadTrace = async () => {
    try {
      const data = await apiGet<unknown>(
        `/api/v1/trace/${encodeURIComponent(koid.trim())}${scope ? `?${scope}` : ""}`
      );
      setTrace(data);
    } catch (err) {
      onNotify("error", err instanceof Error ? err.message : "Trace failed");
    }
  };

  const loadProof = async () => {
    try {
      const data = await apiGet<unknown>(
        `/api/v1/prove?koid=${encodeURIComponent(koid.trim())}${scope ? `&${scope}` : ""}`
      );
      setProof(data);
    } catch (err) {
      onNotify("error", err instanceof Error ? err.message : "Proof failed");
    }
  };

  return (
    <div className="space-y-4">
      <div>
        <h2 className="text-base font-semibold text-[var(--text-strong)]">
          Object Inspector
        </h2>
        <p className="text-xs text-[var(--muted)]">
          Inspect any Knowledge Object by KOID, view provenance trace, and check
          proofs.
        </p>
      </div>

      <form
        onSubmit={(e) => {
          e.preventDefault();
          inspect(koid);
        }}
        className="flex flex-wrap gap-2"
      >
        <div className="relative flex-1 min-w-[240px]">
          <Search className="pointer-events-none absolute left-3 top-1/2 h-4 w-4 -translate-y-1/2 text-[var(--muted)]" />
          <input
            value={koid}
            onChange={(e) => setKoid(e.target.value)}
            placeholder="Paste KOID (hex)..."
            className="w-full rounded-lg border border-[var(--border)] bg-[var(--surface)] py-2 pl-9 pr-3 font-mono text-sm text-[var(--text-strong)] placeholder:text-[var(--muted)] focus:border-[var(--accent)] focus:outline-none"
          />
        </div>
        <button
          type="submit"
          disabled={loading}
          className="rounded-lg bg-[var(--accent)] px-4 py-2 text-xs font-semibold text-[var(--on-accent)] hover:bg-[var(--accent-hover)] cursor-pointer disabled:opacity-50"
        >
          {loading ? "Loading..." : "Inspect"}
        </button>
        {detail !== null && (
          <>
            <button
              type="button"
              onClick={loadTrace}
              className="inline-flex items-center gap-1.5 rounded-lg border border-[var(--border)] bg-[var(--surface-elevated)] px-3 py-2 text-xs font-medium text-[var(--text)] hover:border-[var(--border-strong)] cursor-pointer"
            >
              <GitCommit className="h-3.5 w-3.5" /> Trace
            </button>
            <button
              type="button"
              onClick={loadProof}
              className="inline-flex items-center gap-1.5 rounded-lg border border-[var(--border)] bg-[var(--surface-elevated)] px-3 py-2 text-xs font-medium text-[var(--text)] hover:border-[var(--border-strong)] cursor-pointer"
            >
              <Shield className="h-3.5 w-3.5" /> Prove
            </button>
          </>
        )}
      </form>

      {error && (
        <div
          role="alert"
          className="flex items-start gap-2 rounded-lg border border-[var(--red)]/40 bg-[var(--red-soft)] px-3.5 py-2.5 text-xs text-[var(--red)]"
        >
          <AlertCircle className="mt-0.5 h-4 w-4 shrink-0" />
          <span>{error}</span>
        </div>
      )}

      {detail !== null && (
        <div className="overflow-hidden rounded-xl border border-[var(--border)] bg-[var(--surface)]">
          <div className="border-b border-[var(--border)] px-3.5 py-2 text-xs font-semibold text-[var(--text-strong)]">
            Object Detail
          </div>
          <pre className="max-h-[460px] overflow-auto bg-[var(--bg)] p-4 font-mono text-xs text-[var(--text)]">
            {JSON.stringify(detail, null, 2)}
          </pre>
        </div>
      )}

      {trace !== null && (
        <div className="overflow-hidden rounded-xl border border-[var(--border)] bg-[var(--surface)]">
          <div className="border-b border-[var(--border)] px-3.5 py-2 text-xs font-semibold text-[var(--accent)]">
            Provenance Trace
          </div>
          <pre className="max-h-72 overflow-auto bg-[var(--bg)] p-4 font-mono text-xs text-[var(--text)]">
            {JSON.stringify(trace, null, 2)}
          </pre>
        </div>
      )}

      {proof !== null && (
        <div className="overflow-hidden rounded-xl border border-[var(--border)] bg-[var(--surface)]">
          <div className="border-b border-[var(--border)] px-3.5 py-2 text-xs font-semibold text-[var(--green)]">
            Proof
          </div>
          <pre className="max-h-72 overflow-auto bg-[var(--bg)] p-4 font-mono text-xs text-[var(--text)]">
            {JSON.stringify(proof, null, 2)}
          </pre>
        </div>
      )}
    </div>
  );
}
