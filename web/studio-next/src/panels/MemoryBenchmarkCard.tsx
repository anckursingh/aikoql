import { ChevronDown } from "lucide-react";

import { useEffect, useState } from "react";

const manifestPath = "/studio-next/agent-memory-benchmark-2026-12-31.json";
const count = new Intl.NumberFormat("en-US");

type Attempt = {
  arm: string;
  case: string;
  attempt: number;
  exit: number;
  seconds: number;
  usage: { input_tokens?: number; cached_input_tokens?: number };
  answer_correct: boolean;
  actual: { sources?: string[] };
  expected: { sources: string[] };
};

type BenchmarkManifest = {
  arms: Record<string, string>;
  attempts: Attempt[];
  questions: { held_out: unknown[] };
  corpus: unknown[];
  client: { model: string };
};

function summarize(manifest: BenchmarkManifest) {
  return Object.entries(manifest.arms).flatMap(([arm, label]) => {
    const complete = new Map<string, Attempt>();
    for (const row of manifest.attempts) {
      if (row.arm !== arm || row.exit !== 0 || row.usage.input_tokens == null) continue;
      const previous = complete.get(row.case);
      if (!previous || row.attempt > previous.attempt) complete.set(row.case, row);
    }
    const rows = [...complete.values()];
    if (!rows.length) return [];
    const elapsed = rows.map(row => row.seconds).sort((a, b) => a - b);
    const midpoint = Math.floor(elapsed.length / 2);
    return [{
      arm,
      label,
      correct: rows.filter(row => row.answer_correct &&
        row.expected.sources.every(source => row.actual.sources?.includes(source))).length,
      input: rows.reduce((sum, row) => sum + (row.usage.input_tokens ?? 0), 0),
      uncached: rows.reduce((sum, row) => sum +
        (row.usage.input_tokens ?? 0) - (row.usage.cached_input_tokens ?? 0), 0),
      elapsed: (elapsed[midpoint] + elapsed[Math.floor((elapsed.length - 1) / 2)]) / 2,
    }];
  });
}

function percentageChange(candidate: number, baseline: number) {
  const change = Math.round((candidate / baseline - 1) * 100);
  if (!change) return "the same number of";
  return `${Math.abs(change)}% ${change < 0 ? "fewer" : "more"}`;
}

export function MemoryBenchmarkCard() {
  const [manifest, setManifest] = useState<BenchmarkManifest>();
  const [unavailable, setUnavailable] = useState(false);
  useEffect(() => {
    const request = new AbortController();
    fetch(manifestPath, { signal: request.signal })
      .then(response => {
        if (!response.ok) throw new Error("Benchmark manifest unavailable");
        return response.json() as Promise<BenchmarkManifest>;
      })
      .then(data => {
        if (!Array.isArray(data.attempts) || !Array.isArray(data.questions?.held_out) ||
            !Array.isArray(data.corpus) || !data.arms || !data.client?.model) {
          throw new Error("Invalid benchmark manifest");
        }
        setManifest(data);
      })
      .catch(() => { if (!request.signal.aborted) setUnavailable(true); });
    return () => request.abort();
  }, []);
  const rows = manifest ? summarize(manifest) : [];
  const sampleSize = manifest?.questions.held_out.length;
  const onDemand = rows.find(row => row.arm === "cloud");
  const prefetch = rows.find(row => row.arm === "cloud_prefetch");
  const markdown = rows.find(row => row.arm === "notes_prefetch");
  return (
    <details className="group min-w-0 rounded-xl border border-[var(--border)] bg-[var(--surface)]">
      <summary className="flex cursor-pointer list-none items-center justify-between gap-3 rounded-xl px-4 py-3 text-left outline-offset-2 focus-visible:outline-2 focus-visible:outline-[var(--accent)] [&::-webkit-details-marker]:hidden">
        <span className="min-w-0 space-y-0.5">
          <span className="block text-sm font-semibold text-[var(--text-strong)]">Cloud memory benchmark</span>
          {onDemand && prefetch && (
            <span className="block text-xs leading-relaxed text-[var(--text)]">
              <strong>{percentageChange(prefetch.input, onDemand.input)} total input tokens</strong> with Cloud prefetch versus on-demand AIKOQL MCP.
            </span>
          )}
          <span className="block text-xs text-[var(--muted)]">
            {sampleSize && `${sampleSize} synthetic questions · `}Codex on AIKOQL Cloud · <time dateTime="2026-12-31">Dec 31, 2026</time>
          </span>
        </span>
        <ChevronDown aria-hidden="true" className="h-4 w-4 shrink-0 text-[var(--muted)] group-open:rotate-180" />
      </summary>

      <div className="space-y-3 border-t border-[var(--border)] px-4 py-3 text-xs leading-relaxed text-[var(--muted)]">
        {unavailable && <p>Benchmark results are unavailable.</p>}
        {manifest && <>
        <p>
          This run used {manifest.corpus.length} synthetic records and fresh Codex sessions (<code>{manifest.client.model}</code>).
          Questions covered current decisions, historical decisions, and when to answer “unknown.”
          Prefetch provides scoped evidence before Codex’s first model call.
        </p>
        <div role="region" aria-label="Benchmark results, scrollable table" tabIndex={0} className="overflow-x-auto rounded-md border border-[var(--border)] focus-visible:outline-2 focus-visible:outline-[var(--accent)]">
          <table className="w-full min-w-[36rem] border-collapse text-[var(--text)]">
            <caption className="sr-only">Codex recall benchmark results</caption>
            <thead className="bg-[var(--surface-elevated)] text-[var(--text-strong)]">
              <tr>
                <th scope="col" className="px-3 py-2 text-left font-semibold">Setup</th>
                {["Correct with sources", "Total input tokens", "Uncached input", "Median time"].map((heading) => (
                  <th key={heading} scope="col" className="px-3 py-2 text-right font-semibold">{heading}</th>
                ))}
              </tr>
            </thead>
            <tbody className="divide-y divide-[var(--border)] tabular-nums">
              {rows.map((row) => (
                <tr key={row.label}>
                  <th scope="row" className="px-3 py-2 text-left font-medium">{row.label}</th>
                  <td className="px-3 py-2 text-right">{row.correct}/{sampleSize}</td>
                  <td className="px-3 py-2 text-right">{count.format(row.input)}</td>
                  <td className="px-3 py-2 text-right">{count.format(row.uncached)}</td>
                  <td className="whitespace-nowrap px-3 py-2 text-right">{row.elapsed.toFixed(2)} s</td>
                </tr>
              ))}
            </tbody>
          </table>
        </div>
        {prefetch && markdown && (
          <p>
            Compared with scoped Markdown prefetch, Cloud prefetch used {percentageChange(prefetch.input, markdown.input)} total input tokens
            and {percentageChange(prefetch.uncached, markdown.uncached)} uncached input tokens.
            Median elapsed time was {prefetch.elapsed.toFixed(2)} s for Cloud and {markdown.elapsed.toFixed(2)} s for scoped Markdown.
          </p>
        )}
        <p>
          Total input includes cached tokens. Median times include model and retrieval latency during the run.
          On-demand AIKOQL MCP completed 8 of 9 first attempts. The table includes the successful retry and
          excludes the timed-out attempt, which reported no token usage.
        </p>
        </>}
        <a
          className="inline-block text-[var(--text)] underline underline-offset-2 focus-visible:outline-2 focus-visible:outline-[var(--accent)]"
          href={manifestPath}
          download
        >
          Benchmark manifest (JSON)
        </a>
      </div>
    </details>
  );
}
