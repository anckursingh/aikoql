import { useEffect, useState, type FormEvent } from "react";
import { Database, Lock, AlertCircle } from "lucide-react";
import { apiGet, apiPost } from "@/lib/api";

interface LoginViewProps {
  initialError?: string;
  onSuccess: () => void;
}

export function LoginView({ initialError, onSuccess }: LoginViewProps) {
  const [username, setUsername] = useState("");
  const [password, setPassword] = useState("");
  const [error, setError] = useState(initialError ?? "");
  const [submitting, setSubmitting] = useState(false);
  const [options, setOptions] = useState<{ sso?: boolean; cloud_url?: string }>();
  useEffect(() => {
    let active = true;
    apiGet<{ sso?: boolean; cloud_url?: string }>("/api/login/options", { skipAuthRedirect: true })
      .then(value => { if (active) setOptions(value); })
      .catch(() => {});
    return () => { active = false; };
  }, []);


  const handleSubmit = async (e: FormEvent) => {
    e.preventDefault();
    setError("");
    setSubmitting(true);
    try {
      const res = await apiPost<{ token?: string; error?: string }>(
        "/api/login",
        { username: username.trim(), password },
        { skipAuthRedirect: true }
      );
      if (res.token) {
        onSuccess();
      } else {
        setError(res.error ?? "Invalid credentials");
      }
    } catch (err) {
      setError(err instanceof Error ? err.message : "Sign-in failed");
    } finally {
      setSubmitting(false);
    }
  };

  return (
    <div className="flex min-h-screen items-center justify-center bg-[var(--bg)] p-4">
      <div className="w-full max-w-sm rounded-2xl border border-[var(--border)] bg-[var(--surface)] p-7 shadow-xl">
        <div className="mb-6 flex items-center gap-3">
          <div className="flex h-10 w-10 items-center justify-center rounded-xl bg-[var(--accent-soft)] text-[var(--accent)]">
            <Database className="h-5 w-5" />
          </div>
          <div>
            <h1 className="text-lg font-semibold text-[var(--text-strong)]">
              Aikoql Studio
            </h1>
            <p className="text-xs text-[var(--muted)]">
              Knowledge OS Console · Next
            </p>
          </div>
        </div>

        {error && (
          <div
            role="alert"
            className="mb-4 flex items-start gap-2 rounded-lg border border-[var(--red)]/40 bg-[var(--red-soft)] px-3 py-2 text-xs text-[var(--red)]"
          >
            <AlertCircle className="mt-0.5 h-3.5 w-3.5 shrink-0" />
            <span>{error}</span>
          </div>
        )}

        <form onSubmit={handleSubmit} className="space-y-4">
          <div>
            <label
              htmlFor="login-username"
              className="mb-1.5 block text-xs font-medium text-[var(--muted)]"
            >
              Username
            </label>
            <input
              id="login-username"
              type="text"
              autoComplete="username"
              autoFocus
              required
              value={username}
              onChange={(e) => setUsername(e.target.value)}
              className="w-full rounded-lg border border-[var(--border)] bg-[var(--bg)] px-3 py-2 text-sm text-[var(--text-strong)] placeholder:text-[var(--muted)] focus:border-[var(--accent)] focus:outline-none"
              placeholder="admin"
            />
          </div>

          <div>
            <label
              htmlFor="login-password"
              className="mb-1.5 block text-xs font-medium text-[var(--muted)]"
            >
              Password
            </label>
            <input
              id="login-password"
              type="password"
              autoComplete="current-password"
              required
              value={password}
              onChange={(e) => setPassword(e.target.value)}
              className="w-full rounded-lg border border-[var(--border)] bg-[var(--bg)] px-3 py-2 text-sm text-[var(--text-strong)] placeholder:text-[var(--muted)] focus:border-[var(--accent)] focus:outline-none"
              placeholder="••••••••"
            />
          </div>

          <button
            type="submit"
            disabled={submitting}
            className="flex w-full items-center justify-center gap-2 rounded-lg bg-[var(--accent)] px-4 py-2 text-sm font-semibold text-[var(--on-accent)] transition-colors hover:bg-[var(--accent-hover)] disabled:opacity-60 cursor-pointer"
          >
            <Lock className="h-3.5 w-3.5" />
            {submitting ? "Signing in..." : "Sign in"}
          </button>
        </form>

        {(options?.cloud_url || options?.sso) && (
          <div className="mt-5 flex items-center justify-end gap-3 border-t border-[var(--border)] pt-4 text-xs text-[var(--muted)]">
            {options.cloud_url && <a href={options.cloud_url}>Open Cloud Console</a>}
            {options.sso && <a href="/api/login/sso">Sign in with SSO</a>}
          </div>
        )}
      </div>
    </div>
  );
}
