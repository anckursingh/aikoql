import { useCallback, useEffect, useRef, useState, type FormEvent } from "react";
import {
  Send,
  Sparkles,
  AlertCircle,
  ShieldCheck,
  FileText,
  MessageSquare,
  Settings2,
  CheckCircle2,
  Lock,
  Zap,
  ThumbsUp,
  ThumbsDown,
} from "lucide-react";
import { apiGet, apiPost } from "@/lib/api";
import { cn } from "@/lib/utils";
import {
  ModelConnectionCard,
  type ChatStatus,
} from "@/panels/ModelConnectionCard";

type AskMode = "knowledge" | "smart" | "fusion" | "evidence" | "chat";

interface AskPanelProps {
  tenant: string;
  initialMode?: AskMode;
}

interface BoundaryReceipt {
  rows_sent_externally?: number;
  secrets_redacted?: number;
  prompt_bytes_sent?: number;
  mode?: string;
  verified_cache_hit?: boolean;
  repair_attempts?: number;
  ontology_version?: string | null;
  context_snapshot_id?: string | null;
}

interface AskTurn {
  question: string;
  mode: AskMode;
  result: unknown;
  error?: string;
}

export function AskPanel({ tenant, initialMode = "smart" }: AskPanelProps) {
  const [question, setQuestion] = useState("");
  const [mode, setMode] = useState<AskMode>(initialMode);
  const [document, setDocument] = useState("");
  const [documents, setDocuments] = useState<{ koid: string; filename: string }[]>([]);
  const [documentError, setDocumentError] = useState("");
  useEffect(() => {
    if (mode !== "evidence") return;
    const controller = new AbortController();
    const scope = tenant ? `?tenant=${encodeURIComponent(tenant)}` : "";
    apiGet<{ data?: { documents?: { koid: string; filename: string }[] } }>(
      `/api/v1/list-documents${scope}`, { signal: controller.signal }
    ).then((result) => {
      if (controller.signal.aborted) return;
      setDocuments(result.data?.documents ?? []);
      setDocumentError("");
    }).catch((error: unknown) => {
      if (!controller.signal.aborted) setDocumentError(error instanceof Error ? error.message : "Could not load documents");
    });
    return () => controller.abort();
  }, [mode, tenant]);
  const [status, setStatus] = useState<ChatStatus | null>(null);
  const [showModelConfig, setShowModelConfig] = useState(false);
  const [turns, setTurns] = useState<AskTurn[]>([]);
  const [asking, setAsking] = useState(false);
  const [verifyingKey, setVerifyingKey] = useState<string | null>(null);
  const [verifiedMsg, setVerifiedMsg] = useState<Record<string, string>>({});
  const [feedback, setFeedback] = useState<Record<string, "up" | "down">>({});
  const [starterPrompts, setStarterPrompts] = useState<string[]>([
    "Show top 5 records by total",
    "Summarize connected data sources",
  ]);
  const requestSeqRef = useRef(0);
  const statusSeqRef = useRef(0);
  const mountedRef = useRef(true);

  useEffect(() => {
    let alive = true;
    const qs = tenant ? `?tenant=${encodeURIComponent(tenant)}` : "";
    apiGet<{ data?: { properties?: Record<string, unknown> } }>(`/api/v1/ontology${qs}`)
      .then((res) => {
        if (!alive) return;
        const props = res?.data?.properties ?? {};
        const prompts: string[] = [];
        const classes = Array.isArray(props.classes)
          ? (props.classes as Record<string, unknown>[])
          : [];
        const terms = Array.isArray(props.terms)
          ? (props.terms as Record<string, unknown>[])
          : [];
        if (classes[0]?.name) prompts.push(`List the first 10 ${String(classes[0].name)} records`);
        if (classes[1]?.name) prompts.push(`Count all ${String(classes[1].name)} entries`);
        const liveTerm = terms.find((t) => {
          const st = String(t?.status ?? "").toLowerCase();
          return (st === "published" || st === "certified") && typeof t?.label === "string";
        });
        if (liveTerm) prompts.push(`Show recent ${String(liveTerm.label)} details`);
        prompts.push("Which classes contain confidential or PII data?");
        if (prompts.length > 0) setStarterPrompts(prompts.slice(0, 4));
      })
      .catch(() => {});
    return () => {
      alive = false;
    };
  }, [tenant]);

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);

  useEffect(() => {
    // Invalidate any in-flight request from the previous tenant and clear prior turns.
    requestSeqRef.current += 1;
    setTurns([]);
    setVerifiedMsg({});
    setVerifyingKey(null);
    setAsking(false);
  }, [tenant]);

  const verifyQuery = async (turnKey: string, q: string, aql: string) => {
    setVerifyingKey(turnKey);
    const headers = tenant ? { "X-Aikoql-Tenant": tenant } : undefined;
    try {
      await apiPost(
        "/api/v1/intelligence/verify",
        { question: q, query: aql },
        { headers, skipAuthRedirect: true }
      );
      if (!mountedRef.current) return;
      setVerifiedMsg((prev) => ({
        ...prev,
        [turnKey]: "Cached — future asks run at 0 LLM tokens",
      }));
    } catch (err) {
      if (!mountedRef.current) return;
      setVerifiedMsg((prev) => ({
        ...prev,
        [turnKey]: err instanceof Error ? err.message : "Could not verify query",
      }));
    } finally {
      if (mountedRef.current) setVerifyingKey(null);
    }
  };

  const refreshStatus = useCallback(() => {
    const seq = ++statusSeqRef.current;
    apiGet<{ data?: ChatStatus } | ChatStatus>("/api/v1/chat/status", {
      skipAuthRedirect: true,
    })
      .then((res) => {
        if (!mountedRef.current || statusSeqRef.current !== seq) return;
        const s =
          res && typeof res === "object" && "data" in res && res.data
            ? res.data
            : (res as ChatStatus);
        setStatus(s);
      })
      .catch(() => {
        if (!mountedRef.current || statusSeqRef.current !== seq) return;
        setStatus(null);
      });
  }, []);

  useEffect(() => {
    refreshStatus();
  }, [refreshStatus]);

  const submit = async (e: FormEvent) => {
    e.preventDefault();
    const q = question.trim();
    if (!q) return;
    const seq = ++requestSeqRef.current;
    setAsking(true);
    const currentMode = mode;
    const headers = tenant ? { "X-Aikoql-Tenant": tenant } : undefined;
    try {
      let res: { data?: unknown } | unknown;
      if (currentMode === "smart" || currentMode === "knowledge") {
        res = await apiPost<{ data?: unknown }>(
          "/api/v1/intelligence/ask",
          { question: q, mode: currentMode === "knowledge" ? "knowledge" : undefined },
          { headers, skipAuthRedirect: true }
        );
      } else if (currentMode === "fusion") {
        res = await apiPost<{ data?: unknown }>(
          "/api/v1/intelligence/ask",
          { question: q, mode: "fusion" },
          { headers, skipAuthRedirect: true }
        );
      } else if (currentMode === "evidence") {
        res = await apiPost<{ data?: unknown }>(
          "/api/v1/intelligence/ask",
          { question: q, mode: "documents", evidence_only: true, document_koid: document || undefined },
          { headers, skipAuthRedirect: true }
        );
      } else {
        res = await apiPost<{ data?: unknown }>(
          "/api/v1/chat",
          tenant ? { question: q, tenant } : { question: q },
          { headers, skipAuthRedirect: true }
        );
      }
      if (!mountedRef.current || requestSeqRef.current !== seq) return;
      const payload =
        res && typeof res === "object" && "data" in res && res.data !== undefined
          ? res.data
          : res;
      setQuestion("");
      setTurns((prev) => [{ question: q, mode: currentMode, result: payload }, ...prev]);
    } catch (err) {
      if (!mountedRef.current || requestSeqRef.current !== seq) return;
      setTurns((prev) => [
        {
          question: q,
          mode: currentMode,
          result: null,
          error: err instanceof Error ? err.message : "Ask request failed",
        },
        ...prev,
      ]);
    } finally {
      if (mountedRef.current && requestSeqRef.current === seq) {
        setAsking(false);
      }
    }
  };

  const renderBadge = (m: AskMode) => {
    if (m === "smart" || m === "knowledge") {
      return (
        <span className="inline-flex items-center gap-1 rounded bg-emerald-500/15 px-2 py-0.5 text-[10px] font-semibold text-emerald-700 dark:text-emerald-300">
          <ShieldCheck className="h-3 w-3" /> {m === "knowledge" ? "knowledge answer" : "zero-row-exfiltration"}
        </span>
      );
    }
    if (m === "fusion") {
      return (
        <span className="inline-flex items-center gap-1 rounded bg-indigo-500/15 px-2 py-0.5 text-[10px] font-semibold text-indigo-700 dark:text-indigo-300">
          <Sparkles className="h-3 w-3" /> cross-modal fusion
        </span>
      );
    }
    if (m === "evidence") {
      return (
        <span className="inline-flex items-center gap-1 rounded bg-sky-500/15 px-2 py-0.5 text-[10px] font-semibold text-sky-700 dark:text-sky-300">
          <FileText className="h-3 w-3" /> 0 LLM tokens · evidence
        </span>
      );
    }
    return (
      <span className="inline-flex items-center gap-1 rounded bg-purple-500/15 px-2 py-0.5 text-[10px] font-semibold text-purple-700 dark:text-purple-300">
        <MessageSquare className="h-3 w-3" /> legacy grounded chat
      </span>
    );
  };

  return (
    <div className="space-y-4">
      <div className="flex flex-wrap items-center justify-between gap-2">
        <div>
          <h2 className="text-base font-semibold text-[var(--text-strong)]">
            Ask Knowledge Base
          </h2>
          <p className="text-xs text-[var(--muted)]">
            Query connected databases and documents without sending raw rows to
            an LLM (<code className="font-mono">/api/v1/intelligence/ask</code>).
            Optional BYO-LLM powers prose synthesis.
          </p>
        </div>
        <button
          type="button"
          onClick={() => setShowModelConfig((v) => !v)}
          className={cn(
            "inline-flex items-center gap-1.5 rounded-full border px-3 py-1 text-[11px] font-medium transition cursor-pointer",
            status?.enabled
              ? "border-emerald-500/30 bg-emerald-500/15 text-emerald-700 dark:text-emerald-300"
              : "border-[var(--border)] bg-[var(--surface-elevated)] text-[var(--text)] hover:border-[var(--accent)]"
          )}
        >
          <Settings2 className="h-3.5 w-3.5" />
          {status?.enabled
            ? `${status.provider ?? "model"} · ${status.model ?? "connected"}${status.reachable === false ? " (unreachable)" : ""}`
            : "Configure LLM"}
        </button>
      </div>

      {showModelConfig && (
        <ModelConnectionCard
          tenant={tenant}
          status={status}
          onStatusChange={refreshStatus}
          onClose={() => setShowModelConfig(false)}
        />
      )}

      {/* Mode Selector */}
      <div className="flex flex-wrap items-center gap-1.5 text-xs">
        {(
          [
            ["smart", "Smart Ask (Schema → Query)", ShieldCheck],
            ["knowledge", "Knowledge", Sparkles],
            ["fusion", "Fusion (DB + Docs)", Sparkles],
            ["evidence", "Document Evidence Only (0 tokens)", FileText],
            ["chat", "Grounded Chat (Legacy)", MessageSquare],
          ] as const
        ).map(([id, label, Icon]) => (
          <button
            key={id}
            type="button"
            aria-pressed={mode === id}
            onClick={() => setMode(id)}
            className={cn(
              "inline-flex items-center gap-1.5 rounded-md border px-2.5 py-1 font-medium cursor-pointer transition",
              mode === id
                ? "border-[var(--accent)] bg-[var(--accent-soft)] text-[var(--accent)]"
                : "border-[var(--border)] bg-[var(--surface)] text-[var(--muted)] hover:border-[var(--border-strong)] hover:text-[var(--text)]"
            )}
          >
            <Icon className="h-3.5 w-3.5" />
            {label}
          </button>
        ))}
      </div>

      {mode === "evidence" && (
        <label className="flex flex-wrap items-center gap-2 text-xs">
          Search documents
          <select className="rounded border border-[var(--border)] bg-[var(--surface)] p-2"
            value={document} onChange={(event) => setDocument(event.target.value)}>
            <option value="">All documents</option>
            {documents.map((doc) => <option key={doc.koid} value={doc.koid}>{doc.filename}</option>)}
          </select>
          {documentError && <span role="alert">{documentError}</span>}
        </label>
      )}
      <form onSubmit={submit} className="flex gap-2">
        <input
          value={question}
          onChange={(e) => setQuestion(e.target.value)}
          placeholder={
            mode === "evidence"
              ? "Find supporting document excerpts..."
              : "Ask a question about your databases, docs, or knowledge graph..."
          }
          className="flex-1 rounded-lg border border-[var(--border)] bg-[var(--surface)] px-3.5 py-2.5 text-sm text-[var(--text-strong)] placeholder:text-[var(--muted)] focus:border-[var(--accent)] focus:outline-none"
        />
        <button
          type="submit"
          disabled={asking || !question.trim()}
          className="inline-flex items-center gap-1.5 rounded-lg bg-[var(--accent)] px-4 py-2.5 text-xs font-semibold text-[var(--on-accent)] hover:bg-[var(--accent-hover)] disabled:opacity-50 cursor-pointer"
        >
          <Send className="h-3.5 w-3.5" />
          {asking ? "Asking..." : "Ask"}
        </button>
      </form>

      <div className="space-y-3">
        {turns.length === 0 ? (
          <div className="rounded-xl border border-dashed border-[var(--border-strong)] bg-[var(--surface)] px-6 py-8 text-center text-sm text-[var(--muted)] space-y-4">
            <div>
              <Sparkles className="mx-auto mb-2 h-5 w-5 text-[var(--accent)]" />
              Default mode executes schema-only queries so database rows stay
              inside AikoQL. Switch to <span className="font-medium text-[var(--text)]">Document Evidence Only</span> to search with zero LLM tokens.
            </div>
            <div className="flex flex-wrap items-center justify-center gap-2">
              {starterPrompts.map((prompt) => (
                <button
                  key={prompt}
                  type="button"
                  onClick={() => setQuestion(prompt)}
                  className="rounded-full border border-[var(--border)] bg-[var(--bg)] px-3 py-1.5 text-xs text-[var(--text)] hover:border-[var(--accent)] hover:text-[var(--accent)] cursor-pointer transition"
                >
                  {prompt}
                </button>
              ))}
            </div>
          </div>
        ) : (
          turns.map((t, i) => {
            const obj =
              t.result && typeof t.result === "object"
                ? (t.result as Record<string, unknown>)
                : null;
            const genObj =
              obj &&
              obj.generated_query &&
              typeof obj.generated_query === "object"
                ? (obj.generated_query as Record<string, unknown>)
                : null;
            const query =
              obj && typeof obj.query === "string"
                ? obj.query
                : genObj && typeof genObj.query === "string"
                ? genObj.query
                : obj &&
                  obj.execution &&
                  typeof obj.execution === "object" &&
                  typeof (obj.execution as Record<string, unknown>).query === "string"
                ? String((obj.execution as Record<string, unknown>).query)
                : null;
            const boundary =
              obj && obj.boundary && typeof obj.boundary === "object"
                ? (obj.boundary as BoundaryReceipt)
                : null;
            const turnKey = `${i}-${t.question}`;
            const answerText =
              obj && typeof obj.answer === "string" ? obj.answer : null;

            return (
              <div
                key={i}
                className="overflow-hidden rounded-xl border border-[var(--border)] bg-[var(--surface)]"
              >
                <div className="flex flex-wrap items-center justify-between gap-2 border-b border-[var(--border)] bg-[var(--surface-elevated)] px-4 py-2.5">
                  <span className="text-sm font-medium text-[var(--text-strong)]">
                    {t.question}
                  </span>
                  <div className="flex items-center gap-1.5">
                    {boundary?.verified_cache_hit && (
                      <span className="inline-flex items-center gap-1 rounded bg-amber-500/15 px-2 py-0.5 text-[10px] font-semibold text-amber-700 dark:text-amber-300">
                        <Zap className="h-3 w-3" /> verified cache · 0 tokens
                      </span>
                    )}
                    {renderBadge(t.mode)}
                    {!t.error && (
                      <div className="inline-flex items-center gap-0.5 ml-1">
                        <button
                          type="button"
                          aria-label="Helpful answer"
                          onClick={() => {
                            setFeedback((prev) => ({ ...prev, [turnKey]: "up" }));
                            if (query && !boundary?.verified_cache_hit) {
                              void verifyQuery(turnKey, t.question, query);
                            }
                          }}
                          className={cn(
                            "rounded p-1 cursor-pointer transition",
                            feedback[turnKey] === "up"
                              ? "bg-emerald-500/15 text-emerald-500"
                              : "text-[var(--muted)] hover:text-emerald-500"
                          )}
                          title="Helpful (auto-verifies generated query for 0-token reuse)"
                        >
                          <ThumbsUp className="h-3.5 w-3.5" />
                        </button>
                        <button
                          type="button"
                          aria-label="Unhelpful answer"
                          onClick={() =>
                            setFeedback((prev) => ({ ...prev, [turnKey]: "down" }))
                          }
                          className={cn(
                            "rounded p-1 cursor-pointer transition",
                            feedback[turnKey] === "down"
                              ? "bg-red-500/15 text-red-500"
                              : "text-[var(--muted)] hover:text-red-500"
                          )}
                          title="Needs improvement"
                        >
                          <ThumbsDown className="h-3.5 w-3.5" />
                        </button>
                      </div>
                    )}
                  </div>
                </div>
                {boundary && (
                  <div className="flex flex-wrap items-center gap-x-3 gap-y-1 border-b border-[var(--border)] bg-[var(--bg)]/60 px-4 py-1.5 text-[10px] text-[var(--muted)]">
                    <span className="inline-flex items-center gap-1 font-medium text-emerald-700 dark:text-emerald-300">
                      <Lock className="h-3 w-3" />
                      {boundary.rows_sent_externally ?? 0} rows sent externally
                    </span>
                    <span>
                      Prompt: {boundary.prompt_bytes_sent ?? 0} B
                    </span>
                    <span>
                      Redacted: {boundary.secrets_redacted ?? 0}
                    </span>
                    {boundary.repair_attempts ? (
                      <span>Self-repairs: {boundary.repair_attempts}</span>
                    ) : null}
                    {boundary.ontology_version && (
                      <span>Ontology v{boundary.ontology_version}</span>
                    )}
                    {boundary.context_snapshot_id && (
                      <span className="font-mono">
                        snap {boundary.context_snapshot_id.slice(0, 10)}
                      </span>
                    )}
                  </div>
                )}
                <div className="space-y-2.5 p-4">
                  {t.error ? (
                    <div className="flex items-start gap-2 text-xs text-[var(--red)]">
                      <AlertCircle className="mt-0.5 h-4 w-4 shrink-0" />
                      <span>{t.error}</span>
                    </div>
                  ) : (
                    <>
                      {answerText && (
                        <div className="rounded-lg border border-[var(--border)] bg-[var(--bg)] px-3 py-2 text-sm text-[var(--text-strong)]">
                          {answerText}
                        </div>
                      )}
                      {query && (
                        <div className="rounded-lg border border-[var(--border)] bg-[var(--bg)] px-3 py-2 space-y-1.5">
                          <div className="flex flex-wrap items-center justify-between gap-2">
                            <div className="text-[10px] font-semibold uppercase tracking-wider text-[var(--muted)]">
                              Generated AikoQL Query
                            </div>
                            {!boundary?.verified_cache_hit && (
                              <button
                                type="button"
                                disabled={verifyingKey === turnKey}
                                onClick={() => void verifyQuery(turnKey, t.question, query)}
                                className="inline-flex items-center gap-1 rounded border border-[var(--border)] bg-[var(--surface)] px-2 py-0.5 text-[10px] font-medium text-[var(--text)] hover:border-emerald-500/50 hover:text-emerald-700 dark:hover:text-emerald-300 cursor-pointer disabled:opacity-50"
                              >
                                <CheckCircle2 className="h-3 w-3" />
                                {verifyingKey === turnKey ? "Verifying..." : "Verify & Cache"}
                              </button>
                            )}
                          </div>
                          <code className="block font-mono text-xs text-[var(--accent)] break-all">
                            {query}
                          </code>
                          {verifiedMsg[turnKey] && (
                            <div className="text-[10px] text-emerald-700 dark:text-emerald-300">
                              {verifiedMsg[turnKey]}
                            </div>
                          )}
                        </div>
                      )}
                      {(() => {
                        const evidenceList =
                          obj && Array.isArray(obj.evidence)
                            ? (obj.evidence as Record<string, unknown>[])
                            : [];
                        if (evidenceList.length > 0) {
                          return (
                            <div className="space-y-2">
                              <div className="text-[11px] font-medium text-[var(--muted)]">
                                {evidenceList.length} evidence excerpt
                                {evidenceList.length === 1 ? "" : "s"}
                              </div>
                              {evidenceList.map((ev, idx) => {
                                const props =
                                  ev.properties &&
                                  typeof ev.properties === "object"
                                    ? (ev.properties as Record<string, unknown>)
                                    : null;
                                const excerpt =
                                  (props && typeof props.excerpt === "string"
                                    ? props.excerpt
                                    : typeof ev.excerpt === "string"
                                    ? ev.excerpt
                                    : JSON.stringify(ev));
                                const koid =
                                  typeof ev.koid === "string" ? ev.koid : "";
                                return (
                                  <div
                                    key={koid || idx}
                                    className="rounded-lg border border-[var(--border)] bg-[var(--bg)] p-3 text-xs space-y-1"
                                  >
                                    {koid && (
                                      <div className="font-mono text-[10px] text-[var(--muted)]">
                                        {koid.slice(0, 16)}…
                                      </div>
                                    )}
                                    <div className="whitespace-pre-wrap break-words text-[var(--text-strong)] leading-relaxed">
                                      {excerpt}
                                    </div>
                                  </div>
                                );
                              })}
                            </div>
                          );
                        }
                        if (obj && Array.isArray(obj.evidence)) {
                          return (
                            <div className="rounded-lg border border-[var(--border)] bg-[var(--bg)] px-3 py-2.5 text-xs text-[var(--muted)]">
                              No matching evidence found for this question.
                            </div>
                          );
                        }
                        return null;
                      })()}
                      <details className="rounded-lg border border-[var(--border)] bg-[var(--bg)]">
                        <summary className="cursor-pointer px-3 py-1.5 text-[11px] font-medium text-[var(--muted)] hover:text-[var(--text)]">
                          Raw JSON
                        </summary>
                        <pre className="max-h-72 overflow-auto whitespace-pre-wrap break-words border-t border-[var(--border)] p-3 font-mono text-[11px] text-[var(--text)]">
                          {typeof t.result === "string"
                            ? t.result
                            : JSON.stringify(t.result, null, 2)}
                        </pre>
                      </details>
                    </>
                  )}
                </div>
              </div>
            );
          })
        )}
      </div>
    </div>
  );
}
