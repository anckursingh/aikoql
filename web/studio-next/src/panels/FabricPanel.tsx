import { useCallback, useEffect, useRef, useState } from "react";
import {
  Layers,
  Database,
  ShieldCheck,
  TerminalSquare,
  ScrollText,
  RefreshCw,
  AlertTriangle,
  CheckCircle2,
  XCircle,
  Play,
} from "lucide-react";
import { ApiError, apiGet, apiPost } from "@/lib/api";
import { cn } from "@/lib/utils";

type FabricTab = "overview" | "catalog" | "products" | "query" | "audit";

interface FabricOverview {
  tenant?: string;
  governance_profile?: string;
  strict_pdp?: boolean;
  datasets?: { total?: number; by_classification?: Record<string, number> };
  data_products?: {
    available?: boolean;
    total?: number;
    certified_active?: number;
    revoked?: number;
  };
  promotions?: { available?: boolean };
  quality?: { available?: boolean };
}

interface CatalogEntry {
  dataset?: string;
  domain?: string;
  category?: string;
  source?: string;
  publisher?: string;
  manifest_status?: string;
}

interface DataProduct {
  id: string;
  title?: string;
  owner_org?: string;
  classification?: string;
  status?: string;
  tenant_id?: string;
}

interface AuditEntry {
  ts?: string;
  actor?: string;
  action?: string;
  stage?: string;
  decision?: string;
  allowed?: boolean;
  resource_id?: string;
  error?: string;
}

interface Props {
  tenant: string;
  onNotify: (kind: "success" | "error" | "info", message: string) => void;
}

const DEFAULT_QUERY_JSON = JSON.stringify(
  {
    entity: "District",
    return: ["district_name"],
    datasets: ["LGD_DISTRICTS"],
    limit: 50,
  },
  null,
  2
);

function tenantQuery(tenant: string): string {
  const t = tenant.trim();
  return t ? `?tenant=${encodeURIComponent(t)}` : "";
}

