import { useEffect, useRef, useState } from "react";
import {
  BookOpen,
  Copy,
  Check,
  Play,
  Zap,
  AlertTriangle,
  Search,
} from "lucide-react";

interface QueryExample {
  title: string;
  description: string;
  code: string;
  runnable?: boolean;
}

interface GuideSection {
  id: string;
  title: string;
  summary: string;
  examples: QueryExample[];
  bullets?: string[];
}

const SECTIONS: GuideSection[] = [
  {
    id: "quickstart",
    title: "Quickstart",
    summary:
      "AIKOQL queries knowledge objects, graph edges, vector/BM25 search, time travel, and epistemic provenance. Every keyword matches the live compiler parser.",
    examples: [
      {
        title: "First 25 records",
        description: "Basic scan with a bounded LIMIT.",
        code: "MATCH District LIMIT 25 RETURN *",
        runnable: true,
      },
      {
        title: "Filter & project fields",
        description: "Use == for equality and double quotes for strings.",
        code: 'MATCH District WHERE state == "Tamil Nadu" LIMIT 50 RETURN district_code, district_name',
        runnable: true,
      },
      {
        title: "Explain the compiled plan",
        description: "Inspect tenant, roles, operators, and join keys without executing rows.",
        code: 'MATCH District WHERE state == "Tamil Nadu" RETURN EXPLAIN',
        runnable: true,
      },
    ],
  },
  {
    id: "filters",
    title: "WHERE, AND & OR",
    summary:
      "Comparisons use ==, !=, <, >, <=, >=. AND binds tighter than OR, and parentheses are supported. All clauses must appear BEFORE RETURN.",
    examples: [
      {
        title: "Numeric range filter",
        description: "AND combines predicates before LIMIT and RETURN.",
        code: 'MATCH Invoice WHERE country == "USA" AND total >= 10 LIMIT 50 RETURN invoice_id, total',
        runnable: true,
      },
      {
        title: "Disjunction (OR)",
        description: "Match either condition with SQL precedence.",
        code: 'MATCH Ticket WHERE status == "open" OR priority == "high" LIMIT 25 RETURN *',
        runnable: true,
      },
    ],
  },
  {
    id: "search",
    title: "Hybrid Search (SIMILAR TO)",
    summary:
      "Combine structured filters with BM25 text scoring and/or dense vector embeddings inside a single statement.",
    examples: [
      {
        title: "BM25 keyword ranking",
        description: "Rank matching documents with BM25.",
        code: 'MATCH Document SIMILAR TO "data retention policy" SCORE BM25 LIMIT 10 RETURN title, summary',
        runnable: true,
      },
      {
        title: "Vector + BM25 hybrid",
        description: "Blend semantic embedding similarity with BM25.",
        code: 'MATCH Document SIMILAR TO "encryption rotation" SCORE BM25 USING EMBEDDING LIMIT 10 RETURN *',
        runnable: true,
      },
    ],
  },
  {
    id: "joins",
    title: "JOIN, TRAVERSE & GROUP BY",
    summary:
      "Join across ontology classes or federated sources, traverse graph edges with bounded DEPTH, and aggregate with COUNT, SUM, AVG, MIN, or MAX (only COUNT takes *).",
    examples: [
      {
        title: "Cross-source INNER JOIN",
        description: "Join two classes on a canonical property.",
        code: "MATCH RestaurantInspection JOIN PlutoTaxLot ON bbl == bbl LIMIT 500 RETURN *",
        runnable: true,
      },
      {
        title: "LEFT OUTER JOIN",
        description: "Keep left-side objects even when no right match exists.",
        code: "MATCH Customer LEFT JOIN Invoice ON customer_id == customer_id LIMIT 100 RETURN *",
        runnable: true,
      },
      {
        title: "GROUP BY + aggregates",
        description: "Aggregate server-side instead of fetching raw rows.",
        code: "MATCH Invoice GROUP BY country, COUNT(*), SUM(total) ORDER BY country ASC LIMIT 50 RETURN *",
        runnable: true,
      },
      {
        title: "Bounded graph traversal",
        description: "Follow edges outward up to DEPTH hops (default 1).",
        code: 'MATCH Customer WHERE id == "c1" TRAVERSE placed_order DEPTH 2 LIMIT 50 RETURN *',
        runnable: true,
      },
    ],
  },
  {
    id: "temporal",
    title: "Time Travel & Epistemic Filters",
    summary:
      "One temporal clause per MATCH. ISO instants are strict UTC without a Z suffix or fractional seconds (\"YYYY-MM-DD\" or \"YYYY-MM-DDTHH:MM:SS\").",
    examples: [
      {
        title: "Point-in-time (AS_OF UTC)",
        description: "Query state as it existed on a UTC date.",
        code: 'MATCH Policy AS_OF "2026-06-01" LIMIT 25 RETURN *',
        runnable: true,
      },
      {
        title: "Journal sequence (AS_OF JOURNAL)",
        description: "Deterministic clock domain for incremental syncs.",
        code: "MATCH Policy AS_OF JOURNAL 4200 LIMIT 25 RETURN *",
        runnable: true,
      },
      {
        title: "Incremental CHANGESET window",
        description: "Generations committed in the half-open (from, to] window.",
        code: "MATCH Policy CHANGESET BETWEEN 1000 AND 2000 LIMIT 100 RETURN *",
        runnable: true,
      },
      {
        title: "Epistemic & source filter",
        description: "Filter by assertion status or origin source.",
        code: 'MATCH Claim EPISTEMIC verified, attested SOURCE "ogd-lgd-2026-12" LIMIT 50 RETURN *',
        runnable: true,
      },
    ],
  },
  {
    id: "writes",
    title: "Writes & INGEST",
    summary:
      "CREATE and UPDATE use comma-separated key == value pairs (no JSON braces). Strings use double quotes.",
    examples: [
      {
        title: "CREATE object",
        description: "Create a knowledge object without curly braces.",
        code: 'CREATE District district_code == "033", district_name == "Chennai", state == "Tamil Nadu"',
      },
      {
        title: "UPDATE / DELETE by KOID",
        description: "Mutate or delete one exact object by its KOID.",
        code: 'UPDATE District "<koid>" state == "TN"\nDELETE District "<koid>"',
      },
      {
        title: "INGEST source",
        description: "Trigger structured ingestion with extraction flags.",
        code: 'INGEST "crm" EXTRACT TABLES EXTRACT ENTITIES BUILD RELATIONSHIPS',
      },
    ],
  },
  {
    id: "optimization",
    title: "Query Optimization Tips",
    summary:
      "Grounded in how AIKOQL compiles, authorizes, decrypts, masks, and scans data on the aikoql-v2 LSM engine.",
    examples: [],
    bullets: [
      "Always inspect RETURN EXPLAIN first — verify tenant/roles inside Scan and confirm JOIN uses indexed canonical keys.",
      "Always set a LIMIT and project only needed fields (RETURN a, b) instead of RETURN * — every returned row goes through authz, optional decryption, and masking.",
      "Prefer exact point reads and indexed equality predicates over broad scans or large OR chains.",
      "Narrow large knowledge graphs early with EPISTEMIC and SOURCE filters before sorting, joining, or ranking.",
      "Keep TRAVERSE DEPTH small (1–2) and pair it with a tight WHERE seed and LIMIT to prevent fan-out.",
      "Use AS_OF JOURNAL <seq> or CHANGESET BETWEEN for incremental pipelines instead of scanning full HISTORICAL timelines.",
      "Aggregate with GROUP BY and COUNT(*) server-side rather than pulling thousands of raw rows to count client-side.",
      "Pair SIMILAR TO with WHERE / EPISTEMIC / SOURCE so vector or BM25 scoring runs on a smaller authorized candidate set.",
      "Avoid deep OFFSET pagination; prefer tighter WHERE or temporal windows.",
    ],
  },
  {
    id: "indexing-sharding",
    title: "Indexing & Sharding (Verified Status)",
    summary:
      "Every item below is verified by the workspace test suites (`aikoql-kernel`, `aikoql-vector`, `aikoql-storage-v2`).",
    examples: [],
    bullets: [
      "Property & composite ordered indexes (SnapshotExact, verify-gated): accelerate == and range (<, <=, >, >=) queries and composite prefix scans. Only Ready indexes answer exact scans.",
      "HNSW Vector ANN (EventuallyConsistent): powers SIMILAR TO \"...\" USING EMBEDDING with model-namespaced partitions, multi-dim coexistence, int8 quantized rebuild copy, and auto-rebuild past 30% dead ratio.",
      "Tantivy BM25 Full-Text (EventuallyConsistent): powers SIMILAR TO \"...\" SCORE BM25, committed once per batch with restart-safe checkpoints.",
      "Single-node sharding (ShardedDb + Jump Consistent Hashing over FNV-1a 64-bit): verified k-way merge scan_prefix and reshard().",
      "Per-shard in-process replication (ShardReplicaGroup): leader-epoch fencing and quorum ack verified. Option A `aikoql-proxy` provides opt-in tenant routing across independent shard groups; cross-node distributed consensus remains Phase 3.",
    ],
  },
];

