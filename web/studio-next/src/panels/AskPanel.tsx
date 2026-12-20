import { useEffect, useState, type FormEvent } from "react";
import { Send, Sparkles, AlertCircle } from "lucide-react";
import { apiGet, apiPost } from "@/lib/api";

interface AskPanelProps {
  tenant: string;
}

interface ChatTurn {
  question: string;
  answer: unknown;
  error?: string;
}

export function AskPanel({ tenant }: AskPanelProps) {
  const [question, setQuestion] = useState("");
  const [status, setStatus] = useState<unknown>(null);
  const [turns, setTurns] = useState<ChatTurn[]>([]);
  const [asking, setAsking] = useState(false);

  useEffect(() => {
    apiGet<{ data?: unknown }>("/api/v1/chat/status")
      .then((res) => setStatus(res.data ?? res))
      .catch(() => setStatus(null));
  }, []);

  const submit = async (e: FormEvent) => {
    e.preventDefault();
    const q = question.trim();
    if (!q) return;
    setAsking(true);
    setQuestion("");
    try {
      const res = await apiPost<{ data?: unknown }>(
        "/api/v1/chat",
        tenant ? { question: q, tenant } : { question: q }
      );
      setTurns((prev) => [{ question: q, answer: res.data ?? res }, ...prev]);
    } catch (err) {
      setTurns((prev) => [
        {
          question: q,
          answer: null,
          error: err instanceof Error ? err.message : "Ask request failed",
        },
        ...prev,
      ]);
    } finally {
      setAsking(false);
    }
  };

  return (
    <div className="space-y-4">
      <div className="flex flex-wrap items-center justify-between gap-2">
        <div>
          <h2 className="text-base font-semibold text-[var(--text-strong)]">
            Ask Knowledge Graph
          </h2>
          <p className="text-xs text-[var(--muted)]">
            Grounded natural-language answers powered by{" "}
            <code className="font-mono">POST /api/v1/chat</code>.
          </p>
        </div>
        {status !== null && (
          <span className="rounded-full bg-[var(--surface-elevated)] px-2.5 py-1 text-[11px] font-mono text-[var(--muted)]">
            chat ready
          </span>
        )}
      </div>

      <form onSubmit={submit} className="flex gap-2">
        <input
          value={question}
          onChange={(e) => setQuestion(e.target.value)}
          placeholder="Ask a question about your knowledge graph..."
          className="flex-1 rounded-lg border border-[var(--border)] bg-[var(--surface)] px-3.5 py-2.5 text-sm text-[var(--text-strong)] placeholder:text-[var(--muted)] focus:border-[var(--accent)] focus:outline-none"
        />
        <button
          type="submit"
          disabled={asking || !question.trim()}
          className="inline-flex items-center gap-1.5 rounded-lg bg-[var(--accent)] px-4 py-2.5 text-xs font-semibold text-[var(--on-accent)] hover:bg-[var(--accent-hover)] disabled:opacity-50 cursor-pointer"
        >
          <Send className="h-3.5 w-3.5" />
          {asking ? "Thinking..." : "Ask"}
        </button>
      </form>

      <div className="space-y-3">
        {turns.length === 0 ? (
          <div className="rounded-xl border border-dashed border-[var(--border-strong)] bg-[var(--surface)] px-6 py-10 text-center text-sm text-[var(--muted)]">
            <Sparkles className="mx-auto mb-2 h-5 w-5 text-[var(--accent)]" />
            Ask a question to get grounded, provenance-backed answers.
          </div>
        ) : (
          turns.map((t, i) => (
            <div
              key={i}
              className="overflow-hidden rounded-xl border border-[var(--border)] bg-[var(--surface)]"
            >
              <div className="border-b border-[var(--border)] bg-[var(--surface-elevated)] px-4 py-2.5 text-sm font-medium text-[var(--text-strong)]">
                {t.question}
              </div>
              <div className="p-4">
                {t.error ? (
                  <div className="flex items-start gap-2 text-xs text-[var(--red)]">
                    <AlertCircle className="mt-0.5 h-4 w-4 shrink-0" />
                    <span>{t.error}</span>
                  </div>
                ) : (
                  <pre className="max-h-72 overflow-auto font-mono text-xs text-[var(--text)]">
                    {typeof t.answer === "string"
                      ? t.answer
                      : JSON.stringify(t.answer, null, 2)}
                  </pre>
                )}
              </div>
            </div>
          ))
        )}
      </div>
    </div>
  );
}
