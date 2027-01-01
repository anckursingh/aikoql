import { useEffect, useRef, useState, type FormEvent } from "react";
import { apiGet, apiPost, normalizeRows } from "@/lib/api";
import { DataTable } from "@/components/DataTable";

const input = "w-full rounded-md border border-[var(--border)] bg-[var(--bg)] p-2 text-sm";
const button = "rounded-md border border-[var(--border)] bg-[var(--surface-elevated)] px-3 py-1.5 text-xs font-medium enabled:cursor-pointer disabled:opacity-50";
const card = "space-y-3 rounded-xl border border-[var(--border)] bg-[var(--surface)] p-4";
const maxRuns = 100;
const maxWarmup = 20;
type Row = Record<string, unknown>;
type Tool = "timeline" | "provenance" | "debugger" | "benchmarks" | "profiler" | "providers";
const titles: Record<Tool, string> = {
  timeline: "Timeline",
  provenance: "Provenance",
  debugger: "Program Debugger",
  benchmarks: "Benchmark Center",
  profiler: "Query Profiler",
  providers: "Provider Manager",
};
const listKeys = { debugger: "programs", benchmarks: "benchmarks", providers: "connectors" } as const;

export function WorkbenchTools({ tool, tenant }: { tool: Tool; tenant: string }) {
  const [rows, setRows] = useState<Row[]>([]);
  const [selected, setSelected] = useState("");
  const [result, setResult] = useState<unknown>(null);
  const [table, setTable] = useState<Row[] | null>(null);
  const [message, setMessage] = useState("");
  const [error, setError] = useState("");
  const [busy, setBusy] = useState(false);
  const controller = useRef<AbortController | null>(null);
  const scopeQuery = tenant ? `?tenant=${encodeURIComponent(tenant)}` : "";
  const scope = { tenant: tenant || undefined };
  const entry = rows.find((row) => row.koid === selected);

  async function loadList(signal: AbortSignal) {
    if (!(tool in listKeys)) return;
    const key = listKeys[tool as keyof typeof listKeys];
    const res = await apiGet<{ data?: Record<string, Row[]>; [key: string]: unknown }>(
      `/api/v1/list-${key}${scopeQuery}`, { signal }
    );
    if (!signal.aborted) {
      const current = res.data?.[key] ?? res[key];
      setRows(Array.isArray(current) ? current : []);
    }
  }

  useEffect(() => {
    const initial = new AbortController();
    controller.current = initial;
    loadList(initial.signal).catch((err: Error) => {
      if (!initial.signal.aborted) setError(err.message);
    });
    return () => controller.current?.abort();
  }, [tool, scopeQuery]);

  async function run(task: (signal: AbortSignal) => Promise<void>) {
    if (busy) return;
    controller.current?.abort();
    const next = new AbortController();
    controller.current = next;
    setBusy(true);
    setResult(null);
    setTable(null);
    setMessage("");
    setError("");
    try {
      await task(next.signal);
    } catch (err) {
      if (!next.signal.aborted) setError(err instanceof Error ? err.message : "Request failed");
    } finally {
      if (!next.signal.aborted) setBusy(false);
    }
  }

  function submit(event: FormEvent<HTMLFormElement>, task: (form: FormData, signal: AbortSignal) => Promise<void>) {
    event.preventDefault();
    const data = new FormData(event.currentTarget);
    void run((signal) => task(data, signal));
  }

  async function trace(koid: string, signal: AbortSignal) {
    const res = await apiGet<{ data?: { events?: Row[]; versions?: Row[] } }>(
      `/api/v1/trace/${encodeURIComponent(koid)}${scopeQuery}`, { signal }
    );
    const chain = res.data ?? {};
    const events = chain.events?.length ? chain.events : chain.versions ?? [];
    const versions = new Map((chain.versions ?? []).map((version) => [version.version, version]));
    setTable(events.map((event) => ({
      version: event.version, event: event.kind, actor: event.actor, note: event.note,
      committed_at: formatTime(event.commit_ts), valid_from: formatTime(versions.get(event.version)?.valid_from),
      ...(tool === "provenance" ? { audit_hash: event.audit_hash, confidence: event.confidence } : {}),
    })));
  }

  function runQuery(query: string, signal: AbortSignal) {
    return apiPost("/api/v1/aikoql", { ...scope, query, read_only: true }, { signal });
  }

  async function benchmark(signal: AbortSignal) {
    if (!entry) return;
    const iterations = Number(entry.iterations);
    const warmup = Number(entry.warmup ?? 0);
    if (!Number.isInteger(iterations) || iterations < 1 || iterations > maxRuns ||
        !Number.isInteger(warmup) || warmup < 0 || warmup > maxWarmup) {
      throw new Error(`The browser runner supports 1–${maxRuns} measured iterations and 0–${maxWarmup} warmups.`);
    }
    const query = String(entry.target_query);
    for (let i = 0; i < warmup; i++) await runQuery(query, signal);
    const start = performance.now();
    for (let i = 0; i < iterations; i++) await runQuery(query, signal);
    const milliseconds = performance.now() - start;
    setTable([{
      benchmark: entry.name, iterations, warmup, total_ms: Math.round(milliseconds),
      average_ms: Number((milliseconds / iterations).toFixed(2)),
      ops_per_second: Number((iterations * 1000 / milliseconds).toFixed(2)),
    }]);
    setMessage("Run complete. Timings include the browser round trip.");
  }

  return (
    <div className="space-y-4">
      <h2 className="text-base font-semibold text-[var(--text-strong)]">{titles[tool]}</h2>
      {(tool === "timeline" || tool === "provenance") && (
        <form className={card} onSubmit={(event) => {
          const prove = (event.nativeEvent as SubmitEvent).submitter?.getAttribute("value") === "prove";
          submit(event, async (form, signal) => {
            const koid = String(form.get("koid")).trim();
            if (prove) {
              setResult(await apiGet(`/api/v1/prove${scopeQuery}${scopeQuery ? "&" : "?"}koid=${encodeURIComponent(koid)}`, { signal }));
              return;
            }
            await trace(koid, signal);
          });
        }}>
          <label className="block text-xs">Object KOID<input name="koid" required className={input} /></label>
          <button className={button} disabled={busy}>{tool === "timeline" ? "Load timeline" : "Trace provenance"}</button>
          {tool === "provenance" && <button className={`ml-2 ${button}`} value="prove" disabled={busy}>Prove lineage</button>}
        </form>
      )}
      {tool === "profiler" && <>
        <form className={card} onSubmit={(event) => submit(event, async (form, signal) => {
          const start = performance.now();
          const response = await runQuery(String(form.get("query")), signal);
          const data = normalizeRows(response);
          setTable(data.rows);
          setMessage(`${data.rows.length} rows in ${Math.round(performance.now() - start)} ms including the browser round trip.`);
        })}>
          <label className="block text-xs">Read query<textarea name="query" rows={4} required className={input} /></label>
          <button className={button} disabled={busy}>Profile query</button>
        </form>
        <form className={card} onSubmit={(event) => submit(event, async (form, signal) => {
          setResult(await apiGet(`/api/v1/explain/${encodeURIComponent(String(form.get("koid")).trim())}${scopeQuery}`, { signal }));
        })}>
          <label className="block text-xs">Object KOID<input name="koid" required className={input} /></label>
          <button className={button} disabled={busy}>Explain object</button>
        </form>
      </>}
      {(tool === "debugger" || tool === "benchmarks") && (
        <section className={card}>
          <label className="block text-xs">{tool === "debugger" ? "Stored program" : "Deployed benchmark"}
            <select className={input} value={selected} disabled={busy} onChange={(event) => {
              setSelected(event.target.value); setTable(null); setResult(null); setError(""); setMessage("");
            }}>
              <option value="">Select…</option>
              {rows.map((row) => <option key={String(row.koid)} value={String(row.koid)}>{String(row.name)}</option>)}
            </select>
          </label>
          {entry && <pre className="whitespace-pre-wrap break-words text-xs">{String(entry.body ?? entry.target_query ?? "")}</pre>}
          {tool === "debugger" ? (
            <div className="flex flex-wrap gap-2">
              <button type="button" className={button} disabled={!entry || busy}
                onClick={() => void run((signal) => trace(selected, signal))}>Show version history</button>
              <button type="button" className={button} disabled={!entry || busy} onClick={() => void run(async (signal) => {
                setResult(await apiGet(`/api/v1/get/${encodeURIComponent(selected)}${scopeQuery}`, { signal }));
              })}>Inspect program source</button>
              <button type="button" className={button} disabled={!entry || busy} onClick={() => void run(async (signal) => {
                setResult(await apiPost("/api/v1/traverse", { ...scope, koid: selected, rel_type: "DEPENDS_ON", depth: 1 }, { signal }));
              })}>Show dependencies</button>
              <button type="button" className={button} disabled={!entry || busy} onClick={() => void run(async (signal) => {
                const start = performance.now();
                setResult(await apiPost("/api/v1/execute-program", { ...scope, koid: selected }, { signal }));
                setMessage(`Execution completed in ${Math.round(performance.now() - start)} ms including the browser round trip.`);
              })}>Run program</button>
            </div>
          ) : <button type="button" className={button} disabled={!entry || busy}
            onClick={() => void run(benchmark)}>Run benchmark</button>}
        </section>
      )}
      {tool === "debugger" && (
        <form className={card} onSubmit={(event) => submit(event, async (form, signal) => {
          const response = await apiPost<{ data?: { koid?: string } }>("/api/v1/deploy-program", {
            ...scope, name: String(form.get("name")).trim(), body: String(form.get("body")).trim(), language: "aikoql",
          }, { signal });
          await loadList(signal);
          if (response.data?.koid) setSelected(response.data.koid);
          setMessage("Program deployed.");
        })}>
          <h3 className="text-sm font-semibold">Deploy a program</h3>
          <label className="block text-xs">Program name<input name="name" required className={input} /></label>
          <label className="block text-xs">Program source<textarea name="body" required rows={4} className={input} /></label>
          <button className={button} disabled={busy}>Deploy program</button>
        </form>
      )}
      {tool === "benchmarks" && (
        <form className={card} onSubmit={(event) => submit(event, async (form, signal) => {
          const response = await apiPost<{ data?: { koid?: string } }>("/api/v1/deploy-benchmark", {
            ...scope, name: String(form.get("name")).trim(), target_query: String(form.get("query")).trim(),
            iterations: Number(form.get("iterations")), warmup: Number(form.get("warmup")),
          }, { signal });
          await loadList(signal);
          if (response.data?.koid) setSelected(response.data.koid);
          setMessage("Benchmark deployed.");
        })}>
          <h3 className="text-sm font-semibold">Deploy a benchmark</h3>
          <label className="block text-xs">Benchmark name<input name="name" required className={input} /></label>
          <label className="block text-xs">Target read query<textarea name="query" required className={input} rows={3} /></label>
          <label className="inline-block text-xs">Iterations<input name="iterations" type="number" min={1} max={maxRuns} defaultValue={10} required className={input} /></label>
          <label className="ml-3 inline-block text-xs">Warmup<input name="warmup" type="number" min={0} max={maxWarmup} defaultValue={0} required className={input} /></label>
          <div><button className={button} disabled={busy}>Deploy benchmark</button></div>
        </form>
      )}
      {tool === "providers" && <>
        <DataTable rows={rows} emptyMessage="No deployed connectors." />
        <form className={card} onSubmit={(event) => submit(event, async (form, signal) => {
          await apiPost("/api/v1/deploy-connector", {
            ...scope, name: String(form.get("name")).trim(), plugin: String(form.get("plugin")).trim(),
            config: {},
          }, { signal });
          await loadList(signal);
          setMessage("Connector deployed.");
        })}>
          <h3 className="text-sm font-semibold">Deploy a connector</h3>
          <label className="block text-xs">Connector name<input name="name" required className={input} /></label>
          <label className="block text-xs">Plugin identifier<input name="plugin" required className={input} /></label>
          <button className={button} disabled={busy}>Deploy connector</button>
        </form>
      </>}
      {busy && <p role="status" className="text-sm">Working…</p>}
      {message && <p role="status" className="text-sm">{message}</p>}
      {error && <p role="alert" className="text-sm text-[var(--red)]">{error}</p>}
      {table && <DataTable rows={table} />}
      {result !== null && <pre className={`${card} max-h-96 overflow-auto text-xs`}>{JSON.stringify(result, null, 2)}</pre>}
    </div>
  );
}

function formatTime(value: unknown) {
  return typeof value === "number" && Number.isFinite(value) ? new Date(value).toISOString() : value;
}
