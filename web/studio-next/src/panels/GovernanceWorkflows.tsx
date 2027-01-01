import { useRef, useState, type FormEvent, type ReactNode } from "react";
import { apiPost } from "@/lib/api";
import { DataTable } from "@/components/DataTable";
import type { SourceSummary } from "@/types";

const fieldClass = "block w-full rounded-md border border-[var(--border)] bg-[var(--bg)] p-2 text-sm";
const actionClass = "rounded-md border border-[var(--border)] bg-[var(--surface-elevated)] px-3 py-1.5 text-xs font-medium enabled:cursor-pointer disabled:opacity-50";
type Row = Record<string, unknown>;
type Post = <T = Row>(endpoint: string, values?: Row) => Promise<T>;

function scopedPost(tenant: string): Post {
  return async <T,>(endpoint: string, values: Row = {}) => {
    const response = await apiPost<{ data?: T }>(`/api/v1/${endpoint}`, { ...values, tenant: tenant || undefined });
    return response.data ?? response as T;
  };
}

function value(form: FormData, name: string) {
  return String(form.get(name) ?? "").trim();
}

function split(value: string) {
  return value.split(",").map((part) => part.trim()).filter(Boolean);
}

function Output({ result }: { result: unknown }) {
  return result == null ? null : (
    <pre className="max-h-80 overflow-auto rounded-md border border-[var(--border)] bg-[var(--bg)] p-3 text-xs">
      {JSON.stringify(result, null, 2)}
    </pre>
  );
}

function Section({ title, children }: { title: string; children: ReactNode }) {
  return (
    <details className="space-y-3 rounded-xl border border-[var(--border)] bg-[var(--surface)] p-4">
      <summary className="cursor-pointer text-sm font-semibold text-[var(--text-strong)]">{title}</summary>
      {children}
    </details>
  );
}

function ActionForm({ label, children, execute }: {
  label: string;
  children?: ReactNode;
  execute: (form: FormData) => Promise<unknown>;
}) {
  const [result, setResult] = useState<unknown>(null);
  const [error, setError] = useState("");
  const [busy, setBusy] = useState(false);

  const handle = async (event: FormEvent<HTMLFormElement>) => {
    event.preventDefault();
    if (busy) return;
    const submitter = (event.nativeEvent as SubmitEvent).submitter;
    const form = new FormData(event.currentTarget, submitter);
    setBusy(true);
    setResult(null);
    setError("");
    try {
      setResult(await execute(form));
    } catch (error) {
      setError(error instanceof Error ? error.message : "Request failed");
    } finally {
      setBusy(false);
    }
  };

  return (
    <form onSubmit={handle} className="space-y-3 text-xs">
      <fieldset disabled={busy} className="space-y-3">
        {children}
        <button className={actionClass}>{label}</button>
      </fieldset>
      {busy && <p role="status">Working…</p>}
      {error && <p role="alert" className="text-[var(--red)]">{error}</p>}
      <Output result={result} />
    </form>
  );
}

function TextField({ name, label, required = false }: { name: string; label: string; required?: boolean }) {
  return <label className="block text-xs">{label}<input className={fieldClass} name={name} required={required} /></label>;
}

