import { useCallback, useEffect, useRef, useState, type FormEvent } from "react";
import {
  Cpu,
  Cloud,
  Sparkles,
  ShieldCheck,
  Plug,
  Unplug,
  AlertCircle,
  CheckCircle2,
  X,
} from "lucide-react";
import { apiGet, apiPost, apiPut } from "@/lib/api";
import { cn } from "@/lib/utils";

export type ChatProvider = "local" | "huggingface" | "openai_compatible";

export interface ChatStatus {
  enabled?: boolean;
  provider?: string | null;
  model?: string | null;
  reachable?: boolean | null;
}

interface ChatConfig {
  configured?: boolean;
  provider?: ChatProvider;
  model?: string;
}

interface KeyEnvelope {
  algorithm: string;
  key_id: string;
  public_key: string;
}

interface TenantPolicy {
  tenant?: string;
  mode?: "byo_llm" | "zero_row_only" | "local_only";
  monthly_prompt_bytes_cap?: number;
  prompt_bytes_used?: number;
}

interface ModelConnectionCardProps {
  tenant?: string;
  status: ChatStatus | null;
  onStatusChange: () => void;
  onClose?: () => void;
}

const PROVIDER_META: Record<
  ChatProvider,
  {
    label: string;
    subtitle: string;
    defaultEndpoint: string;
    keyRequired: boolean;
    help: string;
    presets: { label: string; model: string; endpoint?: string }[];
  }
> = {
  local: {
    label: "Local Ollama",
    subtitle: "Free on this server · No API key",
    defaultEndpoint: "http://127.0.0.1:11434",
    keyRequired: false,
    help: "Runs locally via Ollama on the AikoQL server device (loopback only). Zero API cost and zero data leaves your machine.",
    presets: [
      { label: "Qwen 2.5 1.5B Router", model: "qwen2.5:1.5b" },
      { label: "Qwen 2.5 3B", model: "qwen2.5:3b" },
      { label: "Llama 3.2 3B", model: "llama3.2:3b" },
    ],
  },
  huggingface: {
    label: "Hugging Face",
    subtitle: "Inference Providers router",
    defaultEndpoint: "",
    keyRequired: true,
    help: "Uses the Hugging Face Inference Providers router. Enter any Hub model ID, optionally with a provider suffix like :deepinfra.",
    presets: [
      { label: "Phi-4 (deepinfra)", model: "microsoft/phi-4:deepinfra" },
      { label: "Qwen 2.5 7B", model: "Qwen/Qwen2.5-7B-Instruct" },
    ],
  },
  openai_compatible: {
    label: "OpenAI / Compatible",
    subtitle: "OpenAI, Gemini, OpenRouter, vLLM",
    defaultEndpoint: "https://api.openai.com",
    keyRequired: true,
    help: "Any HTTPS OpenAI-compatible Chat Completions endpoint. AikoQL sends only schema (or redacted excerpts) — never raw DB rows in Smart Ask.",
    presets: [
      {
        label: "OpenAI gpt-4.1-mini",
        model: "gpt-4.1-mini",
        endpoint: "https://api.openai.com",
      },
      {
        label: "Gemini 2.5 Flash",
        model: "gemini-2.5-flash",
        endpoint: "https://generativelanguage.googleapis.com/v1beta/openai",
      },
      {
        label: "OpenRouter",
        model: "openai/gpt-4.1-mini",
        endpoint: "https://openrouter.ai/api",
      },
    ],
  },
};

function encodeBase64(bytes: ArrayBuffer | Uint8Array): string {
  const view = bytes instanceof Uint8Array ? bytes : new Uint8Array(bytes);
  let binary = "";
  for (let i = 0; i < view.length; i++) {
    binary += String.fromCharCode(view[i]);
  }
  return btoa(binary);
}

function decodeBase64(value: string): Uint8Array {
  const binary = atob(value);
  const out = new Uint8Array(binary.length);
  for (let i = 0; i < binary.length; i++) {
    out[i] = binary.charCodeAt(i);
  }
  return out;
}