const COMMON_MISTAKES = [
  { wrong: "WHERE state = 'TN'", right: 'WHERE state == "TN"', note: "Use == and double quotes" },
  { wrong: 'CREATE Person { name: "Alice" }', right: 'CREATE Person name == "Alice"', note: "No JSON braces" },
  { wrong: "MATCH T RETURN * WHERE a == 1", right: "MATCH T WHERE a == 1 RETURN *", note: "Clauses before RETURN" },
  { wrong: "MATCH T OFFSET 20 RETURN *", right: "MATCH T LIMIT 20 OFFSET 20 RETURN *", note: "OFFSET requires LIMIT" },
  { wrong: 'AS_OF "2026-06-01T00:00:00Z"', right: 'AS_OF "2026-06-01T00:00:00"', note: "Strict UTC, no Z suffix" },
  { wrong: "GROUP BY k, SUM(*)", right: "GROUP BY k, SUM(amount)", note: "Only COUNT takes *" },
  { wrong: "-- SQL comment", right: "// AIKOQL comment", note: "Only // comments are skipped" },
];

interface QueryGuidePanelProps {
  onTryQuery: (query: string) => void;
  onNotify: (kind: "info" | "success" | "error", msg: string) => void;
}

export function QueryGuidePanel({ onTryQuery, onNotify }: QueryGuidePanelProps) {
  const [search, setSearch] = useState("");
  const [copiedCode, setCopiedCode] = useState<string | null>(null);
  const copyTimerRef = useRef<number | null>(null);

  useEffect(() => {
    return () => {
      if (copyTimerRef.current !== null) window.clearTimeout(copyTimerRef.current);
    };
  }, []);

  const copy = async (code: string) => {
    try {
      await navigator.clipboard.writeText(code);
      setCopiedCode(code);
      onNotify("success", "Copied query to clipboard");
      if (copyTimerRef.current !== null) window.clearTimeout(copyTimerRef.current);
      copyTimerRef.current = window.setTimeout(() => setCopiedCode((prev) => (prev === code ? null : prev)), 1500);
    } catch {
      onNotify("error", "Clipboard unavailable");
    }
  };

  const q = search.trim().toLowerCase();
  const visibleSections = q
    ? SECTIONS.filter(
        (s) =>
          s.title.toLowerCase().includes(q) ||
          s.summary.toLowerCase().includes(q) ||
          s.examples.some(
            (e) =>
              e.title.toLowerCase().includes(q) ||
              e.code.toLowerCase().includes(q)
          ) ||
          (s.bullets ?? []).some((b) => b.toLowerCase().includes(q))
      )
    : SECTIONS;

  return (
    <div className="max-w-5xl mx-auto w-full space-y-5 p-4">
      <div className="flex flex-wrap items-center justify-between gap-3 border-b border-[var(--border)] pb-3">
        <div>
          <h2 className="text-lg font-semibold text-[var(--text-strong)] flex items-center gap-2">
            <BookOpen className="w-5 h-5 text-[var(--accent)]" />
            AIKOQL Query Guide
          </h2>
          <p className="text-xs text-[var(--muted)]">
            Parser-verified syntax reference, examples, and optimization tips
            (canonical source: <code>docs/QUERY-LANGUAGE-GUIDE.md</code>).
          </p>
        </div>
        <div className="relative min-w-[220px]">
          <Search className="w-3.5 h-3.5 text-[var(--muted)] absolute left-2.5 top-2" />
          <input
            type="text"
            value={search}
            onChange={(e) => setSearch(e.target.value)}
            placeholder="Search clauses, JOIN, AS_OF…"
            className="w-full rounded-md border border-[var(--border)] bg-[var(--surface)] pl-8 pr-3 py-1.5 text-xs focus:outline-none focus:ring-1 focus:ring-[var(--accent)]"
          />
        </div>
      </div>

      {/* Common mistakes quick table */}
      {!q && (
        <div className="rounded-lg border border-amber-500/30 bg-amber-500/5 p-3.5 space-y-2">
          <div className="flex items-center gap-1.5 text-xs font-semibold text-amber-200">
            <AlertTriangle className="w-4 h-4" />
            Common Syntax Gotchas (SQL / Cypher → AIKOQL)
          </div>
          <div className="overflow-x-auto">
            <table className="w-full text-left text-xs">
              <thead className="text-[var(--muted)]">
                <tr>
                  <th className="py-1 pr-3 font-medium">Wrong</th>
                  <th className="py-1 pr-3 font-medium">Correct</th>
                  <th className="py-1 font-medium">Rule</th>
                </tr>
              </thead>
              <tbody className="divide-y divide-[var(--border)]/60">
                {COMMON_MISTAKES.map((m) => (
                  <tr key={m.wrong}>
                    <td className="py-1.5 pr-3 font-mono text-red-300">{m.wrong}</td>
                    <td className="py-1.5 pr-3 font-mono text-emerald-300">{m.right}</td>
                    <td className="py-1.5 text-[var(--muted)]">{m.note}</td>
                  </tr>
                ))}
              </tbody>
            </table>
          </div>
        </div>
      )}

      {visibleSections.map((section) => (
        <section
          key={section.id}
          className="rounded-lg border border-[var(--border)] bg-[var(--surface)] p-4 space-y-3"
        >
          <div>
            <h3 className="text-sm font-semibold text-[var(--text-strong)] flex items-center gap-1.5">
              {section.id === "optimization" && (
                <Zap className="w-4 h-4 text-[var(--accent)]" />
              )}
              {section.title}
            </h3>
            <p className="mt-1 text-xs text-[var(--muted)]">{section.summary}</p>
          </div>

          {section.bullets && (
            <ul className="list-disc pl-5 space-y-1.5 text-xs text-[var(--text)]">
              {section.bullets.map((b) => (
                <li key={b}>{b}</li>
              ))}
            </ul>
          )}

          {section.examples.length > 0 && (
            <div className="space-y-2.5">
              {section.examples.map((ex) => (
                <div
                  key={ex.title}
                  className="rounded-md border border-[var(--border)] bg-[var(--bg)] overflow-hidden"
                >
                  <div className="flex flex-wrap items-center justify-between gap-2 px-3 py-1.5 bg-[var(--surface-elevated)] border-b border-[var(--border)]">
                    <div className="text-xs">
                      <span className="font-medium text-[var(--text-strong)]">
                        {ex.title}
                      </span>
                      <span className="ml-2 text-[var(--muted)]">
                        {ex.description}
                      </span>
                    </div>
                    <div className="flex items-center gap-1.5">
                      <button
                        type="button"
                        onClick={() => void copy(ex.code)}
                        className="inline-flex items-center gap-1 rounded border border-[var(--border)] px-2 py-0.5 text-[10px] hover:border-[var(--accent)] cursor-pointer"
                      >
                        {copiedCode === ex.code ? (
                          <Check className="w-3 h-3 text-emerald-400" />
                        ) : (
                          <Copy className="w-3 h-3" />
                        )}
                        Copy
                      </button>
                      {ex.runnable && (
                        <button
                          type="button"
                          onClick={() => onTryQuery(ex.code)}
                          className="inline-flex items-center gap-1 rounded bg-[var(--accent)] px-2 py-0.5 text-[10px] font-medium text-white hover:opacity-90 cursor-pointer"
                        >
                          <Play className="w-3 h-3" />
                          Try
                        </button>
                      )}
                    </div>
                  </div>
                  <pre className="p-3 font-mono text-xs overflow-x-auto text-[var(--text)]">
                    {ex.code}
                  </pre>
                </div>
              ))}
            </div>
          )}
        </section>
      ))}
    </div>
  );
}