export function FabricPanel({ tenant, onNotify }: Props) {
  const [tab, setTab] = useState<FabricTab>("overview");
  const [loading, setLoading] = useState(false);
  const [unavailableMsg, setUnavailableMsg] = useState<string | null>(null);
  const [errorMsg, setErrorMsg] = useState<string | null>(null);

  const [overview, setOverview] = useState<FabricOverview | null>(null);
  const [catalog, setCatalog] = useState<CatalogEntry[]>([]);
  const [products, setProducts] = useState<DataProduct[]>([]);
  const [auditEntries, setAuditEntries] = useState<AuditEntry[]>([]);

  const [queryText, setQueryText] = useState(DEFAULT_QUERY_JSON);
  const [queryResult, setQueryResult] = useState<string | null>(null);
  const [queryError, setQueryError] = useState<string | null>(null);
  const [queryRunning, setQueryRunning] = useState(false);

  // Request version counter enforces AGENTS.md §16: tenant or tab switches
  // immediately clear prior state and invalidate in-flight responses.
  const reqVerRef = useRef(0);

  const clearAll = useCallback(() => {
    setOverview(null);
    setCatalog([]);
    setProducts([]);
    setAuditEntries([]);
    setQueryResult(null);
    setQueryError(null);
    setErrorMsg(null);
    setUnavailableMsg(null);
    setLoading(false);
    setQueryRunning(false);
  }, []);

  const loadCurrentTab = useCallback(
    async (targetTab: FabricTab, targetTenant: string) => {
      const ver = ++reqVerRef.current;
      setLoading(true);
      setErrorMsg(null);
      setUnavailableMsg(null);
      const qs = tenantQuery(targetTenant);
      try {
        if (targetTab === "overview") {
          const data = await apiGet<FabricOverview>(
            `/fabric/v1/fabric/overview${qs}`,
            { skipAuthRedirect: true }
          );
          if (reqVerRef.current !== ver) return;
          setOverview(data ?? null);
        } else if (targetTab === "catalog") {
          const data = await apiGet<{ entries?: CatalogEntry[]; datasets?: CatalogEntry[] }>(
            `/fabric/v1/catalog${qs}`,
            { skipAuthRedirect: true }
          );
          if (reqVerRef.current !== ver) return;
          const list = Array.isArray(data?.entries)
            ? data.entries
            : Array.isArray(data?.datasets)
            ? data.datasets
            : [];
          setCatalog(list);
        } else if (targetTab === "products") {
          const data = await apiGet<{ products?: DataProduct[] } | DataProduct[]>(
            `/fabric/v1/data-products${qs}`,
            { skipAuthRedirect: true }
          );
          if (reqVerRef.current !== ver) return;
          const list = Array.isArray(data)
            ? data
            : Array.isArray(data?.products)
            ? data.products
            : [];
          setProducts(list);
        } else if (targetTab === "audit") {
          const data = await apiGet<{ entries?: AuditEntry[] }>(
            `/fabric/v1/audit${qs ? `${qs}&limit=50` : "?limit=50"}`,
            { skipAuthRedirect: true }
          );
          if (reqVerRef.current !== ver) return;
          setAuditEntries(Array.isArray(data?.entries) ? data.entries : []);
        }
      } catch (err) {
        if (reqVerRef.current !== ver) return;
        if (err instanceof ApiError && err.status === 503) {
          setUnavailableMsg(
            "Fabric control plane is not connected. Set AIKOQL_FABRIC_URL (and AIKOQL_FABRIC_TOKEN) on the AIKOQL server to enable /fabric/*."
          );
        } else {
          setErrorMsg(err instanceof Error ? err.message : String(err));
        }
      } finally {
        if (reqVerRef.current === ver) {
          setLoading(false);
        }
      }
    },
    []
  );

  // Immediately invalidate and clear state whenever tenant changes.
  useEffect(() => {
    reqVerRef.current++;
    clearAll();
    if (tab !== "query") {
      void loadCurrentTab(tab, tenant);
    }
  }, [tenant, tab, clearAll, loadCurrentTab]);

  const runGovernedQuery = async () => {
    const ver = ++reqVerRef.current;
    setQueryError(null);
    setQueryResult(null);
    let parsed: unknown;
    try {
      parsed = JSON.parse(queryText);
    } catch {
      setQueryError("Query must be valid structured JSON (no raw SQL pass-through).");
      return;
    }
    setQueryRunning(true);
    try {
      const qs = tenantQuery(tenant);
      const data = await apiPost(`/fabric/v1/query${qs}`, parsed, {
        skipAuthRedirect: true,
      });
      if (reqVerRef.current !== ver) return;
      setQueryResult(JSON.stringify(data, null, 2));
      onNotify("success", "Governed query completed");
    } catch (err) {
      if (reqVerRef.current !== ver) return;
      const msg = err instanceof Error ? err.message : String(err);
      setQueryError(msg);
      if (err instanceof ApiError && err.status === 503) {
        setUnavailableMsg(
          "Fabric control plane is not connected. Set AIKOQL_FABRIC_URL on the AIKOQL server."
        );
      }
    } finally {
      if (reqVerRef.current === ver) {
        setQueryRunning(false);
      }
    }
  };

  const tabs: { id: FabricTab; label: string; icon: typeof Layers }[] = [
    { id: "overview", label: "Overview", icon: Layers },
    { id: "catalog", label: "Catalog", icon: Database },
    { id: "products", label: "Data Products", icon: ShieldCheck },
    { id: "query", label: "Governed Query", icon: TerminalSquare },
    { id: "audit", label: "Audit", icon: ScrollText },
  ];

  return (
    <div className="flex flex-col gap-4 p-4 max-w-6xl mx-auto w-full">
      <div className="flex flex-wrap items-center justify-between gap-3 border-b border-[var(--border)] pb-3">
        <div>
          <h2 className="text-lg font-semibold text-[var(--fg)] flex items-center gap-2">
            <Layers className="w-5 h-5 text-[var(--accent)]" />
            Data Fabric
          </h2>
          <p className="text-xs text-[var(--muted)]">
            Governed control plane via same-origin <code>/fabric/*</code> relay
            {tenant ? ` · tenant: ${tenant}` : " · scope: default"}
          </p>
        </div>
        <button
          type="button"
          onClick={() => {
            if (tab !== "query") void loadCurrentTab(tab, tenant);
          }}
          disabled={loading || tab === "query"}
          className="inline-flex items-center gap-1.5 rounded-md border border-[var(--border)] px-3 py-1.5 text-xs font-medium hover:bg-[var(--surface-2)] disabled:opacity-50"
        >
          <RefreshCw className={cn("w-3.5 h-3.5", loading && "animate-spin")} />
          Refresh
        </button>
      </div>

      <div className="flex flex-wrap gap-1 border-b border-[var(--border)]">
        {tabs.map((item) => {
          const Icon = item.icon;
          const active = tab === item.id;
          return (
            <button
              key={item.id}
              type="button"
              onClick={() => setTab(item.id)}
              className={cn(
                "inline-flex items-center gap-1.5 px-3 py-2 text-xs font-medium border-b-2 transition-colors",
                active
                  ? "border-[var(--accent)] text-[var(--fg)]"
                  : "border-transparent text-[var(--muted)] hover:text-[var(--fg)]"
              )}
            >
              <Icon className="w-3.5 h-3.5" />
              {item.label}
            </button>
          );
        })}
      </div>

      {unavailableMsg && (
        <div className="rounded-md border border-amber-500/40 bg-amber-500/10 p-3 text-xs text-amber-200 flex items-start gap-2">
          <AlertTriangle className="w-4 h-4 shrink-0 mt-0.5" />
          <span>{unavailableMsg}</span>
        </div>
      )}

      {errorMsg && (
        <div className="rounded-md border border-red-500/40 bg-red-500/10 p-3 text-xs text-red-200 flex items-start gap-2">
          <XCircle className="w-4 h-4 shrink-0 mt-0.5" />
          <span>{errorMsg}</span>
        </div>
      )}

      {tab === "overview" && !unavailableMsg && (
        <div className="grid grid-cols-1 sm:grid-cols-2 lg:grid-cols-4 gap-3">
          <div className="rounded-lg border border-[var(--border)] bg-[var(--surface)] p-4">
            <div className="text-[11px] uppercase tracking-wide text-[var(--muted)]">
              Datasets
            </div>
            <div className="mt-1 text-2xl font-semibold">
              {overview?.datasets?.total ?? (loading ? "…" : 0)}
            </div>
            <div className="mt-1 text-xs text-[var(--muted)]">
              Profile: {overview?.governance_profile ?? "—"}
            </div>
          </div>
          <div className="rounded-lg border border-[var(--border)] bg-[var(--surface)] p-4">
            <div className="text-[11px] uppercase tracking-wide text-[var(--muted)]">
              Data Products
            </div>
            <div className="mt-1 text-2xl font-semibold">
              {overview?.data_products?.total ?? (loading ? "…" : 0)}
            </div>
            <div className="mt-1 text-xs text-[var(--muted)]">
              {overview?.data_products?.available ? "Control plane active" : "Unavailable"}
            </div>
          </div>
          <div className="rounded-lg border border-[var(--border)] bg-[var(--surface)] p-4">
            <div className="text-[11px] uppercase tracking-wide text-[var(--muted)]">
              Certifications
            </div>
            <div className="mt-1 text-2xl font-semibold">
              {overview?.data_products?.certified_active ?? (loading ? "…" : 0)}
            </div>
            <div className="mt-1 text-xs text-[var(--muted)]">
              Revoked: {overview?.data_products?.revoked ?? 0}
            </div>
          </div>
          <div className="rounded-lg border border-[var(--border)] bg-[var(--surface)] p-4">
            <div className="text-[11px] uppercase tracking-wide text-[var(--muted)]">
              Strict PDP
            </div>
            <div className="mt-1 flex items-center gap-1.5 text-lg font-semibold">
              {overview?.strict_pdp ? (
                <>
                  <CheckCircle2 className="w-5 h-5 text-emerald-400" />
                  Enabled
                </>
              ) : (
                <>
                  <AlertTriangle className="w-5 h-5 text-amber-400" />
                  Local mode
                </>
              )}
            </div>
            <div className="mt-1 text-xs text-[var(--muted)]">
              Tenant: {overview?.tenant ?? (tenant || "default")}
            </div>
          </div>
        </div>
      )}

      {tab === "catalog" && !unavailableMsg && (
        <div className="overflow-x-auto rounded-lg border border-[var(--border)]">
          <table className="w-full text-left text-xs">
            <thead className="bg-[var(--surface-2)] text-[var(--muted)]">
              <tr>
                <th className="px-3 py-2 font-medium">Dataset</th>
                <th className="px-3 py-2 font-medium">Domain</th>
                <th className="px-3 py-2 font-medium">Category</th>
                <th className="px-3 py-2 font-medium">Source</th>
                <th className="px-3 py-2 font-medium">Manifest</th>
              </tr>
            </thead>
            <tbody className="divide-y divide-[var(--border)]">
              {catalog.length === 0 ? (
                <tr>
                  <td colSpan={5} className="px-3 py-6 text-center text-[var(--muted)]">
                    {loading ? "Loading catalog…" : "No datasets registered."}
                  </td>
                </tr>
              ) : (
                catalog.map((c, idx) => (
                  <tr key={c.dataset ?? idx} className="hover:bg-[var(--surface-2)]/50">
                    <td className="px-3 py-2 font-mono">{c.dataset ?? "—"}</td>
                    <td className="px-3 py-2">{c.domain ?? "—"}</td>
                    <td className="px-3 py-2">{c.category ?? "—"}</td>
                    <td className="px-3 py-2">{c.source ?? "—"}</td>
                    <td className="px-3 py-2">{c.manifest_status ?? "—"}</td>
                  </tr>
                ))
              )}
            </tbody>
          </table>
        </div>
      )}

      {tab === "products" && !unavailableMsg && (
        <div className="overflow-x-auto rounded-lg border border-[var(--border)]">
          <table className="w-full text-left text-xs">
            <thead className="bg-[var(--surface-2)] text-[var(--muted)]">
              <tr>
                <th className="px-3 py-2 font-medium">ID</th>
                <th className="px-3 py-2 font-medium">Title</th>
                <th className="px-3 py-2 font-medium">Owner</th>
                <th className="px-3 py-2 font-medium">Classification</th>
                <th className="px-3 py-2 font-medium">Status</th>
              </tr>
            </thead>
            <tbody className="divide-y divide-[var(--border)]">
              {products.length === 0 ? (
                <tr>
                  <td colSpan={5} className="px-3 py-6 text-center text-[var(--muted)]">
                    {loading ? "Loading data products…" : "No data products found for this tenant."}
                  </td>
                </tr>
              ) : (
                products.map((p) => (
                  <tr key={p.id} className="hover:bg-[var(--surface-2)]/50">
                    <td className="px-3 py-2 font-mono">{p.id}</td>
                    <td className="px-3 py-2">{p.title ?? "—"}</td>
                    <td className="px-3 py-2">{p.owner_org ?? "—"}</td>
                    <td className="px-3 py-2">{p.classification ?? "—"}</td>
                    <td className="px-3 py-2">{p.status ?? "DRAFT"}</td>
                  </tr>
                ))
              )}
            </tbody>
          </table>
        </div>
      )}

      {tab === "query" && (
        <div className="flex flex-col gap-3">
          <textarea
            value={queryText}
            onChange={(e) => {
              reqVerRef.current++;
              setQueryResult(null);
              setQueryError(null);
              setQueryText(e.target.value);
            }}
            rows={8}
            spellCheck={false}
            className="w-full rounded-md border border-[var(--border)] bg-[var(--surface)] p-3 font-mono text-xs focus:outline-none focus:ring-1 focus:ring-[var(--accent)]"
          />
          <div className="flex items-center gap-2">
            <button
              type="button"
              onClick={() => void runGovernedQuery()}
              disabled={queryRunning}
              className="inline-flex items-center gap-1.5 rounded-md bg-[var(--accent)] px-3 py-1.5 text-xs font-medium text-white hover:opacity-90 disabled:opacity-50"
            >
              <Play className="w-3.5 h-3.5" />
              {queryRunning ? "Running…" : "Execute governed query"}
            </button>
          </div>
          {queryError && (
            <div className="rounded-md border border-red-500/40 bg-red-500/10 p-3 text-xs text-red-200 font-mono whitespace-pre-wrap">
              {queryError}
            </div>
          )}
          {queryResult && (
            <pre className="max-h-96 overflow-auto rounded-md border border-[var(--border)] bg-[var(--surface)] p-3 font-mono text-xs">
              {queryResult}
            </pre>
          )}
        </div>
      )}

      {tab === "audit" && !unavailableMsg && (
        <div className="overflow-x-auto rounded-lg border border-[var(--border)]">
          <table className="w-full text-left text-xs">
            <thead className="bg-[var(--surface-2)] text-[var(--muted)]">
              <tr>
                <th className="px-3 py-2 font-medium">Time</th>
                <th className="px-3 py-2 font-medium">Actor</th>
                <th className="px-3 py-2 font-medium">Action</th>
                <th className="px-3 py-2 font-medium">Resource</th>
                <th className="px-3 py-2 font-medium">Decision</th>
              </tr>
            </thead>
            <tbody className="divide-y divide-[var(--border)]">
              {auditEntries.length === 0 ? (
                <tr>
                  <td colSpan={5} className="px-3 py-6 text-center text-[var(--muted)]">
                    {loading ? "Loading audit trail…" : "No audit entries yet."}
                  </td>
                </tr>
              ) : (
                auditEntries.map((e, idx) => (
                  <tr key={`${e.ts ?? ""}-${idx}`} className="hover:bg-[var(--surface-2)]/50">
                    <td className="px-3 py-2 font-mono whitespace-nowrap">{e.ts ?? "—"}</td>
                    <td className="px-3 py-2">{e.actor ?? "—"}</td>
                    <td className="px-3 py-2 font-mono">{e.action ?? "—"}</td>
                    <td className="px-3 py-2 font-mono">{e.resource_id ?? "—"}</td>
                    <td className="px-3 py-2">
                      <span
                        className={cn(
                          "inline-flex rounded px-1.5 py-0.5 text-[10px] font-medium",
                          e.allowed
                            ? "bg-emerald-500/15 text-emerald-300"
                            : "bg-red-500/15 text-red-300"
                        )}
                      >
                        {e.decision ?? (e.allowed ? "allowed" : "denied")}
                      </span>
                    </td>
                  </tr>
                ))
              )}
            </tbody>
          </table>
        </div>
      )}
    </div>
  );
}