function supportsMlKem(): boolean {
  try {
    const sc = (
      globalThis as { SubtleCrypto?: { supports?: (...args: string[]) => boolean } }
    ).SubtleCrypto;
    return Boolean(
      window.isSecureContext &&
        sc?.supports &&
        sc.supports("encapsulateKey", "ML-KEM-768", "AES-GCM")
    );
  } catch {
    return false;
  }
}

async function sealChatCredential(secret: string) {
  if (!supportsMlKem()) {
    throw new Error(
      "This browser cannot protect provider keys with ML-KEM-768. Use a supported secure browser (or Local Ollama without an API key); the key was not sent."
    );
  }
  const envRes = await apiGet<{ data?: KeyEnvelope } | KeyEnvelope>(
    "/api/v1/chat/key-envelope",
    { skipAuthRedirect: true }
  );
  const envelope =
    envRes && typeof envRes === "object" && "data" in envRes && envRes.data
      ? envRes.data
      : (envRes as KeyEnvelope);
  if (envelope.algorithm !== "ML-KEM-768 + AES-256-GCM") {
    throw new Error("Server offered an unsupported credential encryption method.");
  }

  // TypeScript's lib.dom may not include ML-KEM-768 yet, so use minimal runtime cast.
  const subtle = crypto.subtle as unknown as {
    importKey: (...args: unknown[]) => Promise<CryptoKey>;
    encapsulateKey: (
      ...args: unknown[]
    ) => Promise<{ sharedKey: CryptoKey; ciphertext: ArrayBuffer }>;
    encrypt: (...args: unknown[]) => Promise<ArrayBuffer>;
  };
  const publicBytes = decodeBase64(envelope.public_key);
  const publicKey = await subtle.importKey(
    "raw-public",
    publicBytes,
    { name: "ML-KEM-768" },
    false,
    ["encapsulateKey"]
  );
  const encapsulated = await subtle.encapsulateKey(
    "ML-KEM-768",
    publicKey,
    "AES-GCM",
    false,
    ["encrypt"]
  );
  const nonce = crypto.getRandomValues(new Uint8Array(12));
  const additionalData = new TextEncoder().encode(
    `aikoql-studio-chat-key:v1:${envelope.key_id}`
  );
  const ciphertext = await subtle.encrypt(
    { name: "AES-GCM", iv: nonce, additionalData, tagLength: 128 },
    encapsulated.sharedKey,
    new TextEncoder().encode(secret)
  );
  return {
    key_id: envelope.key_id,
    kem_ciphertext: encodeBase64(encapsulated.ciphertext),
    nonce: encodeBase64(nonce),
    ciphertext: encodeBase64(ciphertext),
  };
}