export function SourceGovernance({ tenant, sources }: { tenant: string; sources: SourceSummary[] }) {
  const post = scopedPost(tenant);
  const [published, setPublished] = useState<Row | null>(null);
  const [draft, setDraft] = useState<{ body: Row; result: Row } | null>(null);
  const [selectedSources, setSelectedSources] = useState<string[]>([]);
  const [source, setSource] = useState("");
  const [tables, setTables] = useState<Row[]>([]);
  const [tableCursor, setTableCursor] = useState<string | null>(null);
  const [table, setTable] = useState("");
  const [before, setBefore] = useState<string | null>(null);
  const [history, setHistory] = useState<Row[]>([]);

  const loadTables = async (after?: string) => {
    setTable("");
    setHistory([]);
    setBefore(null);
    const result = await post<{ tables?: Row[]; next_after?: string | null }>("sources/schema-tables", { source, after, limit: 50 });
    setTables(result.tables ?? []);
    setTableCursor(result.next_after ?? null);
    return null;
  };

  const loadHistory = async (cursor?: string) => {
    const result = await post<{ versions?: Row[]; next_before?: string | null }>("sources/schema-history", {
      koid: table, before: cursor, limit: 20,
    });
    setHistory((rows) => cursor ? [...rows, ...result.versions ?? []] : result.versions ?? []);
    setBefore(result.next_before ?? null);
    return null;
  };

  return (
    <div className="space-y-3">
      <Section title="Source ontology and proposals">
        <ActionForm label="Preview source ontology" execute={async (form) => {
          setDraft(null);
          setPublished(null);
          const declarations = JSON.parse(value(form, "declarations") || "{}") as Row;
          const body = {
            sources: selectedSources,
            merges: declarations.merges, identities: declarations.identities,
            relationships: declarations.relationships, assertions: declarations.assertions,
          };
          const result = await post("sources/ontology", { ...body, preview: true });
          if (result.fingerprints) setDraft({ body, result });
          return result;
        }}>
          <fieldset className="flex flex-wrap gap-3">
            <legend>Sources to combine</legend>
            {sources.map((item) => (
              <label key={item.name} className="flex items-center gap-1">
                <input type="checkbox" checked={selectedSources.includes(item.name)} onChange={(event) => {
                  setDraft(null);
                  setSelectedSources((items) => event.target.checked
                    ? [...items, item.name] : items.filter((name) => name !== item.name));
                }} />{item.name}
              </label>
            ))}
          </fieldset>
          <label className="block">Optional merges, identities, relationships and authority assertions (JSON)
            <textarea name="declarations" rows={3} className={fieldClass} onChange={() => setDraft(null)} placeholder='{"merges": []}' />
          </label>
        </ActionForm>
        {draft && (
          <ActionForm label="Publish the previewed ontology" execute={async () => {
            const result = await post("sources/ontology", {
              ...draft.body, preview: false, fingerprints: draft.result.fingerprints,
              expected_version: draft.result.active_version ?? undefined,
            });
            setDraft(null);
            setPublished(result);
            return result;
          }}>
            <p>Publish the preview for {selectedSources.join(", ")}.</p>
          </ActionForm>
        )}
        {published && <><p role="status">{published.saved ? "Source ontology published." : "The published ontology is already current."}</p><Output result={published} /></>}
        <ActionForm label="Generate review proposals" execute={() => post("sources/proposals", { sources: selectedSources })} />
      </Section>

      <Section title="Source schema history">
        <ActionForm label="List schema tables" execute={() => loadTables()}>
          <label className="block">Source
            <select aria-label="Source" className={fieldClass} value={source} required onChange={(event) => {
              setSource(event.target.value); setTables([]); setTable(""); setHistory([]); setTableCursor(null); setBefore(null);
            }}>
              <option value="">Select…</option>
              {sources.map((item) => <option key={item.name}>{item.name}</option>)}
            </select>
          </label>
        </ActionForm>
        {tableCursor && <ActionForm label="Next table page" execute={() => loadTables(tableCursor)} />}
        {tables.length > 0 && (
          <ActionForm label="Load schema history" execute={() => loadHistory()}>
            <label className="block">Schema table
              <select aria-label="Schema table" className={fieldClass} value={table} required onChange={(event) => {
                setTable(event.target.value); setHistory([]); setBefore(null);
              }}>
                <option value="">Select…</option>
                {tables.map((item) => <option key={String(item.koid)} value={String(item.koid)}>{String(item.name)}</option>)}
              </select>
            </label>
          </ActionForm>
        )}
        {history.length > 0 && <DataTable rows={history} />}
        {before && <ActionForm label="Load older schema revisions" execute={() => loadHistory(before)} />}
        {table && <ActionForm label="Read archived revision" execute={(form) =>
          post("sources/schema-history", { koid: table, at: value(form, "commit") })}>
          <TextField name="commit" label="Commit timestamp from the history" required />
        </ActionForm>}
      </Section>

      <Section title="Import and reconcile source data">
        <ActionForm label="Import selected containers" execute={(form) =>
          post("sources/import", { source: value(form, "source"), containers: split(value(form, "containers")) })}>
          <label className="block">Import source
            <select name="source" className={fieldClass} required>
              <option value="">Select…</option>
              {sources.map((item) => <option key={item.name}>{item.name}</option>)}
            </select>
          </label>
          <TextField name="containers" label="Containers to import (comma-separated)" required />
        </ActionForm>
        <ActionForm label="Reconcile source claims" execute={(form) => post("sources/resolve", { class: value(form, "class") })}>
          <TextField name="class" label="Ontology class with source authority" required />
        </ActionForm>
      </Section>
    </div>
  );
}

