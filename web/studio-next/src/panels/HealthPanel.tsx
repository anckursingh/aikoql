import { useCallback, useEffect, useRef, useState } from "react";
import { Activity, RefreshCw, CheckCircle2, AlertTriangle } from "lucide-react";
import { ApiError, apiGet } from "@/lib/api";

type FabricStatus = "checking" | "ok" | "unconfigured" | "down";

export function HealthPanel({ tenant }: { tenant?: string }) {
  const [live, setLive] = useState<boolean | null>(null);
  const [ready, setReady] = useState<boolean | null>(null);
  const [fabricStatus, setFabricStatus] = useState<FabricStatus>("checking");
  const [metrics, setMetrics] = useState<unknown>(null);
  const [backups, setBackups] = useState<unknown>(null);
  const [compliance, setCompliance] = useState<unknown>(null);
  const [loading, setLoading] = useState(false);
  const reqVerRef = useRef(0);

  const load = useCallback(async () => {
    const ver = ++reqVerRef.current;
    setLoading(true);
    try {
      const fabricHeaders = tenant ? { "X-Aikoql-Tenant": tenant } : undefined;
      const [l, r, f, m, b, c] = await Promise.allSettled([
        apiGet("/livez"),
        apiGet("/readyz"),
        apiGet("/fabric/healthz", {
          skipAuthRedirect: true,
          headers: fabricHeaders,
        }),
        apiGet<{ data?: unknown }>("/api/v1/metrics-info"),
        apiGet<{ data?: unknown }>("/api/v1/backups"),
        apiGet<{ data?: unknown }>("/api/v1/compliance"),
      ]);
      if (ver !== reqVerRef.current) return;
      setLive(l.status === "fulfilled");
      setReady(r.status === "fulfilled");
      if (f.status === "fulfilled") {
        setFabricStatus("ok");
      } else if (f.reason instanceof ApiError && f.reason.status === 503) {
        setFabricStatus("unconfigured");
      } else {
        setFabricStatus("down");
      }
      setMetrics(m.status === "fulfilled" ? m.value.data ?? m.value : null);
      setBackups(b.status === "fulfilled" ? b.value.data ?? b.value : null);
      setCompliance(c.status === "fulfilled" ? c.value.data ?? c.value : null);
    } finally {
      if (ver === reqVerRef.current) setLoading(false);
    }
  }, [tenant]);

  useEffect(() => {
    load();
    return () => {
      reqVerRef.current++;
    };
  }, [load]);

  const StatusCard = ({
    label,
    ok,
  }: {
    label: string;
    ok: boolean | null;
  }) => (
    <div className="rounded-xl border border-[var(--border)] bg-[var(--surface)] p-4">
      <div className="text-[11px] uppercase tracking-wider text-[var(--muted)]">
        {label}
      </div>
      <div className="mt-2 flex items-center gap-2 text-sm font-semibold">
        {ok === null ? (
          <span className="text-[var(--muted)]">Checking...</span>
        ) : ok ? (
          <>
            <CheckCircle2 className="h-4 w-4 text-[var(--green)]" />
            <span className="text-[var(--green)]">Healthy</span>
          </>
        ) : (
          <>
            <AlertTriangle className="h-4 w-4 text-[var(--red)]" />
            <span className="text-[var(--red)]">Unavailable</span>
          </>
        )}
      </div>
    </div>
  );

  return (
    <div className="space-y-4">
      <div className="flex items-center justify-between gap-3">
        <div>
          <h2 className="text-base font-semibold text-[var(--text-strong)]">
            Health &amp; Operations
          </h2>
          <p className="text-xs text-[var(--muted)]">
            Live probe status, runtime metrics, backups, and compliance summary.
          </p>
        </div>
        <button
          type="button"
          onClick={load}
          disabled={loading}
          className="inline-flex items-center gap-1.5 rounded-md border border-[var(--border)] bg-[var(--surface-elevated)] px-3 py-1.5 text-xs font-medium text-[var(--text)] hover:border-[var(--border-strong)] cursor-pointer"
        >
          <RefreshCw className={`h-3.5 w-3.5 ${loading ? "animate-spin" : ""}`} />
          Refresh
        </button>
      </div>

      <div className="grid grid-cols-1 gap-3 sm:grid-cols-2 lg:grid-cols-4">
        <StatusCard label="Liveness (/livez)" ok={live} />
        <StatusCard label="Readiness (/readyz)" ok={ready} />
        <div className="rounded-xl border border-[var(--border)] bg-[var(--surface)] p-4">
          <div className="text-[11px] uppercase tracking-wider text-[var(--muted)]">
            Data Fabric (/fabric/healthz)
          </div>
          <div className="mt-2 flex items-center gap-2 text-sm font-semibold">
            {fabricStatus === "checking" ? (
              <span className="text-[var(--muted)]">Checking...</span>
            ) : fabricStatus === "ok" ? (
              <>
                <CheckCircle2 className="h-4 w-4 text-[var(--green)]" />
                <span className="text-[var(--green)]">Healthy</span>
              </>
            ) : fabricStatus === "unconfigured" ? (
              <span className="text-[var(--muted)]">Not configured</span>
            ) : (
              <>
                <AlertTriangle className="h-4 w-4 text-[var(--red)]" />
                <span className="text-[var(--red)]">Unavailable</span>
              </>
            )}
          </div>
        </div>
        <div className="rounded-xl border border-[var(--border)] bg-[var(--surface)] p-4">
          <div className="text-[11px] uppercase tracking-wider text-[var(--muted)]">
            Studio Surface
          </div>
          <div className="mt-2 flex items-center gap-2 text-sm font-semibold text-[var(--accent)]">
            <Activity className="h-4 w-4" />
            Studio Next (/studio-next)
          </div>
        </div>
      </div>

      {[
        { title: "Metrics Info", data: metrics },
        { title: "Backups", data: backups },
        { title: "Compliance", data: compliance },
      ].map((section) => (
        <div
          key={section.title}
          className="overflow-hidden rounded-xl border border-[var(--border)] bg-[var(--surface)]"
        >
          <div className="border-b border-[var(--border)] px-3.5 py-2 text-xs font-semibold text-[var(--text-strong)]">
            {section.title}
          </div>
          <pre className="max-h-64 overflow-auto bg-[var(--bg)] p-3.5 font-mono text-xs text-[var(--text)]">
            {section.data !== null
              ? JSON.stringify(section.data, null, 2)
              : "No data returned."}
          </pre>
        </div>
      ))}
    </div>
  );
}