export function ModelConnectionCard({
  tenant,
  status,
  onStatusChange,
  onClose,
}: ModelConnectionCardProps) {
  const [isAdmin, setIsAdmin] = useState<boolean | null>(null);
  const [provider, setProvider] = useState<ChatProvider>("local");
  const [model, setModel] = useState("qwen2.5:1.5b");
  const [endpoint, setEndpoint] = useState("http://127.0.0.1:11434");
  const [apiKey, setApiKey] = useState("");
  const [busy, setBusy] = useState(false);
  const [policyMode, setPolicyMode] = useState<
    "byo_llm" | "zero_row_only" | "local_only"
  >("byo_llm");
  const [policyCap, setPolicyCap] = useState("0");
  const [policyUsed, setPolicyUsed] = useState(0);
  const [savingPolicy, setSavingPolicy] = useState(false);
  const [message, setMessage] = useState<{
    kind: "ok" | "err";
    text: string;
  } | null>(null);
  const mountedRef = useRef(true);

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);

  const loadConfig = useCallback(async () => {
    const headers = tenant ? { "X-Aikoql-Tenant": tenant } : undefined;
    try {
      const me = await apiGet<{ roles?: string[] }>("/api/session", {
        skipAuthRedirect: true,
      });
      if (!mountedRef.current) return;
      const admin = Array.isArray(me.roles) && me.roles.includes("admin");
      setIsAdmin(admin);
      if (!admin) return;
      const [res, polRes] = await Promise.all([
        apiGet<{ data?: ChatConfig } | ChatConfig>("/api/v1/chat/config", {
          skipAuthRedirect: true,
        }),
        apiGet<{ data?: TenantPolicy } | TenantPolicy>(
          "/api/v1/intelligence/policy",
          { headers, skipAuthRedirect: true }
        ).catch(() => null),
      ]);
      if (!mountedRef.current) return;
      const cfg =
        res && typeof res === "object" && "data" in res && res.data
          ? res.data
          : (res as ChatConfig);
      if (cfg?.configured && cfg.provider && cfg.provider in PROVIDER_META) {
        setProvider(cfg.provider);
        setEndpoint(PROVIDER_META[cfg.provider].defaultEndpoint);
        if (cfg.model) setModel(cfg.model);
      }
      if (polRes && typeof polRes === "object") {
        const pol =
          "data" in polRes && polRes.data
            ? polRes.data
            : (polRes as TenantPolicy);
        if (
          pol.mode === "byo_llm" ||
          pol.mode === "zero_row_only" ||
          pol.mode === "local_only"
        ) {
          setPolicyMode(pol.mode);
        }
        setPolicyCap(String(pol.monthly_prompt_bytes_cap ?? 0));
        setPolicyUsed(pol.prompt_bytes_used ?? 0);
      }
    } catch {
      if (mountedRef.current) setIsAdmin(false);
    }
  }, [tenant]);

  const handleSavePolicy = async () => {
    const capNum = Number(policyCap);
    if (!Number.isFinite(capNum) || capNum < 0) {
      setMessage({
        kind: "err",
        text: "Monthly prompt-byte cap must be 0 or a positive integer.",
      });
      return;
    }
    setSavingPolicy(true);
    setMessage(null);
    const headers = tenant ? { "X-Aikoql-Tenant": tenant } : undefined;
    try {
      const res = await apiPut<{ data?: TenantPolicy } | TenantPolicy>(
        "/api/v1/intelligence/policy",
        {
          mode: policyMode,
          monthly_prompt_bytes_cap: Math.floor(capNum),
        },
        { headers, skipAuthRedirect: true }
      );
      if (!mountedRef.current) return;
      const pol =
        res && typeof res === "object" && "data" in res && res.data
          ? res.data
          : (res as TenantPolicy);
      setPolicyUsed(pol.prompt_bytes_used ?? 0);
      setPolicyCap(String(pol.monthly_prompt_bytes_cap ?? Math.floor(capNum)));
      setMessage({
        kind: "ok",
        text: `Tenant LLM policy saved (${pol.mode ?? policyMode}).`,
      });
    } catch (err) {
      if (!mountedRef.current) return;
      setMessage({
        kind: "err",
        text:
          err instanceof Error ? err.message : "Could not save tenant policy.",
      });
    } finally {
      if (mountedRef.current) setSavingPolicy(false);
    }
  };

  useEffect(() => {
    void loadConfig();
  }, [loadConfig]);

  const selectProvider = (next: ChatProvider) => {
    setProvider(next);
    setMessage(null);
    const meta = PROVIDER_META[next];
    if (next === "local") {
      setEndpoint("http://127.0.0.1:11434");
    } else if (next === "openai_compatible") {
      if (!endpoint || endpoint.startsWith("http://127.0.0.1")) {
        setEndpoint(meta.defaultEndpoint);
      }
    } else {
      setEndpoint("");
    }
    const allPresetModels = Object.values(PROVIDER_META).flatMap((p) =>
      p.presets.map((x) => x.model)
    );
    if (
      meta.presets.length > 0 &&
      (!model.trim() || allPresetModels.includes(model.trim()))
    ) {
      setModel(meta.presets[0].model);
    }
  };

  const handleConnect = async (e: FormEvent) => {
    e.preventDefault();
    const trimmedModel = model.trim();
    if (!trimmedModel) {
      setMessage({ kind: "err", text: "Enter or pick a model ID first." });
      return;
    }
    const meta = PROVIDER_META[provider];
    const secret = apiKey.trim();
    setApiKey(""); // Clear immediately from component state
    if (meta.keyRequired && !secret) {
      setMessage({
        kind: "err",
        text: `An API key is required for ${meta.label}.`,
      });
      return;
    }

    setBusy(true);
    setMessage(null);
    try {
      const credential = secret ? await sealChatCredential(secret) : null;
      const body = {
        provider,
        model: trimmedModel,
        endpoint: provider === "huggingface" ? null : endpoint.trim(),
        credential,
      };
      const res = await apiPost<{
        data?: { provider?: string; model?: string };
      }>("/api/v1/chat/connect", body, { skipAuthRedirect: true });
      if (!mountedRef.current) return;
      const connected =
        res && typeof res === "object" && "data" in res && res.data
          ? res.data
          : (res as { provider?: string; model?: string });
      setMessage({
        kind: "ok",
        text: `Connected to ${connected.provider ?? provider} · ${connected.model ?? trimmedModel}.`,
      });
      onStatusChange();
    } catch (err) {
      if (!mountedRef.current) return;
      setMessage({
        kind: "err",
        text: err instanceof Error ? err.message : "Could not connect provider.",
      });
    } finally {
      if (mountedRef.current) setBusy(false);
    }
  };

  const handleDisconnect = async () => {
    setBusy(true);
    setMessage(null);
    try {
      await apiPost("/api/v1/chat/disconnect", {}, { skipAuthRedirect: true });
      if (!mountedRef.current) return;
      setApiKey("");
      setMessage({
        kind: "ok",
        text: "Model disconnected for this server session.",
      });
      onStatusChange();
    } catch (err) {
      if (!mountedRef.current) return;
      setMessage({
        kind: "err",
        text: err instanceof Error ? err.message : "Could not disconnect.",
      });
    } finally {
      if (mountedRef.current) setBusy(false);
    }
  };

  if (isAdmin === null) {
    return (
      <div className="rounded-xl border border-[var(--border)] bg-[var(--surface)] px-4 py-3 text-xs text-[var(--muted)]">
        Checking permissions…
      </div>
    );
  }

  if (!isAdmin) {
    return (
      <div className="rounded-xl border border-[var(--border)] bg-[var(--surface)] px-4 py-3 text-xs text-[var(--muted)]">
        An administrator can configure a local or external LLM provider here.
        Document Evidence Only mode works without a model.
      </div>
    );
  }

  const meta = PROVIDER_META[provider];
  const mlKemAvailable = supportsMlKem();

  return (
    <div className="rounded-xl border border-[var(--border)] bg-[var(--surface)] p-4 space-y-4">
      <div className="flex items-start justify-between gap-2">
        <div>
          <h3 className="text-sm font-semibold text-[var(--text-strong)]">
            LLM Provider & Model Connection
          </h3>
          <p className="text-xs text-[var(--muted)]">
            Choose a free local model for zero-cost routing, or connect your
            enterprise BYO-LLM. Settings stay in server memory only.
          </p>
        </div>
        {onClose && (
          <button
            type="button"
            onClick={onClose}
            aria-label="Close model connection panel"
            className="rounded-md p-1 text-[var(--muted)] hover:bg-[var(--surface-elevated)] hover:text-[var(--text)] cursor-pointer"
          >
            <X className="h-4 w-4" />
          </button>
        )}
      </div>

      {/* 3-Card Visual Provider Picker */}
      <div className="grid grid-cols-1 gap-2.5 sm:grid-cols-3">
        {(
          [
            ["local", Cpu],
            ["huggingface", Sparkles],
            ["openai_compatible", Cloud],
          ] as const
        ).map(([id, Icon]) => {
          const info = PROVIDER_META[id];
          const active = provider === id;
          return (
            <button
              key={id}
              type="button"
              onClick={() => selectProvider(id)}
              className={cn(
                "rounded-lg border p-3 text-left transition cursor-pointer",
                active
                  ? "border-[var(--accent)] bg-[var(--accent-soft)]/50 ring-1 ring-[var(--accent)]/40"
                  : "border-[var(--border)] bg-[var(--bg)] hover:border-[var(--border-strong)]"
              )}
            >
              <div className="flex items-center gap-1.5 text-xs font-semibold text-[var(--text-strong)]">
                <Icon
                  className={cn(
                    "h-3.5 w-3.5",
                    active ? "text-[var(--accent)]" : "text-[var(--muted)]"
                  )}
                />
                {info.label}
              </div>
              <div className="mt-1 text-[11px] text-[var(--muted)]">
                {info.subtitle}
              </div>
            </button>
          );
        })}
      </div>

      <p className="text-[11px] text-[var(--muted)]">{meta.help}</p>

      {/* Quick Presets */}
      <div className="flex flex-wrap items-center gap-1.5">
        <span className="text-[10px] font-semibold uppercase tracking-wider text-[var(--muted)] mr-1">
          Presets:
        </span>
        {meta.presets.map((preset) => (
          <button
            key={preset.label}
            type="button"
            onClick={() => {
              setModel(preset.model);
              if (preset.endpoint) setEndpoint(preset.endpoint);
            }}
            className="rounded-full border border-[var(--border)] bg-[var(--bg)] px-2.5 py-0.5 text-[11px] text-[var(--text)] hover:border-[var(--accent)] hover:text-[var(--accent)] cursor-pointer"
          >
            {preset.label}
          </button>
        ))}
      </div>

      <form onSubmit={handleConnect} className="space-y-3">
        <div className="grid grid-cols-1 gap-3 sm:grid-cols-2">
          <label className="space-y-1 text-xs">
            <span className="font-medium text-[var(--text)]">Model ID</span>
            <input
              type="text"
              value={model}
              onChange={(e) => setModel(e.target.value)}
              placeholder={meta.presets[0]?.model ?? "model-id"}
              className="w-full rounded-md border border-[var(--border)] bg-[var(--bg)] px-2.5 py-1.5 font-mono text-xs text-[var(--text-strong)] focus:border-[var(--accent)] focus:outline-none"
            />
          </label>

          {provider !== "huggingface" && (
            <label className="space-y-1 text-xs">
              <span className="font-medium text-[var(--text)]">
                Endpoint URL
              </span>
              <input
                type="url"
                value={endpoint}
                onChange={(e) => setEndpoint(e.target.value)}
                placeholder={meta.defaultEndpoint}
                className="w-full rounded-md border border-[var(--border)] bg-[var(--bg)] px-2.5 py-1.5 font-mono text-xs text-[var(--text-strong)] focus:border-[var(--accent)] focus:outline-none"
              />
            </label>
          )}
        </div>

        <label className="block space-y-1 text-xs">
          <span className="flex items-center justify-between font-medium text-[var(--text)]">
            <span>
              API Key{" "}
              {!meta.keyRequired && (
                <span className="text-[var(--muted)] font-normal">
                  (optional for local)
                </span>
              )}
            </span>
            <span className="inline-flex items-center gap-1 text-[10px] font-normal text-emerald-700 dark:text-emerald-300">
              <ShieldCheck className="h-3 w-3" /> ML-KEM-768 + AES-256-GCM
            </span>
          </span>
          <input
            type="password"
            value={apiKey}
            onChange={(e) => setApiKey(e.target.value)}
            autoComplete="off"
            placeholder={
              meta.keyRequired
                ? "Paste API key (encrypted in browser, never stored on disk)"
                : "Leave blank for Local Ollama"
            }
            className="w-full rounded-md border border-[var(--border)] bg-[var(--bg)] px-2.5 py-1.5 font-mono text-xs text-[var(--text-strong)] focus:border-[var(--accent)] focus:outline-none"
          />
        </label>

        {!mlKemAvailable && (meta.keyRequired || apiKey.length > 0) && (
          <div className="flex items-start gap-2 rounded-lg border border-amber-500/30 bg-amber-500/10 px-3 py-2 text-[11px] text-amber-800 dark:text-amber-300">
            <AlertCircle className="mt-0.5 h-3.5 w-3.5 shrink-0" />
            <span>
              This browser does not expose WebCrypto ML-KEM-768 yet, so external
              API keys cannot be sealed from this tab. Use Local Ollama here or
              configure <code className="font-mono">[chat]</code> in{" "}
              <code className="font-mono">aikoql.toml</code>.
            </span>
          </div>
        )}

        {message && (
          <div
            className={cn(
              "flex items-start gap-2 rounded-lg border px-3 py-2 text-xs",
              message.kind === "ok"
                ? "border-emerald-500/30 bg-emerald-500/10 text-emerald-800 dark:text-emerald-300"
                : "border-[var(--red)]/40 bg-[var(--red-soft)] text-[var(--red)]"
            )}
          >
            {message.kind === "ok" ? (
              <CheckCircle2 className="mt-0.5 h-3.5 w-3.5 shrink-0" />
            ) : (
              <AlertCircle className="mt-0.5 h-3.5 w-3.5 shrink-0" />
            )}
            <span>{message.text}</span>
          </div>
        )}

        <div className="flex flex-wrap items-center gap-2 pt-1">
          <button
            type="submit"
            disabled={busy}
            className="inline-flex items-center gap-1.5 rounded-md bg-[var(--accent)] px-3.5 py-1.5 text-xs font-semibold text-[var(--on-accent)] hover:bg-[var(--accent-hover)] disabled:opacity-50 cursor-pointer"
          >
            <Plug className="h-3.5 w-3.5" />
            {busy ? "Testing..." : "Test & Connect"}
          </button>
          {status?.enabled && (
            <button
              type="button"
              disabled={busy}
              onClick={() => void handleDisconnect()}
              className="inline-flex items-center gap-1.5 rounded-md border border-[var(--border)] bg-[var(--surface-elevated)] px-3 py-1.5 text-xs font-medium text-[var(--text)] hover:border-[var(--red)] hover:text-[var(--red)] disabled:opacity-50 cursor-pointer"
            >
              <Unplug className="h-3.5 w-3.5" />
              Disconnect
            </button>
          )}
        </div>
      </form>

      {/* Tenant LLM Policy & Spend Ceiling */}
      <div className="border-t border-[var(--border)] pt-3 space-y-2.5">
        <div className="flex flex-wrap items-center justify-between gap-2">
          <div>
            <div className="text-xs font-semibold text-[var(--text-strong)]">
              Tenant LLM Policy & Spend Ceiling
            </div>
            <div className="text-[11px] text-[var(--muted)]">
              Enforce air-gapped local-only routing or cap external prompt bytes
              for {tenant ? `tenant "${tenant}"` : "the default scope"}.
            </div>
          </div>
          <span className="rounded bg-[var(--bg)] px-2 py-0.5 font-mono text-[10px] text-[var(--muted)] border border-[var(--border)]">
            Used: {policyUsed.toLocaleString()} B
          </span>
        </div>
        <div className="flex flex-wrap items-end gap-2.5">
          <label className="space-y-1 text-xs">
            <span className="font-medium text-[var(--text)]">Policy Mode</span>
            <select
              aria-label="Tenant LLM policy mode"
              value={policyMode}
              onChange={(e) =>
                setPolicyMode(
                  e.target.value as "byo_llm" | "zero_row_only" | "local_only"
                )
              }
              className="block rounded-md border border-[var(--border)] bg-[var(--bg)] px-2.5 py-1.5 text-xs text-[var(--text-strong)]"
            >
              <option value="byo_llm">BYO-LLM Allowed</option>
              <option value="zero_row_only">Zero-Row Smart Ask Only</option>
              <option value="local_only">Local Only (Air-gapped)</option>
            </select>
          </label>
          <label className="space-y-1 text-xs">
            <span className="font-medium text-[var(--text)]">
              Monthly Prompt Cap (bytes, 0 = unlimited)
            </span>
            <input
              type="number"
              min={0}
              step={1000}
              value={policyCap}
              onChange={(e) => setPolicyCap(e.target.value)}
              className="block w-44 rounded-md border border-[var(--border)] bg-[var(--bg)] px-2.5 py-1.5 font-mono text-xs text-[var(--text-strong)]"
            />
          </label>
          <button
            type="button"
            disabled={savingPolicy}
            onClick={() => void handleSavePolicy()}
            className="rounded-md border border-[var(--border)] bg-[var(--surface-elevated)] px-3 py-1.5 text-xs font-medium text-[var(--text-strong)] hover:border-[var(--accent)] hover:text-[var(--accent)] disabled:opacity-50 cursor-pointer"
          >
            {savingPolicy ? "Saving..." : "Save Policy"}
          </button>
        </div>
      </div>
    </div>
  );
}
