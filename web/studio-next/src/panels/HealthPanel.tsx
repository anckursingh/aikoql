import { useCallback, useEffect, useRef, useState } from "react";
import { Activity, RefreshCw, CheckCircle2, AlertTriangle } from "lucide-react";
import { ApiError, apiGet, apiPost } from "@/lib/api";

type FabricStatus = "checking" | "ok" | "unconfigured" | "down";

export function HealthPanel({ tenant, canBackup }: { tenant?: string; canBackup?: boolean }) {
  const [live, setLive] = useState<boolean | null>(null);
  const [ready, setReady] = useState<boolean | null>(null);
  const [fabricStatus, setFabricStatus] = useState<FabricStatus>("checking");
  const [metrics, setMetrics] = useState<unknown>(null);
  const [backups, setBackups] = useState<unknown>(null);
  const [compliance, setCompliance] = useState<unknown>(null);
  const [loading, setLoading] = useState(false);
  const [backupBusy, setBackupBusy] = useState(false);
  const [backupStatus, setBackupStatus] = useState("");
  const [backupError, setBackupError] = useState("");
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

  const createBackup = async () => {
    setBackupBusy(true);
    setBackupStatus("");
    setBackupError("");
    try {
      await apiPost("/api/v1/backup");
      setBackupStatus("Server backup created.");
      await load();
    } catch (error) {
      setBackupError(error instanceof Error ? error.message : "Could not create backup.");
    } finally {
      setBackupBusy(false);
    }
  };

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

      <LiveMetricsStrip />
      {canBackup && (
        <div className="space-y-2 rounded-xl border border-[var(--border)] bg-[var(--surface)] p-4 text-xs">
          <button type="button" className="rounded border border-[var(--border)] px-3 py-1.5 enabled:cursor-pointer disabled:opacity-50"
            disabled={backupBusy} onClick={createBackup}>
            {backupBusy ? "Creating server backup…" : "Create server backup"}
          </button>
          {backupStatus && <p role="status">{backupStatus}</p>}
          {backupError && <p role="alert">{backupError}</p>}
        </div>
      )}
      <BackupVerifyBar />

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

function LiveMetricsStrip() {
  const [items, setItems] = useState<{ label: string; value: string }[]>([]);

  useEffect(() => {
    let alive = true;
    fetch("/metrics", { credentials: "same-origin" })
      .then((r) => (r.ok ? r.text() : ""))
      .then((txt) => {
        if (!alive || !txt) return;
        const wanted: { match: RegExp; label: string }[] = [
          { match: /^aikoql_queries_total\s+([0-9.eE+-]+)/m, label: "Queries Total" },
          { match: /^aikoql_errors_total\s+([0-9.eE+-]+)/m, label: "Errors Total" },
          { match: /^aikoql_objects_total\s+([0-9.eE+-]+)/m, label: "Objects Stored" },
          { match: /^process_resident_memory_bytes\s+([0-9.eE+-]+)/m, label: "Process RSS" },
        ];
        const out: { label: string; value: string }[] = [];
        for (const w of wanted) {
          const m = txt.match(w.match);
          if (!m) continue;
          const num = Number(m[1]);
          const fmt =
            w.label === "Process RSS"
              ? `${(num / (1024 * 1024)).toFixed(1)} MB`
              : Number.isFinite(num)
                ? num.toLocaleString()
                : m[1];
          out.push({ label: w.label, value: fmt });
        }
        setItems(out);
      })
      .catch(() => {});
    return () => {
      alive = false;
    };
  }, []);

  if (items.length === 0) return null;
  return (
    <div className="grid grid-cols-2 gap-3 sm:grid-cols-4">
      {items.map((it) => (
        <div
          key={it.label}
          className="rounded-xl border border-[var(--border)] bg-[var(--surface)] p-3.5"
        >
          <div className="text-[10px] font-semibold uppercase tracking-wider text-[var(--muted)]">
            {it.label}
          </div>
          <div className="mt-1 font-mono text-lg font-semibold text-[var(--text-strong)]">
            {it.value}
          </div>
        </div>
      ))}
    </div>
  );
}

function BackupVerifyBar() {
  const [path, setPath] = useState("");
  const [busy, setBusy] = useState(false);
  const [result, setResult] = useState<string | null>(null);

  const verify = async () => {
    if (!path.trim()) return;
    setBusy(true);
    setResult(null);
    try {
      const body = await apiPost<{ data?: unknown }>("/api/v1/verify-backup", {
        path: path.trim(),
      });
      setResult(`Verified: ${JSON.stringify(body?.data ?? body)}`);
    } catch (e) {
      setResult(e instanceof Error ? e.message : "Verify failed");
    } finally {
      setBusy(false);
    }
  };

  return (
    <div className="rounded-xl border border-[var(--border)] bg-[var(--surface)] p-3.5 space-y-2">
      <div className="flex flex-wrap items-center gap-2 text-xs">
        <span className="font-semibold text-[var(--text-strong)]">Verify Backup Integrity</span>
        <input
          type="text"
          value={path}
          onChange={(e) => setPath(e.target.value)}
          placeholder="Backup archive path (e.g. /backups/latest.tar.zst)"
          className="flex-1 min-w-[220px] rounded-md border border-[var(--border)] bg-[var(--bg)] px-2.5 py-1 font-mono text-xs text-[var(--text-strong)]"
        />
        <button
          type="button"
          disabled={busy || !path.trim()}
          onClick={() => void verify()}
          className="rounded-md bg-[var(--accent)] px-3 py-1 text-xs font-semibold text-[var(--on-accent)] hover:bg-[var(--accent-hover)] disabled:opacity-45 cursor-pointer"
        >
          {busy ? "Verifying..." : "Verify Backup"}
        </button>
      </div>
      {result && (
        <pre className="max-h-24 overflow-auto rounded bg-[var(--bg)] p-2 font-mono text-[11px] text-[var(--text)]">
          {result}
        </pre>
      )}
    </div>
  );
}
