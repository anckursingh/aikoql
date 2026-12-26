import { Calendar, History } from "lucide-react";
import { cn } from "@/lib/utils";

/**
 * Normalizes a date or datetime-local string into strict AikoQL AS_OF UTC format
 * ("YYYY-MM-DD" or "YYYY-MM-DDTHH:MM:SS", with no Z suffix, offset, or millis).
 */
export function normalizeAsOf(raw: string): string | null {
  const trimmed = raw.trim();
  if (!trimmed) return null;
  const stripped = trimmed
    .replace(/\.\d+/, "")
    .replace(/(Z|[+-]\d{2}:\d{2})$/, "");
  if (/^\d{4}-\d{2}-\d{2}$/.test(stripped)) return stripped;
  if (/^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}$/.test(stripped)) return `${stripped}:00`;
  if (/^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}$/.test(stripped)) return stripped;
  return null;
}

function toUtcInputValue(date: Date): string {
  const pad = (n: number) => String(n).padStart(2, "0");
  return (
    `${date.getUTCFullYear()}-${pad(date.getUTCMonth() + 1)}-${pad(date.getUTCDate())}` +
    `T${pad(date.getUTCHours())}:${pad(date.getUTCMinutes())}:${pad(date.getUTCSeconds())}`
  );
}

interface AsOfDatePickerProps {
  draft: string;
  applied: string | null;
  onDraftChange: (value: string) => void;
  onApply: (normalized: string | null) => void;
  onReset: () => void;
  onInvalid?: () => void;
  label?: string;
}

export function AsOfDatePicker({
  draft,
  applied,
  onDraftChange,
  onApply,
  onReset,
  onInvalid,
  label = "Time Travel (AS_OF UTC)",
}: AsOfDatePickerProps) {
  const applyValue = (raw: string) => {
    if (!raw.trim()) {
      onApply(null);
      return;
    }
    const normalized = normalizeAsOf(raw);
    if (!normalized) {
      onInvalid?.();
      return;
    }
    onApply(normalized);
  };

  const applyOffsetHours = (hoursAgo: number) => {
    const val = toUtcInputValue(new Date(Date.now() - hoursAgo * 3_600_000));
    onDraftChange(val);
    onApply(val);
  };

  return (
    <div className="flex flex-wrap items-center justify-between gap-2 rounded-xl border border-[var(--border)] bg-[var(--surface)] px-3 py-2 text-xs">
      <div className="flex flex-wrap items-center gap-2">
        <History
          className={cn("h-3.5 w-3.5", applied ? "text-amber-400" : "text-[var(--muted)]")}
        />
        <span className="font-medium text-[var(--text)]">{label}</span>
        <div className="relative flex items-center">
          <Calendar className="pointer-events-none absolute left-2 h-3.5 w-3.5 text-[var(--muted)]" />
          <input
            type="datetime-local"
            step={1}
            value={draft}
            onChange={(e) => onDraftChange(e.target.value)}
            onKeyDown={(e) => {
              if (e.key === "Enter") applyValue(draft);
            }}
            aria-label="AS_OF date and time (UTC)"
            className="rounded-md border border-[var(--border)] bg-[var(--bg)] py-1 pl-7 pr-2 font-mono text-[11px] text-[var(--text-strong)] focus:border-[var(--accent)] focus:outline-none [color-scheme:dark] light:[color-scheme:light]"
          />
        </div>
        <button
          type="button"
          onClick={() => applyValue(draft)}
          className="rounded-md border border-[var(--border)] bg-[var(--surface-elevated)] px-2.5 py-1 text-[11px] font-medium text-[var(--text)] hover:border-[var(--accent)] cursor-pointer"
        >
          Apply
        </button>
        <div className="hidden items-center gap-1 md:flex">
          {[
            { label: "1h ago", hours: 1 },
            { label: "24h ago", hours: 24 },
            { label: "7d ago", hours: 24 * 7 },
          ].map((preset) => (
            <button
              key={preset.label}
              type="button"
              onClick={() => applyOffsetHours(preset.hours)}
              className="rounded-md border border-[var(--border)] bg-[var(--bg)] px-2 py-1 text-[10px] font-medium text-[var(--muted)] hover:border-[var(--accent)] hover:text-[var(--text)] cursor-pointer"
            >
              {preset.label}
            </button>
          ))}
        </div>
        {applied && (
          <button
            type="button"
            onClick={onReset}
            className="rounded-md px-2 py-1 text-[11px] font-medium text-amber-300 hover:bg-amber-500/15 cursor-pointer"
          >
            Return to Live
          </button>
        )}
      </div>
      {applied ? (
        <span className="rounded bg-amber-500/15 px-2 py-0.5 font-mono text-[10px] font-semibold text-amber-300">
          HISTORICAL VIEW · AS_OF &quot;{applied}&quot;
        </span>
      ) : (
        <span className="text-[11px] text-[var(--muted)]">Showing live head state</span>
      )}
    </div>
  );
}