type VersionedItem = { koid: string; version: number };
type ReviewPage = {
  run: string;
  proposals?: (VersionedItem & { kind: string; state: string })[];
  proposal?: VersionedItem;
  evidence?: VersionedItem[];
  evidence_total?: number;
  next_offset?: number | null;
};

function OntologyReview({ post }: { post: Post }) {
  const [page, setPage] = useState<ReviewPage | null>(null);
  const [detail, setDetail] = useState<ReviewPage | null>(null);
  const [working, setWorking] = useState(false);
  const inFlight = useRef(false);
  const withReviewLock = async (operation: () => Promise<unknown>) => {
    if (inFlight.current) return null;
    inFlight.current = true;
    setWorking(true);
    try {
      return await operation();
    } finally {
      inFlight.current = false;
      setWorking(false);
    }
  };
  const load = async (run: string, offset = 0) => {
    setDetail(null);
    if (page?.run !== run) setPage(null);
    setPage(await post<ReviewPage>("ontology/review-run", { run, offset, limit: 20 }));
    return null;
  };

  const open = async (run: string, proposal: string, previous?: ReviewPage) => {
    const next = await post<ReviewPage>("ontology/review-run", { run, proposal, offset: previous?.next_offset ?? 0, limit: 20 });
    if (previous && previous.proposal?.version !== next.proposal?.version) {
      setDetail(null);
      throw new Error("The proposal changed. Reopen it before reviewing.");
    }
    setDetail({ ...next, evidence: [...previous?.evidence ?? [], ...next.evidence ?? []] });
  };

  const evidence = detail?.evidence ?? [];
  const ready = detail?.proposal && detail.next_offset == null && detail.evidence_total === evidence.length
    && new Set(evidence.map((item) => item.koid)).size === evidence.length;
  return (
    <Section title="Proposal review">
    <fieldset disabled={working} className="space-y-3">
      <ActionForm label="Load review run" execute={(form) => withReviewLock(() => load(value(form, "run")))}>
        <TextField name="run" label="Review run KOID" required />
      </ActionForm>
      {page && <>
        <ActionForm label="Load proposal evidence" execute={(form) => withReviewLock(async () => {
          setDetail(null);
          await open(page.run, value(form, "proposal"));
          return null;
        })}>
          <label className="block">Proposal
            <select name="proposal" className={fieldClass} required onChange={() => setDetail(null)}>
              <option value="">Select…</option>
              {page.proposals?.map((item) => <option key={item.koid} value={item.koid}>{item.kind} · {item.state} · {item.koid}</option>)}
            </select>
          </label>
        </ActionForm>
        {page.next_offset != null && <ActionForm label="Next proposal page" execute={() => withReviewLock(() => load(page.run, page.next_offset ?? 0))} />}
      </>}
      {detail?.proposal && <>
        <Output result={{ proposal: detail.proposal, evidence }} />
        {detail.next_offset != null && <ActionForm label="Load more evidence" execute={() => withReviewLock(async () => {
          await open(detail.run, detail.proposal!.koid, detail);
          return null;
        })} />}
        {ready && <ActionForm label="Record review decision" execute={(form) => withReviewLock(async () => {
          const proposal = detail.proposal!;
          const result = await post("ontology/review", {
            proposal: proposal.koid, expected_target_version: proposal.version,
            kind: value(form, "decision"), rationale: value(form, "rationale"),
            evidence: evidence.map((item) => item.koid),
            expected_evidence_versions: Object.fromEntries(evidence.map((item) => [item.koid, item.version])),
          });
          return result;
        })}>
          <label className="block">Decision
            <select name="decision" className={fieldClass}><option value="request_review">Request review</option><option value="approve">Approve</option><option value="reject">Reject</option></select>
          </label>
          <TextField name="rationale" label="Rationale" required />
        </ActionForm>}
      </>}
    </fieldset>
    </Section>
  );
}

