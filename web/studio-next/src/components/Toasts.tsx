import { X, CheckCircle2, AlertCircle, Info } from "lucide-react";
import type { ToastItem } from "@/types";
import { cn } from "@/lib/utils";

interface ToastsProps {
  items: ToastItem[];
  onDismiss: (id: string) => void;
}

export function Toasts({ items, onDismiss }: ToastsProps) {
  if (items.length === 0) return null;
  return (
    <div
      aria-live="polite"
      className="fixed bottom-4 right-4 z-50 flex w-[min(360px,92vw)] flex-col gap-2"
    >
      {items.map((t) => (
        <div
          key={t.id}
          role={t.kind === "error" ? "alert" : "status"}
          className={cn(
            "flex items-start gap-2.5 rounded-lg border px-3.5 py-2.5 text-xs shadow-lg backdrop-blur-sm",
            t.kind === "error" &&
              "border-[var(--red)]/40 bg-[var(--surface)] text-[var(--red)]",
            t.kind === "success" &&
              "border-[var(--green)]/40 bg-[var(--surface)] text-[var(--green)]",
            t.kind === "info" &&
              "border-[var(--border-strong)] bg-[var(--surface)] text-[var(--text-strong)]"
          )}
        >
          {t.kind === "error" && (
            <AlertCircle className="mt-0.5 h-3.5 w-3.5 shrink-0" />
          )}
          {t.kind === "success" && (
            <CheckCircle2 className="mt-0.5 h-3.5 w-3.5 shrink-0" />
          )}
          {t.kind === "info" && (
            <Info className="mt-0.5 h-3.5 w-3.5 shrink-0 text-[var(--accent)]" />
          )}
          <span className="flex-1 text-[var(--text-strong)]">{t.message}</span>
          <button
            type="button"
            aria-label="Dismiss notification"
            onClick={() => onDismiss(t.id)}
            className="text-[var(--muted)] hover:text-[var(--text-strong)] cursor-pointer"
          >
            <X className="h-3.5 w-3.5" />
          </button>
        </div>
      ))}
    </div>
  );
}
