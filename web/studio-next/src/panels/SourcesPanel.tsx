import { SourceGovernance } from "@/panels/GovernanceWorkflows";
import { useCallback, useEffect, useMemo, useState } from "react";
import * as Dialog from "@radix-ui/react-dialog";
import {
  RefreshCw,
  Plug,
  Search,
  Database,
  Layers,
  Copy,
  CheckCircle2,
  Clock,
  X,
  ChevronRight,
  Table2,
  FileBarChart,
  Plus,
  Trash2,
  AlertCircle,
  Loader2,
  Shield,
  Lock,
  Upload,
  Eye,
  EyeOff,
  Link2,
  ChevronDown,
} from "lucide-react";
import { apiGet, apiPost } from "@/lib/api";
import type { P2ConnectorInfo, SourceSummary } from "@/types";
import { DataTable } from "@/components/DataTable";

interface SourcesPanelProps {
  tenant: string;
  onNotify: (kind: "info" | "success" | "error", msg: string) => void;
}

interface RealP2Connector {
  kind: string;
  protocol?: string;
  live_driver_bundled?: boolean;
  required_env?: string[];
  supports_incremental_watermark?: boolean;
  [key: string]: unknown;
}

const CORE_KINDS = [
  {
    kind: "postgres",
    label: "PostgreSQL",
    defaultPort: "5432",
    scheme: "postgresql",
    placeholder: "env:POSTGRES_URL",
    hint: "e.g. env:POSTGRES_URL or file:/run/secrets/pg_url",
  },
  {
    kind: "sqlite",
    label: "SQLite",
    defaultPort: "",
    scheme: "sqlite",
    placeholder: "env:SQLITE_PATH",
    hint: "e.g. env:SQLITE_PATH or file:/path/to/sqlite_ref",
  },
  {
    kind: "clickhouse",
    label: "ClickHouse",
    defaultPort: "8123",
    scheme: "https",
    placeholder: "env:CLICKHOUSE_URL",
    hint: "e.g. env:CLICKHOUSE_URL or file:/run/secrets/ch_url",
  },
  {
    kind: "mongodb",
    label: "MongoDB",
    defaultPort: "27017",
    scheme: "mongodb",
    placeholder: "env:MONGODB_URL",
    hint: "e.g. env:MONGODB_URL or file:/run/secrets/mongo_url",
  },
  {
    kind: "neo4j",
    label: "Neo4j",
    defaultPort: "7687",
    scheme: "bolt+s",
    placeholder: "env:NEO4J_URL",
    hint: "e.g. env:NEO4J_URL or file:/run/secrets/neo4j_url",
  },
] as const;

type CoreKind = (typeof CORE_KINDS)[number]["kind"];
type ConnectMode = "fields" | "uri" | "secret_ref";
type SslMode = "disable" | "prefer" | "require" | "verify-ca" | "verify-full";

interface P2FieldDef {
  key: string;
  label: string;
  placeholder: string;
  required?: boolean;
  defaultValue?: string;
}

const P2_LIVE_FIELDS: Record<string, P2FieldDef[]> = {
  http_rest: [
    { key: "base_url", label: "Base URL", placeholder: "https://data.example.com", required: true },
    { key: "resource", label: "Resource Path", placeholder: "resource/abcd-1234.json" },
    { key: "auth_header", label: "Auth Header (opt.)", placeholder: "Authorization or X-App-Token" },
    { key: "token_env", label: "Token Env Var (opt.)", placeholder: "REST_API_TOKEN" },
  ],
  mysql: [
    { key: "host", label: "Host", placeholder: "127.0.0.1", required: true },
    { key: "port", label: "Port", placeholder: "3306", defaultValue: "3306" },
    { key: "database", label: "Database", placeholder: "analytics", required: true },
    { key: "user", label: "User", placeholder: "readonly_user", required: true },
    { key: "password_env", label: "Password Env Var", placeholder: "MYSQL_PASSWORD", defaultValue: "MYSQL_PASSWORD", required: true },
  ],
  snowflake: [
    { key: "account_url", label: "Account URL", placeholder: "https://acct.snowflakecomputing.com", required: true },
    { key: "database", label: "Database", placeholder: "PROD", required: true },
    { key: "schema", label: "Schema", placeholder: "PUBLIC", defaultValue: "PUBLIC" },
    { key: "warehouse", label: "Warehouse", placeholder: "COMPUTE_WH", required: true },
    { key: "token_env", label: "Token Env Var", placeholder: "SNOWFLAKE_TOKEN", defaultValue: "SNOWFLAKE_TOKEN", required: true },
  ],
  bigquery: [
    { key: "project_id", label: "Project ID", placeholder: "my-gcp-project", required: true },
    { key: "dataset_id", label: "Dataset ID", placeholder: "analytics", required: true },
    { key: "token_env", label: "Token Env Var", placeholder: "BIGQUERY_TOKEN", defaultValue: "BIGQUERY_TOKEN", required: true },
    { key: "table", label: "Table to Discover (opt.)", placeholder: "events" },
  ],
  databricks: [
    { key: "host_url", label: "Workspace URL", placeholder: "https://dbc-123.cloud.databricks.com", required: true },
    { key: "warehouse_id", label: "SQL Warehouse ID", placeholder: "abc123def456", required: true },
    { key: "catalog", label: "Catalog", placeholder: "main", required: true },
    { key: "schema", label: "Schema", placeholder: "default", defaultValue: "default" },
    { key: "token_env", label: "Token Env Var", placeholder: "DATABRICKS_TOKEN", defaultValue: "DATABRICKS_TOKEN", required: true },
  ],
  iceberg_s3: [
    { key: "catalog_url", label: "Iceberg REST Catalog URL", placeholder: "https://catalog.example.com", required: true },
    { key: "namespace", label: "Namespace", placeholder: "sales", required: true },
    { key: "token_env", label: "Token Env Var (opt.)", placeholder: "ICEBERG_TOKEN" },
  ],
};

function tomlSnippet(conn: RealP2Connector, tenant: string): string {
  const envHint =
    conn.required_env?.[0]?.split(/\s+/)[0] ||
    `${conn.kind.toUpperCase()}_URL`;
  return `[[sources]]
name = "src_${conn.kind}"
kind = "${conn.kind}"
url_env = "${envHint}"
tenant = "${tenant || "default"}"
sample_limit = 100
max_containers = 500
timeout_secs = 15`;
}