export function OntologyGovernance({ tenant, onChanged }: { tenant: string; onChanged: () => void }) {
  const post = scopedPost(tenant);
  const [discovery, setDiscovery] = useState(false);
  const [savedDiscovery, setSavedDiscovery] = useState<Row | null>(null);

  return (
    <div className="space-y-3">
      <OntologyReview post={post} />
      <Section title="Element certification">
        <ActionForm label="Record certification" execute={async (form) => {
          const kind = value(form, "kind");
          const result = await post("ontology/certify", {
            section: value(form, "section"), element: value(form, "element"), kind,
            level: kind === "revoke" ? undefined : value(form, "level"),
            valid_for_days: kind === "revoke" ? undefined : Number(value(form, "days")),
            rationale: value(form, "rationale") || undefined,
          });
          onChanged();
          return result;
        }}>
          <div className="grid gap-3 sm:grid-cols-2">
            <label>Section<select name="section" className={fieldClass}>
              {["classes", "relationships", "metrics", "dimensions", "terms"].map((item) => <option key={item}>{item}</option>)}
            </select></label>
            <TextField name="element" label="Element identifier" required />
            <label>Action<select className={fieldClass} name="kind"><option>certify</option><option>renew</option><option>revoke</option></select></label>
            <label>Certification level<input name="level" className={fieldClass} defaultValue="gold" /></label>
            <label>Validity in days<input className={fieldClass} name="days" type="number" min={1} max={3650} defaultValue={90} required /></label>
            <TextField name="rationale" label="Rationale" />
          </div>
        </ActionForm>
      </Section>
      <Section title="Semantic playground">
        <ActionForm label="Query metric" execute={(form) => {
          const time = Object.fromEntries(["from", "to", "grain"].map((key) => [key, value(form, key)]).filter((entry) => entry[1]));
          return post(value(form, "operation") === "check" ? "metrics/answerable" : "metrics/query", {
            metric: value(form, "metric"), group_by: split(value(form, "group")),
            time: Object.keys(time).length ? time : undefined,
          });
        }}>
          <TextField name="metric" label="Published metric" required />
          <TextField name="group" label="Group by dimensions (comma-separated)" />
          <div className="grid gap-3 sm:grid-cols-3">
            {["from", "to"].map((key) => <label key={key}>{key === "from" ? "From" : "To"}<input name={key} type="date" className={fieldClass} /></label>)}
            <label>Time grain<select name="grain" className={fieldClass}>
              <option value="">None</option>
              {["hour", "day", "week", "month", "quarter", "year"].map((item) => <option key={item}>{item}</option>)}
            </select></label>
          </div>
          <button name="operation" value="check" className={actionClass}>Check answerability</button>
        </ActionForm>
      </Section>
      <Section title="Discover ontology from knowledge">
        <ActionForm label="Preview discovered ontology" execute={async () => {
          setDiscovery(false);
          setSavedDiscovery(null);
          const result = await post("discover-ontology", { preview: true });
          setDiscovery(true);
          return result;
        }} />
        {discovery && <ActionForm label="Save discovered ontology" execute={async () => {
          const result = await post("discover-ontology", { preview: false });
          setDiscovery(false);
          setSavedDiscovery(result);
          onChanged();
          return result;
        }} />}
        {savedDiscovery && <><p role="status">{savedDiscovery.saved ? "Discovered ontology saved." : "No new ontology was saved."}</p><Output result={savedDiscovery} /></>}
      </Section>
    </div>
  );
}
