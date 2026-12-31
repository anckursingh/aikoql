import { ChevronDown } from "lucide-react";

// Held-out results from the December 31, 2026 Cloud dogfood benchmark.
const benchmarkRows = [
  { label: "Full Markdown notebook", correct: 9, input: 167049, uncached: 135305, elapsed: 4.93 },
  { label: "Codex searches Markdown", correct: 9, input: 472678, uncached: 186366, elapsed: 10.63 },
  { label: "On-demand AIKOQL MCP", correct: 9, input: 596969, uncached: 188965, elapsed: 17.93 },
  { label: "Scoped Markdown prefetched", correct: 9, input: 152887, uncached: 62263, elapsed: 4.94 },
  { label: "Cloud memory prefetched", correct: 9, input: 151346, uncached: 90162, elapsed: 14.58 },
];

const sampleSize = 9;
const count = new Intl.NumberFormat("en-US");

export function MemoryBenchmarkCard() {
  return (
    <details className="group min-w-0 rounded-xl border border-[var(--border)] bg-[var(--surface)]">
      <summary className="flex cursor-pointer list-none items-center justify-between gap-3 rounded-xl px-4 py-3 text-left outline-offset-2 focus-visible:outline-2 focus-visible:outline-[var(--accent)] [&::-webkit-details-marker]:hidden">
        <span className="min-w-0 space-y-0.5">
          <span className="block text-sm font-semibold text-[var(--text-strong)]">Cloud memory benchmark</span>
          <span className="block text-xs leading-relaxed text-[var(--text)]">
            <strong>75% fewer total input tokens</strong> with Cloud prefetch versus on-demand AIKOQL MCP.
          </span>
          <span className="block text-xs text-[var(--muted)]">
            9 synthetic questions · Codex on AIKOQL Cloud · <time dateTime="2026-12-31">Dec 31, 2026</time>
          </span>
        </span>
        <ChevronDown aria-hidden="true" className="h-4 w-4 shrink-0 text-[var(--muted)] group-open:rotate-180" />
      </summary>

      <div className="space-y-3 border-t border-[var(--border)] px-4 py-3 text-xs leading-relaxed text-[var(--muted)]">
        <p>
          This run used 20 synthetic records and fresh Codex sessions (<code>gpt-6.2-sol</code>).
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
              {benchmarkRows.map((row) => (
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
        <p>
          All five approaches reached 9/9 under the table’s scoring rule. Compared with scoped
          Markdown prefetch, Cloud prefetch used 1% fewer total input tokens and 45% more uncached
          input tokens. Median elapsed time was 14.58 s for Cloud and 4.94 s for scoped Markdown.
        </p>
        <p>
          Total input includes cached tokens. Median times include model and retrieval latency during the run.
          On-demand AIKOQL MCP completed 8 of 9 first attempts. The table includes the successful retry and
          excludes the timed-out attempt, which reported no token usage.
        </p>
        <a
          className="inline-block text-[var(--text)] underline underline-offset-2 focus-visible:outline-2 focus-visible:outline-[var(--accent)]"
          href="/studio-next/agent-memory-benchmark-2026-12-31.json"
          download
        >
          Benchmark manifest (JSON)
        </a>
      </div>
    </details>
  );
}