export function SourcesPanel({ tenant, onNotify }: SourcesPanelProps) {
  const [sources, setSources] = useState<SourceSummary[]>([]);
  const [p2Catalog, setP2Catalog] = useState<RealP2Connector[]>([]);
  const [loading, setLoading] = useState(false);
  const [search, setSearch] = useState("");
  const [busyAction, setBusyAction] = useState<string | null>(null);
  const [detailOutput, setDetailOutput] = useState<{
    source: string;
    title: string;
    data: unknown;
  } | null>(null);
  const [selectedConnector, setSelectedConnector] =
    useState<RealP2Connector | null>(null);
  const [selectedSource, setSelectedSource] = useState<SourceSummary | null>(
    null
  );
  const [connectOpen, setConnectOpen] = useState(false);
  const [connMode, setConnMode] = useState<ConnectMode>("fields");
  const [connName, setConnName] = useState("");
  const [connKind, setConnKind] = useState<CoreKind>("postgres");
  const [connHost, setConnHost] = useState("");
  const [connPort, setConnPort] = useState("5432");
  const [connUser, setConnUser] = useState("");
  const [connPassword, setConnPassword] = useState("");
  const [connShowPass, setConnShowPass] = useState(false);
  const [connPath, setConnPath] = useState("");
  const [connUri, setConnUri] = useState("");
  const [connTlsOpen, setConnTlsOpen] = useState(false);
  const [connSslMode, setConnSslMode] = useState<SslMode>("require");
  const [connTlsSni, setConnTlsSni] = useState("");
  const [connCaCert, setConnCaCert] = useState("");
  const [connClientCert, setConnClientCert] = useState("");
  const [connClientKey, setConnClientKey] = useState("");
  const [connRef, setConnRef] = useState("env:POSTGRES_URL");
  const [connDatabase, setConnDatabase] = useState("");
  const [connSampleLimit, setConnSampleLimit] = useState("100");
  const [connTimeout, setConnTimeout] = useState("15");
  const [connSubmitting, setConnSubmitting] = useState(false);
  const [connError, setConnError] = useState<string | null>(null);
  const [removingName, setRemovingName] = useState<string | null>(null);
  const [p2Values, setP2Values] = useState<Record<string, string>>({});
  const [p2ConnName, setP2ConnName] = useState("");
  const [p2Save, setP2Save] = useState(true);
  const [p2Testing, setP2Testing] = useState(false);
  const [p2Error, setP2Error] = useState<string | null>(null);
  const [p2Result, setP2Result] = useState<unknown>(null);
  const [savedP2, setSavedP2] = useState<Record<string, unknown>[]>([]);

  const loadSavedP2 = useCallback(async () => {
    try {
      const qs = tenant ? `?tenant=${encodeURIComponent(tenant)}` : "";
      const res = await apiGet<{ data?: { saved?: Record<string, unknown>[] }; saved?: Record<string, unknown>[] }>(
        `/api/v1/sources/p2-saved${qs}`
      );
      const list = res?.data?.saved ?? res?.saved;
      setSavedP2(Array.isArray(list) ? list : []);
    } catch {
      setSavedP2([]);
    }
  }, [tenant]);

  const openP2Modal = (conn: RealP2Connector) => {
    const defaults: Record<string, string> = {};
    for (const f of P2_LIVE_FIELDS[conn.kind] ?? []) {
      defaults[f.key] = f.defaultValue ?? "";
    }
    setP2Values(defaults);
    setP2ConnName(`p2_${conn.kind}`);
    setP2Save(true);
    setP2Error(null);
    setP2Result(null);
    setSelectedConnector(conn);
  };

  const handleP2LiveTest = async (e: React.FormEvent) => {
    e.preventDefault();
    if (!selectedConnector) return;
    setP2Testing(true);
    setP2Error(null);
    setP2Result(null);
    try {
      const payload: Record<string, unknown> = {
        kind: selectedConnector.kind,
        name: p2ConnName.trim() || `p2_${selectedConnector.kind}`,
        save: p2Save,
      };
      if (tenant) payload.tenant = tenant;
      for (const f of P2_LIVE_FIELDS[selectedConnector.kind] ?? []) {
        const val = (p2Values[f.key] ?? "").trim();
        if (!val) continue;
        if (f.key === "port") {
          const parsed = Number(val);
          if (!Number.isInteger(parsed) || parsed < 1 || parsed > 65535) {
            setP2Error("Port must be an integer between 1 and 65535.");
            setP2Testing(false);
            return;
          }
          payload.port = parsed;
        } else {
          payload[f.key] = val;
        }
      }
      const res = await apiPost<Record<string, unknown>>(
        "/api/v1/sources/p2-connect",
        payload
      );
      const data = ((res?.data && typeof res.data === "object"
        ? res.data
        : res) ?? {}) as Record<string, unknown>;
      setP2Result(data);
      onNotify(
        "success",
        String(
          data.message ?? `Connected live to ${selectedConnector.kind}`
        ) + (p2Save ? " (saved)" : "")
      );
      if (p2Save) await loadSavedP2();
    } catch (err) {
      setP2Error(
        err instanceof Error ? err.message : "Live P2 connection failed."
      );
    } finally {
      setP2Testing(false);
    }
  };

  const handleRemoveSavedP2 = async (koid: string) => {
    try {
      const body: Record<string, unknown> = { koid };
      if (tenant) body.tenant = tenant;
      await apiPost("/api/v1/sources/p2-remove", body);
      onNotify("success", "Removed saved P2 connection.");
      await loadSavedP2();
    } catch (err) {
      onNotify(
        "error",
        err instanceof Error ? err.message : "Failed to remove saved P2 connection"
      );
    }
  };

  const readPemFile = (file: File | null, setter: (v: string) => void) => {
    if (!file) return;
    if (file.size > 64 * 1024) {
      setConnError("Certificate/key file must be at most 64 KiB.");
      return;
    }
    const reader = new FileReader();
    reader.onload = () => {
      const text = typeof reader.result === "string" ? reader.result : "";
      setter(text.trim());
      setConnError(null);
    };
    reader.onerror = () => setConnError("Failed to read certificate file.");
    reader.readAsText(file);
  };

  const parseUriIntoFields = () => {
    const raw = connUri.trim();
    if (!raw) return;
    try {
      const u = new URL(raw);
      const proto = u.protocol.replace(/:$/, "").toLowerCase();
      if (proto === "postgres" || proto === "postgresql") setConnKind("postgres");
      else if (proto === "mongodb" || proto === "mongodb+srv") setConnKind("mongodb");
      else if (proto === "bolt" || proto === "bolt+s" || proto === "neo4j" || proto === "neo4j+s") setConnKind("neo4j");
      else if (proto === "http" || proto === "https" || proto === "clickhouse") setConnKind("clickhouse");
      if (u.hostname) setConnHost(u.hostname);
      if (u.port) setConnPort(u.port);
      if (u.username) setConnUser(decodeURIComponent(u.username));
      if (u.password) setConnPassword(decodeURIComponent(u.password));
      const db = u.pathname.replace(/^\/+/, "");
      if (db) setConnDatabase(decodeURIComponent(db));
      const ssl = u.searchParams.get("sslmode");
      if (
        ssl === "disable" ||
        ssl === "prefer" ||
        ssl === "require" ||
        ssl === "verify-ca" ||
        ssl === "verify-full"
      ) {
        setConnSslMode(ssl);
        setConnTlsOpen(true);
      }
      setConnMode("fields");
      setConnError(null);
    } catch {
      setConnError("Could not parse URI. Check the format (e.g. postgresql://user:pass@host:5432/db).");
    }
  };

  const maskedPreview = useMemo(() => {
    if (connKind === "sqlite") {
      return connPath.trim() || "/path/to/database.sqlite";
    }
    const meta = CORE_KINDS.find((k) => k.kind === connKind) ?? CORE_KINDS[0];
    const h = connHost.trim() || "host.example.com";
    const p = connPort.trim() || meta.defaultPort;
    const db = connDatabase.trim() || "database";
    const auth = connUser.trim()
      ? `${connUser.trim()}${connPassword ? ":••••••" : ""}@`
      : "";
    const qs = connKind === "postgres" ? `?sslmode=${connSslMode}` : "";
    return `${meta.scheme}://${auth}${h}${p ? `:${p}` : ""}/${db}${qs}`;
  }, [connKind, connHost, connPort, connDatabase, connUser, connPassword, connPath, connSslMode]);

  const openConnectModal = (presetKind?: CoreKind) => {
    const kind = presetKind ?? connKind;
    setConnKind(kind);
    const meta = CORE_KINDS.find((k) => k.kind === kind) ?? CORE_KINDS[0];
    setConnRef(meta.placeholder);
    setConnPort(meta.defaultPort);
    setConnError(null);
    setConnShowPass(false);
    setConnectOpen(true);
  };

  const resetConnectSecrets = () => {
    setConnPassword("");
    setConnUri("");
    setConnCaCert("");
    setConnClientCert("");
    setConnClientKey("");
    setConnShowPass(false);
  };

  const handleRegisterSource = async (e: React.FormEvent) => {
    e.preventDefault();
    setConnError(null);
    const name = connName.trim();
    if (!name) {
      setConnError("Source name is required.");
      return;
    }

    const body: Record<string, unknown> = {
      name,
      kind: connKind,
      sample_limit: Number(connSampleLimit) || 100,
      timeout_secs: Number(connTimeout) || 15,
    };
    if (connDatabase.trim()) body.database = connDatabase.trim();
    if (tenant) body.tenant = tenant;

    const hasClientCert = connClientCert.trim().length > 0;
    const hasClientKey = connClientKey.trim().length > 0;
    if (hasClientCert !== hasClientKey) {
      setConnError("Both Client Certificate and Client Private Key are required for mTLS.");
      return;
    }

    if (connMode === "secret_ref") {
      const connection = connRef.trim();
      if (!connection.startsWith("env:") && !connection.startsWith("file:")) {
        setConnError(
          "Secret reference must start with env:VAR_NAME or file:/path. Switch to Connection Fields to enter host, port, and password directly."
        );
        return;
      }
      body.connection = connection;
    } else if (connMode === "uri") {
      if (!connUri.trim()) {
        setConnError("Connection URI is required.");
        return;
      }
      body.uri = connUri.trim();
      if (connKind !== "sqlite") body.ssl_mode = connSslMode;
      if (connTlsSni.trim()) body.tls_sni = connTlsSni.trim();
      if (connCaCert.trim()) body.ca_cert_pem = connCaCert.trim();
      if (hasClientCert) {
        body.client_cert_pem = connClientCert.trim();
        body.client_key_pem = connClientKey.trim();
      }
    } else {
      if (connKind === "sqlite") {
        if (!connPath.trim()) {
          setConnError("SQLite database file path is required.");
          return;
        }
        body.path = connPath.trim();
      } else {
        if (!connHost.trim()) {
          setConnError("Host is required.");
          return;
        }
        const portNum = Number(connPort);
        if (!Number.isInteger(portNum) || portNum < 1 || portNum > 65535) {
          setConnError("Port must be an integer between 1 and 65535.");
          return;
        }
        body.host = connHost.trim();
        body.port = portNum;
        if (connUser.trim()) body.username = connUser.trim();
        if (connPassword) body.password = connPassword;
        body.ssl_mode = connSslMode;
        if (connTlsSni.trim()) body.tls_sni = connTlsSni.trim();
        if (connCaCert.trim()) body.ca_cert_pem = connCaCert.trim();
        if (hasClientCert) {
          body.client_cert_pem = connClientCert.trim();
          body.client_key_pem = connClientKey.trim();
        }
      }
    }

    setConnSubmitting(true);
    try {
      await apiPost("/api/v1/sources/register", body);
      onNotify(
        "success",
        `Connected & verified "${name}" (${connKind}) in real time.`
      );
      setConnName("");
      setConnDatabase("");
      setConnHost("");
      setConnUser("");
      setConnPath("");
      setConnTlsSni("");
      resetConnectSecrets();
      setConnectOpen(false);
      await load();
    } catch (err) {
      setConnError(
        err instanceof Error ? err.message : "Connection test failed."
      );
    } finally {
      setConnSubmitting(false);
    }
  };

  const handleRemoveSource = async (name: string) => {
    setRemovingName(name);
    try {
      const body: Record<string, unknown> = { name };
      if (tenant) body.tenant = tenant;
      await apiPost("/api/v1/sources/remove", body);
      onNotify("success", `Disconnected source "${name}".`);
      setSelectedSource(null);
      await load();
    } catch (err) {
      onNotify(
        "error",
        err instanceof Error ? err.message : `Failed to remove "${name}"`
      );
    } finally {
      setRemovingName(null);
    }
  };

  const load = useCallback(async () => {
    setLoading(true);
    try {
      const qs = tenant ? `?tenant=${encodeURIComponent(tenant)}` : "";
      const [srcRes, p2Res] = await Promise.allSettled([
        apiGet<{ data?: SourceSummary[] }>(`/api/v1/sources${qs}`),
        apiGet<{ data?: P2ConnectorInfo[] | { connectors?: RealP2Connector[] } }>(
          "/api/v1/sources/p2-connectors"
        ),
      ]);

      if (srcRes.status === "fulfilled") {
        const list = srcRes.value?.data;
        setSources(Array.isArray(list) ? list : []);
      } else {
        setSources([]);
      }

      if (p2Res.status === "fulfilled") {
        const d = p2Res.value?.data;
        if (Array.isArray(d)) {
          setP2Catalog(d as RealP2Connector[]);
        } else if (d && Array.isArray(d.connectors)) {
          setP2Catalog(d.connectors);
        } else {
          setP2Catalog([]);
        }
      } else {
        setP2Catalog([]);
      }
    } finally {
      setLoading(false);
    }
  }, [tenant]);

  useEffect(() => {
    setDetailOutput(null);
    setSelectedSource(null);
    setP2Result(null);
    setP2Error(null);
    load();
    loadSavedP2();
  }, [tenant, load, loadSavedP2]);

  const runSourceAction = async (
    name: string,
    action: "discover" | "schema-tables" | "profiles",
    mode?: "schema" | "sample" | "profile"
  ) => {
    const key = `${name}:${action}:${mode ?? ""}`;
    setBusyAction(key);
    try {
      const body: Record<string, unknown> = { source: name };
      if (tenant) body.tenant = tenant;
      if (mode) body.mode = mode;
      const endpoint =
        action === "discover"
          ? "/api/v1/sources/discover"
          : action === "schema-tables"
            ? "/api/v1/sources/schema-tables"
            : "/api/v1/sources/profiles";
      const res = await apiPost<{ data?: unknown }>(endpoint, body);
      setDetailOutput({
        source: name,
        title:
          action === "discover"
            ? `Discover (${mode ?? "schema"})`
            : action === "schema-tables"
              ? "Schema Tables"
              : "Column Profiles",
        data: res.data ?? res,
      });
      onNotify("success", `${action} completed for ${name}`);
    } catch (err) {
      onNotify(
        "error",
        err instanceof Error ? err.message : `${action} failed for ${name}`
      );
    } finally {
      setBusyAction(null);
    }
  };

  const copyText = async (text: string, label: string) => {
    try {
      await navigator.clipboard.writeText(text);
      onNotify("success", `Copied ${label}`);
    } catch {
      onNotify("error", "Clipboard access denied");
    }
  };

  const filteredP2 = useMemo(() => {
    const q = search.trim().toLowerCase();
    if (!q) return p2Catalog;
    return p2Catalog.filter((c) => JSON.stringify(c).toLowerCase().includes(q));
  }, [p2Catalog, search]);

  return (
    <div className="space-y-6">
      <div className="flex flex-wrap items-center justify-between gap-3">
        <div>
          <h2 className="text-base font-semibold text-[var(--text-strong)]">
            Sources &amp; Connectors
          </h2>
          <p className="text-xs text-[var(--muted)]">
            Connect and test live data sources right from the UI — no{" "}
            <code className="font-mono">aikoql.toml</code> editing required for
            core connectors.
          </p>
        </div>
        <div className="flex items-center gap-2">
          <a
            href="#/ontology"
            className="inline-flex items-center gap-1.5 rounded-md border border-[var(--border)] bg-[var(--surface-elevated)] px-3 py-1.5 text-xs font-medium text-[var(--text-strong)] hover:border-[var(--accent)]"
          >
            Open in Ontology Editor
          </a>
          <button
            type="button"
            onClick={() => openConnectModal()}
            className="inline-flex items-center gap-1.5 rounded-md bg-[var(--accent)] px-3 py-1.5 text-xs font-semibold text-[var(--on-accent)] hover:bg-[var(--accent-hover)] cursor-pointer"
          >
            <Plus className="h-3.5 w-3.5" />
            Connect Source
          </button>
          <button
            type="button"
            onClick={load}
            disabled={loading}
            className="inline-flex items-center gap-1.5 rounded-md border border-[var(--border)] bg-[var(--surface-elevated)] px-3 py-1.5 text-xs font-medium text-[var(--text)] hover:border-[var(--border-strong)] hover:text-[var(--text-strong)] cursor-pointer"
          >
            <RefreshCw className={`h-3.5 w-3.5 ${loading ? "animate-spin" : ""}`} />
            Refresh
          </button>
        </div>
      </div>

      {/* Configured Sources */}
      <section className="space-y-3">
        <div className="flex items-center gap-2 text-sm font-semibold text-[var(--text-strong)]">
          <Database className="h-4 w-4 text-[var(--accent)]" />
          Configured Sources ({sources.length})
        </div>

        {sources.length === 0 ? (
          <div className="flex flex-wrap items-center justify-between gap-4 rounded-xl border border-dashed border-[var(--border-strong)] bg-[var(--surface)] p-6 text-sm text-[var(--muted)]">
            <span>
              No data sources configured
              {tenant ? ` for tenant "${tenant}"` : ""}. Connect a live
              PostgreSQL, SQLite, ClickHouse, MongoDB, or Neo4j source right now
              with zero config-file editing.
            </span>
            <button
              type="button"
              onClick={() => openConnectModal()}
              className="inline-flex items-center gap-1.5 rounded-md bg-[var(--accent)] px-3 py-1.5 text-xs font-semibold text-[var(--on-accent)] hover:bg-[var(--accent-hover)] cursor-pointer shrink-0"
            >
              <Plus className="h-3.5 w-3.5" />
              Connect Source
            </button>
          </div>
        ) : (
          <div className="space-y-3">
            <div className="grid grid-cols-1 gap-3 md:grid-cols-2 xl:grid-cols-3">
              {sources.map((src) => (
                <div
                  key={src.name}
                  className="flex flex-col justify-between gap-3 rounded-xl border border-[var(--border)] bg-[var(--surface)] p-4 transition-colors hover:border-[var(--accent)]/60"
                >
                  <button
                    type="button"
                    onClick={() => setSelectedSource(src)}
                    className="text-left cursor-pointer group"
                  >
                    <div className="flex items-center justify-between gap-2">
                      <span className="font-semibold text-[var(--text-strong)] group-hover:text-[var(--accent)]">
                        {src.name}
                      </span>
                      <div className="flex items-center gap-1.5">
                        {src.kind && (
                          <span className="rounded-full bg-[var(--accent-soft)] px-2 py-0.5 text-[11px] font-medium text-[var(--accent)]">
                            {src.kind}
                          </span>
                        )}
                        <ChevronRight className="h-3.5 w-3.5 text-[var(--muted)] group-hover:text-[var(--accent)]" />
                      </div>
                    </div>
                    <div className="mt-2 flex flex-wrap gap-x-3 gap-y-1 text-[11px] text-[var(--muted)] font-mono">
                      <span>limit: {String(src.sample_limit ?? "—")}</span>
                      <span>timeout: {String(src.timeout_secs ?? "—")}s</span>
                      <span>max rows: {String(src.import_max_rows ?? "—")}</span>
                    </div>
                  </button>

                  <div className="flex flex-wrap items-center gap-1.5 border-t border-[var(--border)] pt-2.5">
                    <button
                      type="button"
                      disabled={busyAction !== null}
                      onClick={() => runSourceAction(src.name, "discover", "schema")}
                      className="rounded-md bg-[var(--surface-elevated)] px-2 py-1 text-[11px] font-medium text-[var(--accent)] hover:bg-[var(--accent-soft)] cursor-pointer disabled:opacity-50"
                    >
                      {busyAction === `${src.name}:discover:schema`
                        ? "Running..."
                        : "Discover"}
                    </button>
                    <button
                      type="button"
                      disabled={busyAction !== null}
                      onClick={() => runSourceAction(src.name, "schema-tables")}
                      className="inline-flex items-center gap-1 rounded-md bg-[var(--surface-elevated)] px-2 py-1 text-[11px] font-medium text-[var(--text)] hover:text-[var(--text-strong)] cursor-pointer disabled:opacity-50"
                    >
                      <Table2 className="h-3 w-3" /> Tables
                    </button>
                    <button
                      type="button"
                      disabled={busyAction !== null}
                      onClick={() => runSourceAction(src.name, "profiles")}
                      className="inline-flex items-center gap-1 rounded-md bg-[var(--surface-elevated)] px-2 py-1 text-[11px] font-medium text-[var(--text)] hover:text-[var(--text-strong)] cursor-pointer disabled:opacity-50"
                    >
                      <FileBarChart className="h-3 w-3" /> Profiles
                    </button>
                  </div>
                </div>
              ))}
            </div>
            <DataTable
              rows={sources}
              exportName="aikoql-sources"
              onNotify={onNotify}
              maxHeightClass="max-h-[260px]"
            />
          </div>
        )}

        {detailOutput && (
          <div className="overflow-hidden rounded-xl border border-[var(--border-strong)] bg-[var(--surface)]">
            <div className="flex items-center justify-between border-b border-[var(--border)] px-3.5 py-2">
              <span className="text-xs font-semibold text-[var(--text-strong)]">
                {detailOutput.source} — {detailOutput.title}
              </span>
              <div className="flex items-center gap-2">
                <button
                  type="button"
                  onClick={() =>
                    copyText(JSON.stringify(detailOutput.data, null, 2), "JSON")
                  }
                  className="text-xs text-[var(--accent)] hover:underline cursor-pointer"
                >
                  Copy JSON
                </button>
                <button
                  type="button"
                  onClick={() => setDetailOutput(null)}
                  className="text-xs text-[var(--muted)] hover:text-[var(--text-strong)] cursor-pointer"
                >
                  Close
                </button>
              </div>
            </div>
            <pre className="max-h-72 overflow-auto bg-[var(--bg)] p-3.5 font-mono text-xs text-[var(--text)]">
              {JSON.stringify(detailOutput.data, null, 2)}
            </pre>
          </div>
        )}
      </section>

      <SourceGovernance tenant={tenant} sources={sources} />

      {/* P2 Connector Catalog */}
      <section className="space-y-3">
        {savedP2.length > 0 && (
          <div className="rounded-xl border border-[var(--border)] bg-[var(--surface)] p-4 space-y-2.5">
            <div className="flex items-center justify-between">
              <span className="text-xs font-semibold text-[var(--text-strong)]">
                Saved P2 Connections ({savedP2.length})
              </span>
              <span className="text-[10px] text-[var(--muted)]">
                Persisted without plaintext secrets
              </span>
            </div>
            <div className="grid grid-cols-1 gap-2 md:grid-cols-2 xl:grid-cols-3">
              {savedP2.map((item) => (
                <div
                  key={String(item.koid)}
                  className="flex items-center justify-between gap-2 rounded-lg border border-[var(--border)] bg-[var(--bg)] px-3 py-2 text-xs"
                >
                  <div className="min-w-0">
                    <div className="truncate font-mono font-semibold text-[var(--text-strong)]">
                      {String(item.name ?? item.kind)}
                    </div>
                    <div className="truncate text-[11px] text-[var(--muted)]">
                      {String(item.kind ?? "")}
                      {item.base_url ? ` • ${String(item.base_url)}` : ""}
                      {item.host ? ` • ${String(item.host)}` : ""}
                    </div>
                  </div>
                  <button
                    type="button"
                    onClick={() => handleRemoveSavedP2(String(item.koid))}
                    className="rounded p-1 text-[var(--red)] hover:bg-[var(--red-soft)] cursor-pointer shrink-0"
                    title="Remove saved P2 connection"
                  >
                    <Trash2 className="h-3.5 w-3.5" />
                  </button>
                </div>
              ))}
            </div>
          </div>
        )}
        <div className="flex flex-wrap items-center justify-between gap-2">
          <div className="flex items-center gap-2 text-sm font-semibold text-[var(--text-strong)]">
            <Plug className="h-4 w-4 text-[var(--purple)]" />
            P2 Connector Catalog ({p2Catalog.length})
          </div>
          <div className="relative w-full max-w-xs">
            <Search className="pointer-events-none absolute left-2.5 top-1/2 h-3.5 w-3.5 -translate-y-1/2 text-[var(--muted)]" />
            <input
              type="search"
              value={search}
              onChange={(e) => setSearch(e.target.value)}
              placeholder="Search connectors..."
              className="w-full rounded-md border border-[var(--border)] bg-[var(--bg)] py-1.5 pl-8 pr-3 text-xs text-[var(--text-strong)] placeholder:text-[var(--muted)] focus:border-[var(--accent)] focus:outline-none"
            />
          </div>
        </div>

        {filteredP2.length === 0 ? (
          <div className="rounded-xl border border-[var(--border)] bg-[var(--surface)] p-5 text-xs text-[var(--muted)]">
            {p2Catalog.length === 0
              ? "P2 connector catalog endpoint returned no entries."
              : "No connectors match your search."}
          </div>
        ) : (
          <div className="grid grid-cols-1 gap-3 md:grid-cols-2 xl:grid-cols-4">
            {filteredP2.map((conn) => {
              const bundled = Boolean(conn.live_driver_bundled);
              return (
                <button
                  key={conn.kind}
                  type="button"
                  onClick={() => openP2Modal(conn)}
                  className="group flex flex-col justify-between rounded-xl border border-[var(--border)] bg-[var(--surface)] p-4 text-left transition-all hover:border-[var(--purple)] hover:bg-[var(--surface-elevated)] cursor-pointer"
                >
                  <div>
                    <div className="flex items-start justify-between gap-2">
                      <div className="flex items-center gap-2 min-w-0">
                        <Layers className="h-4 w-4 text-[var(--purple)] shrink-0" />
                        <span className="truncate font-mono text-sm font-semibold text-[var(--text-strong)] group-hover:text-[var(--purple)]">
                          {conn.kind}
                        </span>
                      </div>
                      <span
                        className={
                          bundled
                            ? "inline-flex items-center gap-1 rounded-full bg-[var(--green-soft)] px-2 py-0.5 text-[10px] font-medium text-[var(--green)] shrink-0"
                            : "inline-flex items-center gap-1 rounded-full bg-[var(--amber-soft)] px-2 py-0.5 text-[10px] font-medium text-[var(--amber)] shrink-0"
                        }
                      >
                        {bundled ? "Bundled" : "Contract"}
                      </span>
                    </div>
                    {conn.protocol && (
                      <p className="mt-2 line-clamp-2 text-xs text-[var(--muted)]">
                        {conn.protocol}
                      </p>
                    )}
                  </div>
                  <div className="mt-3 flex items-center justify-between border-t border-[var(--border)] pt-2 text-[11px]">
                    <span className="text-[var(--muted)]">
                      {conn.supports_incremental_watermark
                        ? "Incremental watermark"
                        : "Full sync"}
                    </span>
                    <span className="font-medium text-[var(--purple)] group-hover:underline">
                      Details →
                    </span>
                  </div>
                </button>
              );
            })}
          </div>
        )}
      </section>

      {/* P2 Connector Detail Modal */}
      <Dialog.Root
        open={selectedConnector !== null}
        onOpenChange={(open) => {
          if (!open) setSelectedConnector(null);
        }}
      >
        <Dialog.Portal>
          <Dialog.Overlay className="fixed inset-0 z-50 bg-black/55 backdrop-blur-[2px]" />
          <Dialog.Content
            aria-describedby={undefined}
            className="fixed left-1/2 top-1/2 z-50 w-[min(560px,92vw)] -translate-x-1/2 -translate-y-1/2 overflow-hidden rounded-xl border border-[var(--border-strong)] bg-[var(--surface)] shadow-2xl"
          >
            {selectedConnector && (
              <>
                <div className="flex items-start justify-between gap-3 border-b border-[var(--border)] px-5 py-4">
                  <div>
                    <Dialog.Title className="flex items-center gap-2 font-mono text-base font-semibold text-[var(--text-strong)]">
                      <Layers className="h-4 w-4 text-[var(--purple)]" />
                      {selectedConnector.kind}
                    </Dialog.Title>
                    {selectedConnector.protocol && (
                      <p className="mt-1 text-xs text-[var(--muted)]">
                        {selectedConnector.protocol}
                      </p>
                    )}
                  </div>
                  <button
                    type="button"
                    aria-label="Close modal"
                    onClick={() => setSelectedConnector(null)}
                    className="rounded p-1 text-[var(--muted)] hover:bg-[var(--surface-elevated)] hover:text-[var(--text-strong)] cursor-pointer"
                  >
                    <X className="h-4 w-4" />
                  </button>
                </div>

                <div className="space-y-4 p-5 text-xs">
                  <div className="grid grid-cols-2 gap-3">
                    <div className="rounded-lg border border-[var(--border)] bg-[var(--bg)] p-3">
                      <div className="text-[10px] uppercase tracking-wider text-[var(--muted)]">
                        Driver Status
                      </div>
                      <div className="mt-1 flex items-center gap-1.5 font-semibold">
                        {selectedConnector.live_driver_bundled ? (
                          <>
                            <CheckCircle2 className="h-3.5 w-3.5 text-[var(--green)]" />
                            <span className="text-[var(--green)]">
                              Live driver bundled
                            </span>
                          </>
                        ) : (
                          <>
                            <Clock className="h-3.5 w-3.5 text-[var(--amber)]" />
                            <span className="text-[var(--amber)]">
                              Contract / discovery SQL
                            </span>
                          </>
                        )}
                      </div>
                    </div>
                    <div className="rounded-lg border border-[var(--border)] bg-[var(--bg)] p-3">
                      <div className="text-[10px] uppercase tracking-wider text-[var(--muted)]">
                        Incremental Sync
                      </div>
                      <div className="mt-1 font-semibold text-[var(--text-strong)]">
                        {selectedConnector.supports_incremental_watermark
                          ? "Watermark supported"
                          : "Full snapshot only"}
                      </div>
                    </div>
                  </div>

                  <div>
                    <div className="mb-1.5 text-[11px] font-semibold text-[var(--text-strong)]">
                      Required Environment Variables
                    </div>
                    <div className="flex flex-wrap gap-1.5">
                      {(selectedConnector.required_env ?? []).map((env) => (
                        <code
                          key={env}
                          className="rounded bg-[var(--surface-elevated)] px-2 py-1 font-mono text-[11px] text-[var(--accent)]"
                        >
                          {env}
                        </code>
                      ))}
                    </div>
                  </div>

                  {selectedConnector.live_driver_bundled &&
                  P2_LIVE_FIELDS[selectedConnector.kind] ? (
                    <form
                      onSubmit={handleP2LiveTest}
                      className="space-y-3 rounded-lg border border-[var(--border)] bg-[var(--bg)] p-3.5"
                    >
                      <div className="flex items-center justify-between">
                        <span className="text-[11px] font-semibold text-[var(--text-strong)]">
                          Test Live Connection
                        </span>
                        <span className="text-[10px] text-[var(--muted)]">
                          POST /api/v1/sources/p2-connect
                        </span>
                      </div>

                      {p2Error && (
                        <div
                          role="alert"
                          className="flex items-start gap-2 rounded-md border border-[var(--red)]/40 bg-[var(--red-soft)] px-2.5 py-2 text-[11px] text-[var(--red)]"
                        >
                          <AlertCircle className="mt-0.5 h-3.5 w-3.5 shrink-0" />
                          <span className="break-words">{p2Error}</span>
                        </div>
                      )}

                      <div className="grid grid-cols-1 gap-2.5 sm:grid-cols-2">
                        <label className="space-y-1 sm:col-span-2">
                          <span className="text-[11px] font-medium text-[var(--text)]">
                            Connection Name
                          </span>
                          <input
                            type="text"
                            value={p2ConnName}
                            onChange={(e) => setP2ConnName(e.target.value)}
                            placeholder={`p2_${selectedConnector.kind}`}
                            className="w-full rounded-md border border-[var(--border)] bg-[var(--surface)] px-2 py-1 font-mono text-[11px] text-[var(--text-strong)] focus:border-[var(--accent)] focus:outline-none"
                          />
                        </label>
                        {P2_LIVE_FIELDS[selectedConnector.kind].map((field) => (
                          <label key={field.key} className="space-y-1">
                            <span className="text-[11px] font-medium text-[var(--text)]">
                              {field.label}
                              {field.required ? " *" : ""}
                            </span>
                            <input
                              type="text"
                              required={field.required}
                              value={p2Values[field.key] ?? ""}
                              onChange={(e) =>
                                setP2Values((prev) => ({
                                  ...prev,
                                  [field.key]: e.target.value,
                                }))
                              }
                              placeholder={field.placeholder}
                              className="w-full rounded-md border border-[var(--border)] bg-[var(--surface)] px-2 py-1 font-mono text-[11px] text-[var(--text-strong)] focus:border-[var(--accent)] focus:outline-none"
                            />
                          </label>
                        ))}
                      </div>

                      <div className="flex flex-wrap items-center justify-between gap-2 pt-1">
                        <label className="inline-flex items-center gap-1.5 text-[11px] text-[var(--text)] cursor-pointer">
                          <input
                            type="checkbox"
                            checked={p2Save}
                            onChange={(e) => setP2Save(e.target.checked)}
                            className="rounded border-[var(--border)]"
                          />
                          Save connection after test (env refs only)
                        </label>
                        <button
                          type="submit"
                          disabled={p2Testing}
                          className="inline-flex items-center gap-1.5 rounded-md bg-[var(--accent)] px-3 py-1.5 text-[11px] font-semibold text-[var(--on-accent)] hover:bg-[var(--accent-hover)] cursor-pointer disabled:opacity-50 shrink-0"
                        >
                          {p2Testing ? (
                            <>
                              <Loader2 className="h-3 w-3 animate-spin" />
                              Testing...
                            </>
                          ) : (
                            <>
                              <CheckCircle2 className="h-3 w-3" />
                              {p2Save ? "Test & Save" : "Test Live Connection"}
                            </>
                          )}
                        </button>
                      </div>

                      {p2Result !== null && (
                        <pre className="max-h-40 overflow-auto rounded-md border border-[var(--green)]/40 bg-[var(--surface)] p-2.5 font-mono text-[10px] text-[var(--text)]">
                          {JSON.stringify(p2Result, null, 2)}
                        </pre>
                      )}
                    </form>
                  ) : (
                    <div className="rounded-lg border border-[var(--border)] bg-[var(--bg)] p-3 text-[11px] text-[var(--muted)]">
                      <div className="font-semibold text-[var(--text-strong)]">
                        Contract / Discovery SQL Only
                      </div>
                      <p className="mt-1">
                        No live driver is bundled for{" "}
                        <span className="font-mono">{selectedConnector.kind}</span>{" "}
                        yet. You can connect any of the 5 core sources or 6
                        bundled P2 connectors in real time.
                      </p>
                      <button
                        type="button"
                        onClick={() => {
                          setSelectedConnector(null);
                          openConnectModal();
                        }}
                        className="mt-2.5 inline-flex items-center gap-1 rounded-md bg-[var(--accent)] px-2.5 py-1 text-[11px] font-semibold text-[var(--on-accent)] hover:bg-[var(--accent-hover)] cursor-pointer"
                      >
                        <Plus className="h-3 w-3" />
                        Connect a Core Source →
                      </button>
                    </div>
                  )}

                  <details className="rounded-lg border border-[var(--border)] bg-[var(--bg)]">
                    <summary className="cursor-pointer px-3 py-2 text-[11px] font-medium text-[var(--muted)] hover:text-[var(--text-strong)]">
                      Optional: operator aikoql.toml reference
                    </summary>
                    <div className="space-y-2 border-t border-[var(--border)] p-3">
                      <div className="flex justify-end">
                        <button
                          type="button"
                          onClick={() =>
                            copyText(
                              tomlSnippet(selectedConnector, tenant),
                              `${selectedConnector.kind} config snippet`
                            )
                          }
                          className="inline-flex items-center gap-1 rounded bg-[var(--accent-soft)] px-2 py-0.5 text-[11px] font-medium text-[var(--accent)] hover:opacity-90 cursor-pointer"
                        >
                          <Copy className="h-3 w-3" /> Copy TOML
                        </button>
                      </div>
                      <pre className="overflow-auto rounded-lg border border-[var(--border)] bg-[var(--surface)] p-3 font-mono text-[11px] text-[var(--text)]">
                        {tomlSnippet(selectedConnector, tenant)}
                      </pre>
                    </div>
                  </details>
                </div>
              </>
            )}
          </Dialog.Content>
        </Dialog.Portal>
      </Dialog.Root>

      {/* Configured Source Detail Modal */}
      <Dialog.Root
        open={selectedSource !== null}
        onOpenChange={(open) => {
          if (!open) setSelectedSource(null);
        }}
      >
        <Dialog.Portal>
          <Dialog.Overlay className="fixed inset-0 z-50 bg-black/55 backdrop-blur-[2px]" />
          <Dialog.Content
            aria-describedby={undefined}
            className="fixed left-1/2 top-1/2 z-50 w-[min(560px,92vw)] -translate-x-1/2 -translate-y-1/2 overflow-hidden rounded-xl border border-[var(--border-strong)] bg-[var(--surface)] shadow-2xl"
          >
            {selectedSource && (
              <>
                <div className="flex items-center justify-between border-b border-[var(--border)] px-5 py-4">
                  <Dialog.Title className="flex items-center gap-2 text-base font-semibold text-[var(--text-strong)]">
                    <Database className="h-4 w-4 text-[var(--accent)]" />
                    {selectedSource.name}
                  </Dialog.Title>
                  <button
                    type="button"
                    aria-label="Close modal"
                    onClick={() => setSelectedSource(null)}
                    className="rounded p-1 text-[var(--muted)] hover:bg-[var(--surface-elevated)] cursor-pointer"
                  >
                    <X className="h-4 w-4" />
                  </button>
                </div>
                <div className="space-y-4 p-5">
                  <pre className="max-h-72 overflow-auto rounded-lg border border-[var(--border)] bg-[var(--bg)] p-3 font-mono text-xs text-[var(--text)]">
                    {JSON.stringify(selectedSource, null, 2)}
                  </pre>
                  <div className="flex flex-wrap gap-2">
                    <button
                      type="button"
                      onClick={() => {
                        const n = selectedSource.name;
                        setSelectedSource(null);
                        runSourceAction(n, "discover", "schema");
                      }}
                      className="rounded-md bg-[var(--accent)] px-3 py-1.5 text-xs font-semibold text-[var(--on-accent)] cursor-pointer"
                    >
                      Discover Schema
                    </button>
                    <button
                      type="button"
                      onClick={() => {
                        const n = selectedSource.name;
                        setSelectedSource(null);
                        runSourceAction(n, "schema-tables");
                      }}
                      className="rounded-md border border-[var(--border)] bg-[var(--surface-elevated)] px-3 py-1.5 text-xs font-medium text-[var(--text)] cursor-pointer"
                    >
                      View Tables
                    </button>
                    <button
                      type="button"
                      onClick={() => {
                        const n = selectedSource.name;
                        setSelectedSource(null);
                        runSourceAction(n, "profiles");
                      }}
                      className="rounded-md border border-[var(--border)] bg-[var(--surface-elevated)] px-3 py-1.5 text-xs font-medium text-[var(--text)] cursor-pointer"
                    >
                      View Profiles
                    </button>
                    <button
                      type="button"
                      disabled={removingName === selectedSource.name}
                      onClick={() => handleRemoveSource(selectedSource.name)}
                      className="ml-auto inline-flex items-center gap-1 rounded-md border border-[var(--red)]/40 bg-[var(--red-soft)] px-3 py-1.5 text-xs font-medium text-[var(--red)] hover:opacity-90 cursor-pointer disabled:opacity-50"
                    >
                      <Trash2 className="h-3.5 w-3.5" />
                      {removingName === selectedSource.name
                        ? "Removing..."
                        : "Disconnect"}
                    </button>
                  </div>
                </div>
              </>
            )}
          </Dialog.Content>
        </Dialog.Portal>
      </Dialog.Root>

      {/* Real-Time Connect Source Modal (Market-standard: Fields | URI | Secret Ref + TLS/mTLS Certs) */}
      <Dialog.Root
        open={connectOpen}
        onOpenChange={(open) => {
          setConnectOpen(open);
          if (!open) {
            setConnError(null);
            resetConnectSecrets();
          }
        }}
      >
        <Dialog.Portal>
          <Dialog.Overlay className="fixed inset-0 z-50 bg-black/55 backdrop-blur-[2px]" />
          <Dialog.Content
            aria-describedby={undefined}
            className="fixed left-1/2 top-1/2 z-50 flex max-h-[90vh] w-[min(620px,94vw)] -translate-x-1/2 -translate-y-1/2 flex-col overflow-hidden rounded-xl border border-[var(--border-strong)] bg-[var(--surface)] shadow-2xl"
          >
            <div className="flex items-start justify-between gap-3 border-b border-[var(--border)] px-5 py-4 shrink-0">
              <div>
                <Dialog.Title className="flex items-center gap-2 text-base font-semibold text-[var(--text-strong)]">
                  <Plug className="h-4 w-4 text-[var(--accent)]" />
                  Connect Live Source
                </Dialog.Title>
                <p className="mt-1 text-xs text-[var(--muted)]">
                  Connect directly with host, port, credentials &amp; TLS certificates — or use a server secret reference. Credentials are encrypted in owner-only storage and never echoed back.
                </p>
              </div>
              <button
                type="button"
                aria-label="Close modal"
                onClick={() => setConnectOpen(false)}
                className="rounded p-1 text-[var(--muted)] hover:bg-[var(--surface-elevated)] cursor-pointer"
              >
                <X className="h-4 w-4" />
              </button>
            </div>

            <form
              id="connect-live-source-form"
              onSubmit={handleRegisterSource}
              className="flex-1 min-h-0 space-y-4 overflow-y-auto p-5 text-xs"
            >
              {connError && (
                <div
                  role="alert"
                  className="flex items-start gap-2 rounded-lg border border-[var(--red)]/40 bg-[var(--red-soft)] px-3 py-2 text-[var(--red)]"
                >
                  <AlertCircle className="mt-0.5 h-4 w-4 shrink-0" />
                  <span className="break-words">{connError}</span>
                </div>
              )}

              {/* Source Name & Connector Kind */}
              <div className="grid grid-cols-1 gap-3 sm:grid-cols-2">
                <label className="space-y-1">
                  <span className="font-medium text-[var(--text-strong)]">
                    Source Name *
                  </span>
                  <input
                    type="text"
                    required
                    value={connName}
                    onChange={(e) => setConnName(e.target.value)}
                    placeholder="e.g. crm_prod"
                    className="w-full rounded-md border border-[var(--border)] bg-[var(--bg)] px-2.5 py-1.5 font-mono text-xs text-[var(--text-strong)] focus:border-[var(--accent)] focus:outline-none"
                  />
                </label>

                <label className="space-y-1">
                  <span className="font-medium text-[var(--text-strong)]">
                    Connector Kind *
                  </span>
                  <select
                    value={connKind}
                    onChange={(e) => {
                      const k = e.target.value as CoreKind;
                      setConnKind(k);
                      const meta = CORE_KINDS.find((c) => c.kind === k);
                      if (meta) {
                        setConnRef(meta.placeholder);
                        setConnPort(meta.defaultPort);
                      }
                    }}
                    className="w-full rounded-md border border-[var(--border)] bg-[var(--bg)] px-2.5 py-1.5 text-xs text-[var(--text-strong)] focus:border-[var(--accent)] focus:outline-none"
                  >
                    {CORE_KINDS.map((c) => (
                      <option key={c.kind} value={c.kind}>
                        {c.label} ({c.kind})
                      </option>
                    ))}
                  </select>
                </label>
              </div>

              {/* Segmented Connection Mode Switcher */}
              <div className="flex rounded-lg border border-[var(--border)] bg-[var(--bg)] p-0.5">
                {(
                  [
                    { id: "fields", label: "Connection Fields" },
                    { id: "uri", label: "Connection URI" },
                    { id: "secret_ref", label: "Secret Ref (env / file)" },
                  ] as const
                ).map((tab) => (
                  <button
                    key={tab.id}
                    type="button"
                    onClick={() => {
                      setConnMode(tab.id);
                      setConnError(null);
                    }}
                    className={`flex-1 rounded-md px-2.5 py-1.5 text-[11px] font-medium transition-colors cursor-pointer ${
                      connMode === tab.id
                        ? "bg-[var(--accent)] text-[var(--on-accent)] shadow-sm"
                        : "text-[var(--muted)] hover:text-[var(--text-strong)]"
                    }`}
                  >
                    {tab.label}
                  </button>
                ))}
              </div>

              {/* Mode 1: Standard Fields (Market Standard Default) */}
              {connMode === "fields" && (
                <div className="space-y-3">
                  {connKind === "sqlite" ? (
                    <label className="block space-y-1">
                      <span className="font-medium text-[var(--text-strong)]">
                        Database File Path *
                      </span>
                      <input
                        type="text"
                        required
                        value={connPath}
                        onChange={(e) => setConnPath(e.target.value)}
                        placeholder="/data/analytics.sqlite"
                        className="w-full rounded-md border border-[var(--border)] bg-[var(--bg)] px-2.5 py-1.5 font-mono text-xs text-[var(--text-strong)] focus:border-[var(--accent)] focus:outline-none"
                      />
                      <span className="block text-[11px] text-[var(--muted)]">
                        Absolute path to the SQLite file readable by the server.
                      </span>
                    </label>
                  ) : (
                    <>
                      <div className="grid grid-cols-1 gap-3 sm:grid-cols-4">
                        <label className="space-y-1 sm:col-span-3">
                          <span className="font-medium text-[var(--text-strong)]">
                            Host *
                          </span>
                          <input
                            type="text"
                            required
                            value={connHost}
                            onChange={(e) => setConnHost(e.target.value)}
                            placeholder="db.example.com"
                            autoComplete="off"
                            className="w-full rounded-md border border-[var(--border)] bg-[var(--bg)] px-2.5 py-1.5 font-mono text-xs text-[var(--text-strong)] focus:border-[var(--accent)] focus:outline-none"
                          />
                        </label>
                        <label className="space-y-1 sm:col-span-1">
                          <span className="font-medium text-[var(--text-strong)]">
                            Port *
                          </span>
                          <input
                            type="number"
                            min={1}
                            max={65535}
                            required
                            value={connPort}
                            onChange={(e) => setConnPort(e.target.value)}
                            placeholder={
                              CORE_KINDS.find((c) => c.kind === connKind)
                                ?.defaultPort || "5432"
                            }
                            className="w-full rounded-md border border-[var(--border)] bg-[var(--bg)] px-2.5 py-1.5 font-mono text-xs text-[var(--text-strong)] focus:border-[var(--accent)] focus:outline-none"
                          />
                        </label>
                      </div>

                      <div className="grid grid-cols-1 gap-3 sm:grid-cols-2">
                        <label className="space-y-1">
                          <span className="font-medium text-[var(--text-strong)]">
                            Database{" "}
                            {connKind === "mongodb" ||
                            connKind === "clickhouse"
                              ? "*"
                              : "(opt.)"}
                          </span>
                          <input
                            type="text"
                            required={
                              connKind === "mongodb" ||
                              connKind === "clickhouse"
                            }
                            value={connDatabase}
                            onChange={(e) => setConnDatabase(e.target.value)}
                            placeholder={
                              connKind === "postgres" ? "postgres" : "analytics"
                            }
                            className="w-full rounded-md border border-[var(--border)] bg-[var(--bg)] px-2.5 py-1.5 font-mono text-xs text-[var(--text-strong)] focus:border-[var(--accent)] focus:outline-none"
                          />
                        </label>
                        <label className="space-y-1">
                          <span className="font-medium text-[var(--text-strong)]">
                            Username
                          </span>
                          <input
                            type="text"
                            value={connUser}
                            onChange={(e) => setConnUser(e.target.value)}
                            placeholder="readonly_user"
                            autoComplete="off"
                            className="w-full rounded-md border border-[var(--border)] bg-[var(--bg)] px-2.5 py-1.5 font-mono text-xs text-[var(--text-strong)] focus:border-[var(--accent)] focus:outline-none"
                          />
                        </label>
                      </div>

                      <label className="block space-y-1">
                        <span className="font-medium text-[var(--text-strong)]">
                          Password
                        </span>
                        <div className="relative">
                          <input
                            type={connShowPass ? "text" : "password"}
                            value={connPassword}
                            onChange={(e) => setConnPassword(e.target.value)}
                            placeholder="Enter database password"
                            autoComplete="new-password"
                            className="w-full rounded-md border border-[var(--border)] bg-[var(--bg)] px-2.5 py-1.5 pr-9 font-mono text-xs text-[var(--text-strong)] focus:border-[var(--accent)] focus:outline-none"
                          />
                          <button
                            type="button"
                            aria-label={
                              connShowPass ? "Hide password" : "Show password"
                            }
                            onClick={() => setConnShowPass((v) => !v)}
                            className="absolute right-2 top-1/2 -translate-y-1/2 text-[var(--muted)] hover:text-[var(--text-strong)] cursor-pointer"
                          >
                            {connShowPass ? (
                              <EyeOff className="h-3.5 w-3.5" />
                            ) : (
                              <Eye className="h-3.5 w-3.5" />
                            )}
                          </button>
                        </div>
                      </label>
                    </>
                  )}

                  {/* Masked live preview */}
                  <div className="rounded-md border border-[var(--border)] bg-[var(--bg)] px-3 py-2 font-mono text-[11px] text-[var(--muted)] break-all">
                    <span className="mr-1.5 text-[var(--text)]">Preview:</span>
                    {maskedPreview}
                  </div>
                </div>
              )}

              {/* Mode 2: Connection URI */}
              {connMode === "uri" && (
                <div className="space-y-2">
                  <label className="block space-y-1">
                    <span className="flex items-center gap-1.5 font-medium text-[var(--text-strong)]">
                      <Link2 className="h-3.5 w-3.5 text-[var(--accent)]" />
                      Connection URI *
                    </span>
                    <input
                      type="password"
                      required
                      value={connUri}
                      onChange={(e) => setConnUri(e.target.value)}
                      placeholder="postgresql://user:password@host:5432/database?sslmode=require"
                      autoComplete="new-password"
                      className="w-full rounded-md border border-[var(--border)] bg-[var(--bg)] px-2.5 py-1.5 font-mono text-xs text-[var(--text-strong)] focus:border-[var(--accent)] focus:outline-none"
                    />
                  </label>
                  <div className="flex items-center justify-between gap-2">
                    <span className="text-[11px] text-[var(--muted)]">
                      Paste your full connection string from Supabase, Neon, RDS, ClickHouse Cloud, or Atlas.
                    </span>
                    <button
                      type="button"
                      onClick={parseUriIntoFields}
                      className="shrink-0 rounded-md border border-[var(--border)] bg-[var(--surface-elevated)] px-2.5 py-1 text-[11px] font-medium text-[var(--accent)] hover:border-[var(--accent)] cursor-pointer"
                    >
                      Parse into Fields
                    </button>
                  </div>
                  {(connKind === "mongodb" || connKind === "clickhouse") && (
                    <label className="block space-y-1">
                      <span className="font-medium text-[var(--text-strong)]">
                        Database *
                      </span>
                      <input
                        type="text"
                        required
                        value={connDatabase}
                        onChange={(e) => setConnDatabase(e.target.value)}
                        placeholder="analytics"
                        className="w-full rounded-md border border-[var(--border)] bg-[var(--bg)] px-2.5 py-1.5 font-mono text-xs text-[var(--text-strong)] focus:border-[var(--accent)] focus:outline-none"
                      />
                    </label>
                  )}
                </div>
              )}

              {/* Mode 3: Enterprise Secret Ref */}
              {connMode === "secret_ref" && (
                <div className="space-y-3">
                  <label className="block space-y-1">
                    <span className="flex items-center gap-1.5 font-medium text-[var(--text-strong)]">
                      <Lock className="h-3.5 w-3.5 text-[var(--accent)]" />
                      Connection Secret Reference *
                    </span>
                    <input
                      type="text"
                      required
                      value={connRef}
                      onChange={(e) => setConnRef(e.target.value)}
                      placeholder="env:POSTGRES_URL or file:/run/secrets/pg_url"
                      className="w-full rounded-md border border-[var(--border)] bg-[var(--bg)] px-2.5 py-1.5 font-mono text-xs text-[var(--text-strong)] focus:border-[var(--accent)] focus:outline-none"
                    />
                    <span className="block text-[11px] text-[var(--muted)]">
                      {CORE_KINDS.find((c) => c.kind === connKind)?.hint}. For self-hosted / GitOps operators using server-side env vars or mounted secret files.
                    </span>
                  </label>
                  <label className="block space-y-1">
                    <span className="font-medium text-[var(--text-strong)]">
                      Database (opt.)
                    </span>
                    <input
                      type="text"
                      value={connDatabase}
                      onChange={(e) => setConnDatabase(e.target.value)}
                      placeholder="default"
                      className="w-full rounded-md border border-[var(--border)] bg-[var(--bg)] px-2.5 py-1.5 font-mono text-xs text-[var(--text-strong)] focus:border-[var(--accent)] focus:outline-none"
                    />
                  </label>
                </div>
              )}

              {/* TLS / SSL & Certificates (mTLS) — available in Fields & URI modes for networked DBs */}
              {connMode !== "secret_ref" && connKind !== "sqlite" && (
                <div className="rounded-lg border border-[var(--border)] bg-[var(--bg)]">
                  <button
                    type="button"
                    onClick={() => setConnTlsOpen((v) => !v)}
                    className="flex w-full items-center justify-between px-3 py-2 text-left text-xs font-medium text-[var(--text-strong)] cursor-pointer"
                  >
                    <span className="flex items-center gap-2">
                      <Shield className="h-3.5 w-3.5 text-[var(--accent)]" />
                      TLS / SSL &amp; Certificates (mTLS)
                      {(connCaCert || connClientCert || connClientKey) && (
                        <span className="rounded-full bg-[var(--accent-soft)] px-2 py-0.5 text-[10px] font-semibold text-[var(--accent)]">
                          {[
                            connCaCert && "CA",
                            connClientCert && "Client Cert",
                            connClientKey && "Key",
                          ]
                            .filter(Boolean)
                            .join(" · ")}
                        </span>
                      )}
                    </span>
                    <ChevronDown
                      className={`h-4 w-4 text-[var(--muted)] transition-transform ${
                        connTlsOpen ? "rotate-180" : ""
                      }`}
                    />
                  </button>

                  {connTlsOpen && (
                    <div className="space-y-3 border-t border-[var(--border)] p-3">
                      <div className="grid grid-cols-1 gap-3 sm:grid-cols-2">
                        <label className="space-y-1">
                          <span className="font-medium text-[var(--text-strong)]">
                            SSL / TLS Mode
                          </span>
                          <select
                            value={connSslMode}
                            onChange={(e) =>
                              setConnSslMode(e.target.value as SslMode)
                            }
                            className="w-full rounded-md border border-[var(--border)] bg-[var(--surface)] px-2.5 py-1.5 text-xs text-[var(--text-strong)] focus:border-[var(--accent)] focus:outline-none"
                          >
                            <option value="require">
                              require (encrypted, recommended)
                            </option>
                            <option value="verify-full">
                              verify-full (verify CA &amp; hostname)
                            </option>
                            <option value="verify-ca">
                              verify-ca (verify CA only)
                            </option>
                            <option value="prefer">
                              prefer (TLS if supported)
                            </option>
                            <option value="disable">
                              disable (unencrypted — local only)
                            </option>
                          </select>
                        </label>
                        <label className="space-y-1">
                          <span className="font-medium text-[var(--text-strong)]">
                            Server Name / SNI (opt.)
                          </span>
                          <input
                            type="text"
                            value={connTlsSni}
                            onChange={(e) => setConnTlsSni(e.target.value)}
                            placeholder="e.g. db.internal.example.com"
                            className="w-full rounded-md border border-[var(--border)] bg-[var(--surface)] px-2.5 py-1.5 font-mono text-xs text-[var(--text-strong)] focus:border-[var(--accent)] focus:outline-none"
                          />
                        </label>
                      </div>

                      {/* CA Certificate */}
                      <div className="space-y-1">
                        <div className="flex items-center justify-between">
                          <span className="font-medium text-[var(--text-strong)]">
                            CA Certificate (PEM / .crt, opt.)
                          </span>
                          <div className="flex items-center gap-2">
                            <label className="inline-flex items-center gap-1 rounded border border-[var(--border)] bg-[var(--surface-elevated)] px-2 py-0.5 text-[10px] font-medium text-[var(--text)] hover:border-[var(--accent)] cursor-pointer">
                              <Upload className="h-3 w-3" /> Upload File
                              <input
                                type="file"
                                accept=".pem,.crt,.cer,.txt"
                                className="hidden"
                                onChange={(e) =>
                                  readPemFile(
                                    e.target.files?.[0] ?? null,
                                    setConnCaCert
                                  )
                                }
                              />
                            </label>
                            {connCaCert && (
                              <button
                                type="button"
                                onClick={() => setConnCaCert("")}
                                className="text-[10px] text-[var(--red)] hover:underline cursor-pointer"
                              >
                                Clear
                              </button>
                            )}
                          </div>
                        </div>
                        <textarea
                          rows={2}
                          value={connCaCert}
                          onChange={(e) => setConnCaCert(e.target.value)}
                          placeholder="-----BEGIN CERTIFICATE-----"
                          className="w-full rounded-md border border-[var(--border)] bg-[var(--surface)] px-2.5 py-1.5 font-mono text-[11px] text-[var(--text-strong)] focus:border-[var(--accent)] focus:outline-none"
                        />
                      </div>

                      {/* Client Certificate (mTLS) */}
                      <div className="space-y-1">
                        <div className="flex items-center justify-between">
                          <span className="font-medium text-[var(--text-strong)]">
                            Client Certificate (mTLS PEM / .crt, opt.)
                          </span>
                          <div className="flex items-center gap-2">
                            <label className="inline-flex items-center gap-1 rounded border border-[var(--border)] bg-[var(--surface-elevated)] px-2 py-0.5 text-[10px] font-medium text-[var(--text)] hover:border-[var(--accent)] cursor-pointer">
                              <Upload className="h-3 w-3" /> Upload File
                              <input
                                type="file"
                                accept=".pem,.crt,.cer,.txt"
                                className="hidden"
                                onChange={(e) =>
                                  readPemFile(
                                    e.target.files?.[0] ?? null,
                                    setConnClientCert
                                  )
                                }
                              />
                            </label>
                            {connClientCert && (
                              <button
                                type="button"
                                onClick={() => setConnClientCert("")}
                                className="text-[10px] text-[var(--red)] hover:underline cursor-pointer"
                              >
                                Clear
                              </button>
                            )}
                          </div>
                        </div>
                        <textarea
                          rows={2}
                          value={connClientCert}
                          onChange={(e) => setConnClientCert(e.target.value)}
                          placeholder="-----BEGIN CERTIFICATE-----"
                          className="w-full rounded-md border border-[var(--border)] bg-[var(--surface)] px-2.5 py-1.5 font-mono text-[11px] text-[var(--text-strong)] focus:border-[var(--accent)] focus:outline-none"
                        />
                      </div>

                      {/* Client Private Key (mTLS) */}
                      <div className="space-y-1">
                        <div className="flex items-center justify-between">
                          <span className="font-medium text-[var(--text-strong)]">
                            Client Private Key (mTLS .key / PEM, opt.)
                          </span>
                          <div className="flex items-center gap-2">
                            <label className="inline-flex items-center gap-1 rounded border border-[var(--border)] bg-[var(--surface-elevated)] px-2 py-0.5 text-[10px] font-medium text-[var(--text)] hover:border-[var(--accent)] cursor-pointer">
                              <Upload className="h-3 w-3" /> Upload File
                              <input
                                type="file"
                                accept=".key,.pem,.txt"
                                className="hidden"
                                onChange={(e) =>
                                  readPemFile(
                                    e.target.files?.[0] ?? null,
                                    setConnClientKey
                                  )
                                }
                              />
                            </label>
                            {connClientKey && (
                              <button
                                type="button"
                                onClick={() => setConnClientKey("")}
                                className="text-[10px] text-[var(--red)] hover:underline cursor-pointer"
                              >
                                Clear
                              </button>
                            )}
                          </div>
                        </div>
                        <textarea
                          rows={2}
                          value={connClientKey}
                          onChange={(e) => setConnClientKey(e.target.value)}
                          placeholder="-----BEGIN PRIVATE KEY-----"
                          className="w-full rounded-md border border-[var(--border)] bg-[var(--surface)] px-2.5 py-1.5 font-mono text-[11px] text-[var(--text-strong)] focus:border-[var(--accent)] focus:outline-none"
                        />
                        <span className="block text-[10px] text-[var(--muted)]">
                          Stored server-side with owner-only permissions (0600) and never returned by any API.
                        </span>
                      </div>
                    </div>
                  )}
                </div>
              )}

              {/* Limits */}
              <div className="grid grid-cols-2 gap-3">
                <label className="space-y-1">
                  <span className="font-medium text-[var(--text-strong)]">
                    Sample Limit
                  </span>
                  <input
                    type="number"
                    min={1}
                    max={10000}
                    value={connSampleLimit}
                    onChange={(e) => setConnSampleLimit(e.target.value)}
                    className="w-full rounded-md border border-[var(--border)] bg-[var(--bg)] px-2.5 py-1.5 font-mono text-xs text-[var(--text-strong)] focus:border-[var(--accent)] focus:outline-none"
                  />
                </label>
                <label className="space-y-1">
                  <span className="font-medium text-[var(--text-strong)]">
                    Timeout (secs)
                  </span>
                  <input
                    type="number"
                    min={1}
                    max={300}
                    value={connTimeout}
                    onChange={(e) => setConnTimeout(e.target.value)}
                    className="w-full rounded-md border border-[var(--border)] bg-[var(--bg)] px-2.5 py-1.5 font-mono text-xs text-[var(--text-strong)] focus:border-[var(--accent)] focus:outline-none"
                  />
                </label>
              </div>
            </form>

            <div className="flex shrink-0 items-center justify-end gap-2 border-t border-[var(--border)] bg-[var(--surface)] px-5 py-3">
              <button
                type="button"
                onClick={() => setConnectOpen(false)}
                className="rounded-md border border-[var(--border)] bg-[var(--surface-elevated)] px-3 py-1.5 text-xs font-medium text-[var(--text)] hover:text-[var(--text-strong)] cursor-pointer"
              >
                Cancel
              </button>
              <button
                type="submit"
                form="connect-live-source-form"
                disabled={connSubmitting}
                className="inline-flex items-center gap-1.5 rounded-md bg-[var(--accent)] px-3.5 py-1.5 text-xs font-semibold text-[var(--on-accent)] hover:bg-[var(--accent-hover)] cursor-pointer disabled:opacity-50"
              >
                {connSubmitting ? (
                  <>
                    <Loader2 className="h-3.5 w-3.5 animate-spin" />
                    Testing &amp; Connecting...
                  </>
                ) : (
                  <>
                    <CheckCircle2 className="h-3.5 w-3.5" />
                    Test &amp; Connect
                  </>
                )}
              </button>
            </div>
          </Dialog.Content>
        </Dialog.Portal>
      </Dialog.Root>
    </div>
  );
}
