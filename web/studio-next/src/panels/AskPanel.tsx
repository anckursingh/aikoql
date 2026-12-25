import { useCallback, useEffect, useRef, useState, type FormEvent } from "react";
import {
  Send,
  Sparkles,
  AlertCircle,
  ShieldCheck,
  FileText,
  MessageSquare,
  Settings2,
} from "lucide-react";
import { apiGet, apiPost } from "@/lib/api";
import { cn } from "@/lib/utils";
import {
  ModelConnectionCard,
  type ChatStatus,
} from "@/panels/ModelConnectionCard";

type AskMode = "smart" | "evidence" | "chat";

interface AskPanelProps {
  tenant: string;
}

interface AskTurn {
  question: string;
  mode: AskMode;
  result: unknown;
  error?: string;
}

export function AskPanel({ tenant }: AskPanelProps) {
  const [question, setQuestion] = useState("");
  const [mode, setMode] = useState<AskMode>("smart");
  const [status, setStatus] = useState<ChatStatus | null>(null);
  const [showModelConfig, setShowModelConfig] = useState(false);
  const [turns, setTurns] = useState<AskTurn[]>([]);
  const [asking, setAsking] = useState(false);
  const requestSeqRef = useRef(0);
  const statusSeqRef = useRef(0);
  const mountedRef = useRef(true);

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
    setAsking(false);
  }, [tenant]);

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
      if (currentMode === "smart") {
        res = await apiPost<{ data?: unknown }>(
          "/api/v1/intelligence/ask",
          { question: q },
          { headers, skipAuthRedirect: true }
        );
      } else if (currentMode === "evidence") {
        res = await apiPost<{ data?: unknown }>(
          "/api/v1/intelligence/ask",
          { question: q, mode: "documents", evidence_only: true },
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
    if (m === "smart") {
      return (
        <span className="inline-flex items-center gap-1 rounded bg-emerald-500/15 px-2 py-0.5 text-[10px] font-semibold text-emerald-700 dark:text-emerald-300">
          <ShieldCheck className="h-3 w-3" /> zero-row-exfiltration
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
            ["evidence", "Document Evidence Only (0 tokens)", FileText],
            ["chat", "Grounded Chat (Legacy)", MessageSquare],
          ] as const
        ).map(([id, label, Icon]) => (
          <button
            key={id}
            type="button"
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
          <div className="rounded-xl border border-dashed border-[var(--border-strong)] bg-[var(--surface)] px-6 py-10 text-center text-sm text-[var(--muted)]">
            <Sparkles className="mx-auto mb-2 h-5 w-5 text-[var(--accent)]" />
            Default mode executes schema-only queries so database rows stay
            inside AikoQL. Switch to <span className="font-medium text-[var(--text)]">Document Evidence Only</span> to search with zero LLM tokens.
          </div>
        ) : (
          turns.map((t, i) => {
            const obj =
              t.result && typeof t.result === "object"
                ? (t.result as Record<string, unknown>)
                : null;
            const query =
              obj && typeof obj.query === "string"
                ? obj.query
                : obj &&
                  obj.execution &&
                  typeof obj.execution === "object" &&
                  typeof (obj.execution as Record<string, unknown>).query === "string"
                ? String((obj.execution as Record<string, unknown>).query)
                : null;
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
                  {renderBadge(t.mode)}
                </div>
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
                        <div className="rounded-lg border border-[var(--border)] bg-[var(--bg)] px-3 py-2">
                          <div className="mb-1 text-[10px] font-semibold uppercase tracking-wider text-[var(--muted)]">
                            Generated AikoQL Query
                          </div>
                          <code className="font-mono text-xs text-[var(--accent)]">
                            {query}
                          </code>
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
