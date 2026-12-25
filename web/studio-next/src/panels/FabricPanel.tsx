import { useCallback, useEffect, useMemo, useRef, useState } from "react";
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
  Plus,
  FileJson,
  Ban,
  Search,
  ArrowRight,
  X,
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
  id?: string;
  domain?: string;
  category?: string;
  source?: string;
  publisher?: string;
  licence?: string;
  license?: string;
  manifest_status?: string;
  sha256?: string;
  snapshot?: string;
  description?: string;
}

interface DataProduct {
  id: string;
  title?: string;
  owner_org?: string;
  classification?: string;
  status?: string;
  tenant_id?: string;
}

interface ProductVersion {
  product_id: string;
  version: number;
  input_dataset_versions?: string[];
}

interface Certification {
  id: string;
  product_id?: string;
  product_version?: number;
  certifiers?: string[];
  revocation_status?: string;
  expires_at?: string;
  active?: boolean;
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

function datasetName(c: CatalogEntry): string {
  return c.dataset || c.id || "";
}

export function FabricPanel({ tenant, onNotify }: Props) {
  const [tab, setTab] = useState<FabricTab>("overview");
  const [loading, setLoading] = useState(false);
  const [unavailableMsg, setUnavailableMsg] = useState<string | null>(null);
  const [errorMsg, setErrorMsg] = useState<string | null>(null);

  const [overview, setOverview] = useState<FabricOverview | null>(null);
  const [catalog, setCatalog] = useState<CatalogEntry[]>([]);
  const [catalogSearch, setCatalogSearch] = useState("");
  const [catalogDomain, setCatalogDomain] = useState("");
  const [catalogCategory, setCatalogCategory] = useState("");
  const [selectedDataset, setSelectedDataset] = useState<CatalogEntry | null>(
    null
  );

  // Data Products + Certification workflow state
  const [products, setProducts] = useState<DataProduct[]>([]);
  const [showCreateProduct, setShowCreateProduct] = useState(false);
  const [newDpId, setNewDpId] = useState("");
  const [newDpTitle, setNewDpTitle] = useState("");
  const [newDpOwner, setNewDpOwner] = useState("");
  const [newDpClass, setNewDpClass] = useState("CAT-1");
  const [selectedProduct, setSelectedProduct] = useState<DataProduct | null>(
    null
  );
  const [versions, setVersions] = useState<ProductVersion[]>([]);
  const [selectedVersion, setSelectedVersion] = useState<number | null>(null);
  const [newVersionInputs, setNewVersionInputs] = useState("");
  const [certs, setCerts] = useState<Certification[]>([]);
  const [certifiersInput, setCertifiersInput] = useState(
    "steward-a, steward-b"
  );
  const [certExpiryHours, setCertExpiryHours] = useState("24");
  const [manifestData, setManifestData] = useState<Record<
    string,
    unknown
  > | null>(null);
  const [mutating, setMutating] = useState(false);

  // Governed Query state (Form + JSON modes)
  const [queryMode, setQueryMode] = useState<"form" | "json">("form");
  const [qEntity, setQEntity] = useState("District");
  const [qReturn, setQReturn] = useState("district_name");
  const [qDatasets, setQDatasets] = useState<string[]>(["LGD_DISTRICTS"]);
  const [qLimit, setQLimit] = useState("50");
  const [qProductId, setQProductId] = useState("");
  const [qProductVersion, setQProductVersion] = useState("");
  const [queryText, setQueryText] = useState(DEFAULT_QUERY_JSON);
  const [queryResult, setQueryResult] = useState<string | null>(null);
  const [queryError, setQueryError] = useState<{
    message: string;
    code?: string;
    reasons?: string[];
  } | null>(null);
  const [queryRunning, setQueryRunning] = useState(false);

  // Audit state
  const [auditEntries, setAuditEntries] = useState<AuditEntry[]>([]);
  const [auditDecisionFilter, setAuditDecisionFilter] = useState<
    "all" | "allowed" | "denied"
  >("all");
  const [auditSearch, setAuditSearch] = useState("");

  // Request version counters enforce AGENTS.md §16: tenant, tab, or selection
  // switches immediately invalidate in-flight responses and clear stale state.
  const reqVerRef = useRef(0);
  const detailVerRef = useRef(0);

  const clearSelection = useCallback(() => {
    detailVerRef.current++;
    setSelectedDataset(null);
    setSelectedProduct(null);
    setVersions([]);
    setSelectedVersion(null);
    setCerts([]);
    setManifestData(null);
  }, []);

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
    setMutating(false);
    clearSelection();
  }, [clearSelection]);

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
        } else if (targetTab === "catalog" || targetTab === "query") {
          const data = await apiGet<{
            entries?: CatalogEntry[];
            datasets?: CatalogEntry[];
          }>(`/fabric/v1/catalog${qs}`, { skipAuthRedirect: true });
          if (reqVerRef.current !== ver) return;
          const list = Array.isArray(data?.entries)
            ? data.entries
            : Array.isArray(data?.datasets)
            ? data.datasets
            : [];
          setCatalog(list);
        } else if (targetTab === "products") {
          const data = await apiGet<
            { products?: DataProduct[] } | DataProduct[]
          >(`/fabric/v1/data-products${qs}`, { skipAuthRedirect: true });
          if (reqVerRef.current !== ver) return;
          const list = Array.isArray(data)
            ? data
            : Array.isArray(data?.products)
            ? data.products
            : [];
          setProducts(list);
        } else if (targetTab === "audit") {
          const data = await apiGet<{ entries?: AuditEntry[] }>(
            `/fabric/v1/audit${qs ? `${qs}&limit=100` : "?limit=100"}`,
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

  // Immediately clear state and invalidate pending calls on tenant/tab switch.
  useEffect(() => {
    reqVerRef.current++;
    clearAll();
    void loadCurrentTab(tab, tenant);
  }, [tenant, tab, clearAll, loadCurrentTab]);

  // Load versions for a selected product.
  const openProduct = async (product: DataProduct) => {
    const dv = ++detailVerRef.current;
    setSelectedProduct(product);
    setVersions([]);
    setSelectedVersion(null);
    setCerts([]);
    setManifestData(null);
    setErrorMsg(null);
    try {
      const qs = tenantQuery(tenant);
      const data = await apiGet<{ versions?: ProductVersion[] } | ProductVersion[]>(
        `/fabric/v1/data-products/${encodeURIComponent(product.id)}/versions${qs}`,
        { skipAuthRedirect: true }
      );
      if (detailVerRef.current !== dv) return;
      const list = Array.isArray(data)
        ? data
        : Array.isArray(data?.versions)
        ? data.versions
        : [];
      setVersions(list);
      if (list.length > 0) {
        const latest = list[list.length - 1].version;
        void loadVersionDetails(product.id, latest);
      }
    } catch (err) {
      if (detailVerRef.current !== dv) return;
      setErrorMsg(err instanceof Error ? err.message : String(err));
    }
  };

  const loadVersionDetails = async (productId: string, version: number) => {
    const dv = ++detailVerRef.current;
    setSelectedVersion(version);
    setCerts([]);
    setManifestData(null);
    const qs = tenantQuery(tenant);
    try {
      const [cRes, mRes] = await Promise.allSettled([
        apiGet<{ certifications?: Certification[] } | Certification[]>(
          `/fabric/v1/data-products/${encodeURIComponent(productId)}/versions/${version}/certifications${qs}`,
          { skipAuthRedirect: true }
        ),
        apiGet<Record<string, unknown>>(
          `/fabric/v1/data-products/${encodeURIComponent(productId)}/versions/${version}/manifest${qs}`,
          { skipAuthRedirect: true }
        ),
      ]);
      if (detailVerRef.current !== dv) return;
      if (cRes.status === "fulfilled") {
        const val = cRes.value;
        setCerts(
          Array.isArray(val)
            ? val
            : Array.isArray(val?.certifications)
            ? val.certifications
            : []
        );
      }
      if (mRes.status === "fulfilled") {
        setManifestData(mRes.value ?? null);
      }
    } catch (err) {
      if (detailVerRef.current !== dv) return;
      setErrorMsg(err instanceof Error ? err.message : String(err));
    }
  };

  const handleCreateProduct = async () => {
    if (!newDpId.trim()) {
      setErrorMsg("Product ID is required.");
      return;
    }
    setMutating(true);
    setErrorMsg(null);
    try {
      const qs = tenantQuery(tenant);
      const created = await apiPost<DataProduct>(
        `/fabric/v1/data-products${qs}`,
        {
          id: newDpId.trim(),
          title: newDpTitle.trim() || newDpId.trim(),
          owner_org: newDpOwner.trim() || tenant || "local",
          classification: newDpClass,
        },
        { skipAuthRedirect: true }
      );
      onNotify("success", `Created data product ${created.id}`);
      setNewDpId("");
      setNewDpTitle("");
      setShowCreateProduct(false);
      await loadCurrentTab("products", tenant);
      void openProduct(created);
    } catch (err) {
      setErrorMsg(err instanceof Error ? err.message : String(err));
    } finally {
      setMutating(false);
    }
  };

  const handleCreateVersion = async () => {
    if (!selectedProduct) return;
    const inputs = newVersionInputs
      .split(",")
      .map((s) => s.trim())
      .filter(Boolean);
    if (inputs.length === 0) {
      setErrorMsg("Enter at least one input dataset version (e.g. LGD_DISTRICTS@v1).");
      return;
    }
    setMutating(true);
    setErrorMsg(null);
    try {
      const qs = tenantQuery(tenant);
      await apiPost(
        `/fabric/v1/data-products/${encodeURIComponent(selectedProduct.id)}/versions${qs}`,
        { input_dataset_versions: inputs },
        { skipAuthRedirect: true }
      );
      onNotify("success", `Created new version for ${selectedProduct.id}`);
      setNewVersionInputs("");
      await openProduct(selectedProduct);
    } catch (err) {
      setErrorMsg(err instanceof Error ? err.message : String(err));
    } finally {
      setMutating(false);
    }
  };

  const handleIssueCert = async () => {
    if (!selectedProduct || !selectedVersion) return;
    const certifiers = certifiersInput
      .split(",")
      .map((s) => s.trim())
      .filter(Boolean);
    if (certifiers.length === 0) {
      setErrorMsg("Enter at least one certifier.");
      return;
    }
    const hrs = Math.max(1, Number(certExpiryHours) || 24);
    const expiresAt = new Date(Date.now() + hrs * 3600_000).toISOString();
    setMutating(true);
    setErrorMsg(null);
    try {
      const qs = tenantQuery(tenant);
      await apiPost(
        `/fabric/v1/data-products/${encodeURIComponent(selectedProduct.id)}/versions/${selectedVersion}/certifications${qs}`,
        { certifiers, expires_at: expiresAt },
        { skipAuthRedirect: true }
      );
      onNotify(
        "success",
        `Issued certification for ${selectedProduct.id}@v${selectedVersion}`
      );
      await loadVersionDetails(selectedProduct.id, selectedVersion);
    } catch (err) {
      setErrorMsg(err instanceof Error ? err.message : String(err));
    } finally {
      setMutating(false);
    }
  };

  const handleRevokeCert = async (certId: string) => {
    if (!selectedProduct || !selectedVersion) return;
    setMutating(true);
    setErrorMsg(null);
    try {
      const qs = tenantQuery(tenant);
      await apiPost(
        `/fabric/v1/certifications/${encodeURIComponent(certId)}/revoke${qs}`,
        {},
        { skipAuthRedirect: true }
      );
      onNotify("info", `Revoked certification ${certId}`);
      await loadVersionDetails(selectedProduct.id, selectedVersion);
    } catch (err) {
      setErrorMsg(err instanceof Error ? err.message : String(err));
    } finally {
      setMutating(false);
    }
  };

  const buildQueryPayload = (): unknown | null => {
    if (queryMode === "json") {
      try {
        return JSON.parse(queryText);
      } catch {
        setQueryError({
          message: "Query must be valid structured JSON (no raw SQL pass-through).",
        });
        return null;
      }
    }
    const fields = qReturn
      .split(",")
      .map((s) => s.trim())
      .filter(Boolean);
    const payload: Record<string, unknown> = {
      entity: qEntity.trim(),
      return: fields,
      datasets: qDatasets,
      limit: Math.max(1, Number(qLimit) || 50),
    };
    if (qProductId.trim()) {
      payload.product_id = qProductId.trim();
      const pv = Number(qProductVersion);
      if (pv > 0) payload.product_version = pv;
    }
    return payload;
  };

  const runGovernedQuery = async () => {
    const ver = ++reqVerRef.current;
    setQueryError(null);
    setQueryResult(null);
    const parsed = buildQueryPayload();
    if (!parsed) return;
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
      if (err instanceof ApiError) {
        const body =
          err.body && typeof err.body === "object"
            ? (err.body as Record<string, unknown>)
            : null;
        setQueryError({
          message: err.message,
          code: typeof body?.code === "string" ? body.code : undefined,
          reasons: Array.isArray(body?.reasons)
            ? body.reasons.map(String)
            : undefined,
        });
        if (err.status === 503) {
          setUnavailableMsg(
            "Fabric control plane is not connected. Set AIKOQL_FABRIC_URL on the AIKOQL server."
          );
        }
      } else {
        setQueryError({
          message: err instanceof Error ? err.message : String(err),
        });
      }
    } finally {
      if (reqVerRef.current === ver) {
        setQueryRunning(false);
      }
    }
  };

  const domains = useMemo(
    () =>
      Array.from(
        new Set(catalog.map((c) => c.domain).filter((x): x is string => Boolean(x)))
      ).sort(),
    [catalog]
  );

  const categories = useMemo(
    () =>
      Array.from(
        new Set(
          catalog.map((c) => c.category).filter((x): x is string => Boolean(x))
        )
      ).sort(),
    [catalog]
  );

  const filteredCatalog = useMemo(() => {
    const q = catalogSearch.trim().toLowerCase();
    return catalog.filter((c) => {
      if (catalogDomain && c.domain !== catalogDomain) return false;
      if (catalogCategory && c.category !== catalogCategory) return false;
      if (!q) return true;
      return [datasetName(c), c.domain, c.source, c.publisher, c.category]
        .filter(Boolean)
        .some((v) => String(v).toLowerCase().includes(q));
    });
  }, [catalog, catalogSearch, catalogDomain, catalogCategory]);

  const filteredAudit = useMemo(() => {
    const q = auditSearch.trim().toLowerCase();
    return auditEntries.filter((e) => {
      if (auditDecisionFilter === "allowed" && !e.allowed) return false;
      if (auditDecisionFilter === "denied" && e.allowed) return false;
      if (!q) return true;
      return [e.actor, e.action, e.resource_id, e.error]
        .filter(Boolean)
        .some((v) => String(v).toLowerCase().includes(q));
    });
  }, [auditEntries, auditDecisionFilter, auditSearch]);

  const prefillQueryForDataset = (ds: CatalogEntry) => {
    const name = datasetName(ds);
    if (name) {
      setQDatasets([name]);
      setQueryText(
        JSON.stringify(
          { entity: qEntity, return: [qReturn || "id"], datasets: [name], limit: 50 },
          null,
          2
        )
      );
    }
    setTab("query");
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
          <h2 className="text-lg font-semibold text-[var(--text-strong)] flex items-center gap-2">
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
          onClick={() => void loadCurrentTab(tab, tenant)}
          disabled={loading}
          className="inline-flex items-center gap-1.5 rounded-md border border-[var(--border)] bg-[var(--surface-elevated)] px-3 py-1.5 text-xs font-medium hover:border-[var(--border-strong)] disabled:opacity-50 cursor-pointer"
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
                "inline-flex items-center gap-1.5 px-3 py-2 text-xs font-medium border-b-2 transition-colors cursor-pointer",
                active
                  ? "border-[var(--accent)] text-[var(--text-strong)]"
                  : "border-transparent text-[var(--muted)] hover:text-[var(--text)]"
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
          <span className="flex-1">{errorMsg}</span>
          <button
            type="button"
            onClick={() => setErrorMsg(null)}
            className="text-red-300 hover:text-white cursor-pointer"
            aria-label="Dismiss error"
          >
            <X className="w-3.5 h-3.5" />
          </button>
        </div>
      )}

      {/* OVERVIEW */}
      {tab === "overview" && !unavailableMsg && (
        <div className="space-y-4">
          <div className="grid grid-cols-1 sm:grid-cols-2 lg:grid-cols-4 gap-3">
            <button
              type="button"
              onClick={() => setTab("catalog")}
              className="text-left rounded-lg border border-[var(--border)] bg-[var(--surface)] p-4 hover:border-[var(--accent)] transition-colors cursor-pointer"
            >
              <div className="text-[11px] uppercase tracking-wide text-[var(--muted)]">
                Datasets
              </div>
              <div className="mt-1 text-2xl font-semibold text-[var(--text-strong)]">
                {overview?.datasets?.total ?? (loading ? "…" : 0)}
              </div>
              <div className="mt-1 text-xs text-[var(--muted)]">
                Profile: {overview?.governance_profile ?? "—"}
              </div>
            </button>
            <button
              type="button"
              onClick={() => setTab("products")}
              className="text-left rounded-lg border border-[var(--border)] bg-[var(--surface)] p-4 hover:border-[var(--accent)] transition-colors cursor-pointer"
            >
              <div className="text-[11px] uppercase tracking-wide text-[var(--muted)]">
                Data Products
              </div>
              <div className="mt-1 text-2xl font-semibold text-[var(--text-strong)]">
                {overview?.data_products?.total ?? (loading ? "…" : 0)}
              </div>
              <div className="mt-1 text-xs text-[var(--muted)]">
                {overview?.data_products?.available
                  ? "Control plane active"
                  : "Unavailable"}
              </div>
            </button>
            <button
              type="button"
              onClick={() => setTab("products")}
              className="text-left rounded-lg border border-[var(--border)] bg-[var(--surface)] p-4 hover:border-[var(--accent)] transition-colors cursor-pointer"
            >
              <div className="text-[11px] uppercase tracking-wide text-[var(--muted)]">
                Certifications
              </div>
              <div className="mt-1 text-2xl font-semibold text-[var(--text-strong)]">
                {overview?.data_products?.certified_active ?? (loading ? "…" : 0)}
              </div>
              <div className="mt-1 text-xs text-[var(--muted)]">
                Revoked: {overview?.data_products?.revoked ?? 0}
              </div>
            </button>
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

          {overview?.datasets?.by_classification &&
            Object.keys(overview.datasets.by_classification).length > 0 && (
              <div className="rounded-lg border border-[var(--border)] bg-[var(--surface)] p-4">
                <div className="text-xs font-semibold text-[var(--text-strong)] mb-2">
                  Datasets by classification
                </div>
                <div className="flex flex-wrap gap-2">
                  {Object.entries(overview.datasets.by_classification).map(
                    ([cat, count]) => (
                      <button
                        key={cat}
                        type="button"
                        onClick={() => {
                          setCatalogCategory(cat);
                          setTab("catalog");
                        }}
                        className="inline-flex items-center gap-1.5 rounded-full border border-[var(--border)] bg-[var(--surface-elevated)] px-2.5 py-1 text-xs hover:border-[var(--accent)] cursor-pointer"
                      >
                        <span className="font-mono font-semibold">{cat}</span>
                        <span className="text-[var(--muted)]">{count}</span>
                      </button>
                    )
                  )}
                </div>
              </div>
            )}
        </div>
      )}

      {/* CATALOG */}
      {tab === "catalog" && !unavailableMsg && (
        <div className="space-y-3">
          <div className="flex flex-wrap items-center gap-2">
            <div className="relative flex-1 min-w-[180px]">
              <Search className="w-3.5 h-3.5 text-[var(--muted)] absolute left-2.5 top-2" />
              <input
                type="text"
                value={catalogSearch}
                onChange={(e) => setCatalogSearch(e.target.value)}
                placeholder="Search datasets, domains, publishers…"
                className="w-full rounded-md border border-[var(--border)] bg-[var(--surface)] pl-8 pr-3 py-1.5 text-xs focus:outline-none focus:ring-1 focus:ring-[var(--accent)]"
              />
            </div>
            <select
              value={catalogDomain}
              onChange={(e) => setCatalogDomain(e.target.value)}
              className="rounded-md border border-[var(--border)] bg-[var(--surface)] px-2.5 py-1.5 text-xs"
            >
              <option value="">All domains</option>
              {domains.map((d) => (
                <option key={d} value={d}>
                  {d}
                </option>
              ))}
            </select>
            <select
              value={catalogCategory}
              onChange={(e) => setCatalogCategory(e.target.value)}
              className="rounded-md border border-[var(--border)] bg-[var(--surface)] px-2.5 py-1.5 text-xs"
            >
              <option value="">All classifications</option>
              {categories.map((c) => (
                <option key={c} value={c}>
                  {c}
                </option>
              ))}
            </select>
          </div>

          <div className="grid grid-cols-1 lg:grid-cols-3 gap-3">
            <div className="lg:col-span-2 overflow-x-auto rounded-lg border border-[var(--border)]">
              <table className="w-full text-left text-xs">
                <thead className="bg-[var(--surface-elevated)] text-[var(--muted)]">
                  <tr>
                    <th className="px-3 py-2 font-medium">Dataset</th>
                    <th className="px-3 py-2 font-medium">Domain</th>
                    <th className="px-3 py-2 font-medium">Category</th>
                    <th className="px-3 py-2 font-medium">Manifest</th>
                  </tr>
                </thead>
                <tbody className="divide-y divide-[var(--border)]">
                  {filteredCatalog.length === 0 ? (
                    <tr>
                      <td
                        colSpan={4}
                        className="px-3 py-6 text-center text-[var(--muted)]"
                      >
                        {loading ? "Loading catalog…" : "No matching datasets."}
                      </td>
                    </tr>
                  ) : (
                    filteredCatalog.map((c, idx) => {
                      const name = datasetName(c);
                      const active =
                        selectedDataset && datasetName(selectedDataset) === name;
                      return (
                        <tr
                          key={name || idx}
                          onClick={() => setSelectedDataset(c)}
                          className={cn(
                            "cursor-pointer transition-colors",
                            active
                              ? "bg-[var(--accent)]/15"
                              : "hover:bg-[var(--surface-elevated)]/60"
                          )}
                        >
                          <td className="px-3 py-2 font-mono">{name || "—"}</td>
                          <td className="px-3 py-2">{c.domain ?? "—"}</td>
                          <td className="px-3 py-2">{c.category ?? "—"}</td>
                          <td className="px-3 py-2">
                            {c.manifest_status ?? "—"}
                          </td>
                        </tr>
                      );
                    })
                  )}
                </tbody>
              </table>
            </div>

            <div className="rounded-lg border border-[var(--border)] bg-[var(--surface)] p-4 h-fit">
              {selectedDataset ? (
                <div className="space-y-3 text-xs">
                  <div className="flex items-start justify-between gap-2">
                    <div className="font-mono font-semibold text-sm text-[var(--text-strong)] break-all">
                      {datasetName(selectedDataset)}
                    </div>
                    <button
                      type="button"
                      onClick={() => setSelectedDataset(null)}
                      className="text-[var(--muted)] hover:text-[var(--text)] cursor-pointer"
                    >
                      <X className="w-4 h-4" />
                    </button>
                  </div>
                  <dl className="space-y-1.5">
                    <div className="flex justify-between gap-2">
                      <dt className="text-[var(--muted)]">Domain</dt>
                      <dd>{selectedDataset.domain ?? "—"}</dd>
                    </div>
                    <div className="flex justify-between gap-2">
                      <dt className="text-[var(--muted)]">Classification</dt>
                      <dd className="font-mono">
                        {selectedDataset.category ?? "—"}
                      </dd>
                    </div>
                    <div className="flex justify-between gap-2">
                      <dt className="text-[var(--muted)]">Source</dt>
                      <dd>{selectedDataset.source ?? "—"}</dd>
                    </div>
                    <div className="flex justify-between gap-2">
                      <dt className="text-[var(--muted)]">Publisher</dt>
                      <dd>{selectedDataset.publisher ?? "—"}</dd>
                    </div>
                    <div className="flex justify-between gap-2">
                      <dt className="text-[var(--muted)]">Licence</dt>
                      <dd>
                        {selectedDataset.licence ??
                          selectedDataset.license ??
                          "—"}
                      </dd>
                    </div>
                    <div className="flex justify-between gap-2">
                      <dt className="text-[var(--muted)]">Manifest</dt>
                      <dd>{selectedDataset.manifest_status ?? "—"}</dd>
                    </div>
                    {selectedDataset.sha256 && (
                      <div className="pt-1">
                        <dt className="text-[var(--muted)] mb-0.5">SHA-256</dt>
                        <dd className="font-mono text-[10px] break-all rounded bg-[var(--bg)] p-1.5 border border-[var(--border)]">
                          {selectedDataset.sha256}
                        </dd>
                      </div>
                    )}
                  </dl>
                  <button
                    type="button"
                    onClick={() => prefillQueryForDataset(selectedDataset)}
                    className="w-full inline-flex items-center justify-center gap-1.5 rounded-md bg-[var(--accent)] px-3 py-1.5 text-xs font-medium text-white hover:opacity-90 cursor-pointer"
                  >
                    Query this dataset
                    <ArrowRight className="w-3.5 h-3.5" />
                  </button>
                </div>
              ) : (
                <div className="text-xs text-[var(--muted)] text-center py-8">
                  Select a dataset to inspect its publisher, licence, manifest
                  status, and jump to a governed query.
                </div>
              )}
            </div>
          </div>
        </div>
      )}

      {/* DATA PRODUCTS & CERTIFICATIONS */}
      {tab === "products" && !unavailableMsg && (
        <div className="space-y-3">
          <div className="flex items-center justify-between gap-2">
            <div className="text-xs text-[var(--muted)]">
              Create data products, add versions, issue/revoke certifications,
              and verify signed manifests.
            </div>
            <button
              type="button"
              onClick={() => setShowCreateProduct((v) => !v)}
              className="inline-flex items-center gap-1.5 rounded-md bg-[var(--accent)] px-3 py-1.5 text-xs font-medium text-white hover:opacity-90 cursor-pointer"
            >
              <Plus className="w-3.5 h-3.5" />
              New Product
            </button>
          </div>

          {showCreateProduct && (
            <div className="rounded-lg border border-[var(--border)] bg-[var(--surface)] p-4 grid grid-cols-1 sm:grid-cols-4 gap-2">
              <input
                type="text"
                value={newDpId}
                onChange={(e) => setNewDpId(e.target.value)}
                placeholder="id (e.g. dp.districts)"
                className="rounded-md border border-[var(--border)] bg-[var(--bg)] px-2.5 py-1.5 text-xs font-mono"
              />
              <input
                type="text"
                value={newDpTitle}
                onChange={(e) => setNewDpTitle(e.target.value)}
                placeholder="Title"
                className="rounded-md border border-[var(--border)] bg-[var(--bg)] px-2.5 py-1.5 text-xs"
              />
              <input
                type="text"
                value={newDpOwner}
                onChange={(e) => setNewDpOwner(e.target.value)}
                placeholder="Owner org"
                className="rounded-md border border-[var(--border)] bg-[var(--bg)] px-2.5 py-1.5 text-xs"
              />
              <div className="flex gap-2">
                <select
                  value={newDpClass}
                  onChange={(e) => setNewDpClass(e.target.value)}
                  className="rounded-md border border-[var(--border)] bg-[var(--bg)] px-2 py-1.5 text-xs"
                >
                  <option value="CAT-1">CAT-1</option>
                  <option value="CAT-2">CAT-2</option>
                  <option value="CAT-3">CAT-3</option>
                </select>
                <button
                  type="button"
                  disabled={mutating}
                  onClick={() => void handleCreateProduct()}
                  className="flex-1 rounded-md bg-[var(--accent)] px-3 py-1.5 text-xs font-medium text-white disabled:opacity-50 cursor-pointer"
                >
                  Create
                </button>
              </div>
            </div>
          )}

          <div className="grid grid-cols-1 lg:grid-cols-2 gap-3">
            <div className="overflow-x-auto rounded-lg border border-[var(--border)] h-fit">
              <table className="w-full text-left text-xs">
                <thead className="bg-[var(--surface-elevated)] text-[var(--muted)]">
                  <tr>
                    <th className="px-3 py-2 font-medium">ID</th>
                    <th className="px-3 py-2 font-medium">Title</th>
                    <th className="px-3 py-2 font-medium">Class</th>
                    <th className="px-3 py-2 font-medium">Status</th>
                  </tr>
                </thead>
                <tbody className="divide-y divide-[var(--border)]">
                  {products.length === 0 ? (
                    <tr>
                      <td
                        colSpan={4}
                        className="px-3 py-6 text-center text-[var(--muted)]"
                      >
                        {loading
                          ? "Loading data products…"
                          : "No data products found for this tenant."}
                      </td>
                    </tr>
                  ) : (
                    products.map((p) => (
                      <tr
                        key={p.id}
                        onClick={() => void openProduct(p)}
                        className={cn(
                          "cursor-pointer transition-colors",
                          selectedProduct?.id === p.id
                            ? "bg-[var(--accent)]/15"
                            : "hover:bg-[var(--surface-elevated)]/60"
                        )}
                      >
                        <td className="px-3 py-2 font-mono">{p.id}</td>
                        <td className="px-3 py-2">{p.title ?? "—"}</td>
                        <td className="px-3 py-2 font-mono">
                          {p.classification ?? "—"}
                        </td>
                        <td className="px-3 py-2">{p.status ?? "DRAFT"}</td>
                      </tr>
                    ))
                  )}
                </tbody>
              </table>
            </div>

            <div className="rounded-lg border border-[var(--border)] bg-[var(--surface)] p-4 space-y-4">
              {selectedProduct ? (
                <>
                  <div className="flex items-center justify-between border-b border-[var(--border)] pb-2">
                    <div>
                      <div className="font-mono text-sm font-semibold text-[var(--text-strong)]">
                        {selectedProduct.id}
                      </div>
                      <div className="text-[11px] text-[var(--muted)]">
                        {selectedProduct.title} ·{" "}
                        {selectedProduct.classification ?? "—"}
                      </div>
                    </div>
                  </div>

                  {/* Create version */}
                  <div className="space-y-1.5">
                    <div className="text-xs font-medium">Versions</div>
                    <div className="flex flex-wrap gap-1.5">
                      {versions.length === 0 ? (
                        <span className="text-xs text-[var(--muted)]">
                          No versions yet.
                        </span>
                      ) : (
                        versions.map((v) => (
                          <button
                            key={v.version}
                            type="button"
                            onClick={() =>
                              void loadVersionDetails(
                                selectedProduct.id,
                                v.version
                              )
                            }
                            className={cn(
                              "rounded border px-2 py-0.5 text-xs font-mono cursor-pointer",
                              selectedVersion === v.version
                                ? "border-[var(--accent)] bg-[var(--accent)]/20"
                                : "border-[var(--border)]"
                            )}
                          >
                            v{v.version}
                          </button>
                        ))
                      )}
                    </div>
                    <div className="flex gap-2 pt-1">
                      <input
                        type="text"
                        value={newVersionInputs}
                        onChange={(e) => setNewVersionInputs(e.target.value)}
                        placeholder="LGD_DISTRICTS@v1, ..."
                        className="flex-1 rounded-md border border-[var(--border)] bg-[var(--bg)] px-2.5 py-1 text-xs font-mono"
                      />
                      <button
                        type="button"
                        disabled={mutating}
                        onClick={() => void handleCreateVersion()}
                        className="rounded-md border border-[var(--border)] bg-[var(--surface-elevated)] px-2.5 py-1 text-xs hover:border-[var(--accent)] cursor-pointer disabled:opacity-50"
                      >
                        Add Version
                      </button>
                    </div>
                  </div>

                  {/* Certifications */}
                  {selectedVersion !== null && (
                    <div className="space-y-2 border-t border-[var(--border)] pt-3">
                      <div className="text-xs font-medium">
                        Certifications (v{selectedVersion})
                      </div>
                      <div className="space-y-1.5">
                        {certs.length === 0 ? (
                          <div className="text-xs text-[var(--muted)]">
                            No certifications issued yet.
                          </div>
                        ) : (
                          certs.map((c) => {
                            const revoked = c.revocation_status === "REVOKED";
                            return (
                              <div
                                key={c.id}
                                className="flex items-center justify-between gap-2 rounded border border-[var(--border)] bg-[var(--bg)] px-2.5 py-1.5 text-xs"
                              >
                                <div className="min-w-0">
                                  <span className="font-mono font-semibold">
                                    {c.id}
                                  </span>{" "}
                                  <span
                                    className={cn(
                                      "ml-1 inline-flex rounded px-1.5 py-0.5 text-[10px]",
                                      revoked
                                        ? "bg-red-500/15 text-red-300"
                                        : "bg-emerald-500/15 text-emerald-300"
                                    )}
                                  >
                                    {revoked ? "REVOKED" : "ACTIVE"}
                                  </span>
                                  <div className="text-[10px] text-[var(--muted)] truncate">
                                    {(c.certifiers ?? []).join(", ")}
                                  </div>
                                </div>
                                {!revoked && (
                                  <button
                                    type="button"
                                    disabled={mutating}
                                    onClick={() => void handleRevokeCert(c.id)}
                                    className="inline-flex items-center gap-1 rounded border border-red-500/40 px-2 py-1 text-[10px] text-red-300 hover:bg-red-500/15 cursor-pointer disabled:opacity-50"
                                  >
                                    <Ban className="w-3 h-3" />
                                    Revoke
                                  </button>
                                )}
                              </div>
                            );
                          })
                        )}
                      </div>
                      <div className="flex flex-wrap gap-2 pt-1">
                        <input
                          type="text"
                          value={certifiersInput}
                          onChange={(e) => setCertifiersInput(e.target.value)}
                          placeholder="certifier-a, certifier-b"
                          className="flex-1 min-w-[140px] rounded-md border border-[var(--border)] bg-[var(--bg)] px-2.5 py-1 text-xs"
                        />
                        <input
                          type="number"
                          min={1}
                          value={certExpiryHours}
                          onChange={(e) => setCertExpiryHours(e.target.value)}
                          className="w-20 rounded-md border border-[var(--border)] bg-[var(--bg)] px-2 py-1 text-xs"
                          title="Expiry in hours"
                        />
                        <button
                          type="button"
                          disabled={mutating}
                          onClick={() => void handleIssueCert()}
                          className="rounded-md bg-emerald-600 px-2.5 py-1 text-xs font-medium text-white hover:bg-emerald-500 cursor-pointer disabled:opacity-50"
                        >
                          Certify
                        </button>
                      </div>
                    </div>
                  )}

                  {/* Manifest preview */}
                  {manifestData && (
                    <div className="space-y-1.5 border-t border-[var(--border)] pt-3">
                      <div className="flex items-center gap-1.5 text-xs font-medium">
                        <FileJson className="w-3.5 h-3.5 text-[var(--accent)]" />
                        Signed Manifest Digest
                      </div>
                      <div className="font-mono text-[10px] break-all rounded bg-[var(--bg)] p-2 border border-[var(--border)]">
                        {String(manifestData.content_digest ?? "—")}
                      </div>
                    </div>
                  )}
                </>
              ) : (
                <div className="text-xs text-[var(--muted)] text-center py-8">
                  Select a data product to manage versions, certifications,
                  revocation, and inspect its signed manifest digest.
                </div>
              )}
            </div>
          </div>
        </div>
      )}

      {/* GOVERNED QUERY */}
      {tab === "query" && (
        <div className="flex flex-col gap-3">
          <div className="flex items-center justify-between gap-2">
            <span className="text-xs text-[var(--muted)]">
              Structured semantic query — raw SQL is refused by policy.
            </span>
            <div className="inline-flex rounded-md border border-[var(--border)] p-0.5 text-xs">
              <button
                type="button"
                onClick={() => setQueryMode("form")}
                className={cn(
                  "px-2.5 py-1 rounded cursor-pointer",
                  queryMode === "form"
                    ? "bg-[var(--accent)] text-white"
                    : "text-[var(--muted)]"
                )}
              >
                Form
              </button>
              <button
                type="button"
                onClick={() => setQueryMode("json")}
                className={cn(
                  "px-2.5 py-1 rounded cursor-pointer",
                  queryMode === "json"
                    ? "bg-[var(--accent)] text-white"
                    : "text-[var(--muted)]"
                )}
              >
                JSON
              </button>
            </div>
          </div>

          {queryMode === "form" ? (
            <div className="rounded-lg border border-[var(--border)] bg-[var(--surface)] p-4 grid grid-cols-1 sm:grid-cols-2 gap-3 text-xs">
              <label className="space-y-1">
                <span className="text-[var(--muted)]">Entity</span>
                <input
                  type="text"
                  value={qEntity}
                  onChange={(e) => {
                    reqVerRef.current++;
                    setQueryResult(null);
                    setQueryError(null);
                    setQEntity(e.target.value);
                  }}
                  className="w-full rounded-md border border-[var(--border)] bg-[var(--bg)] px-2.5 py-1.5 font-mono"
                />
              </label>
              <label className="space-y-1">
                <span className="text-[var(--muted)]">
                  Return fields (comma-separated)
                </span>
                <input
                  type="text"
                  value={qReturn}
                  onChange={(e) => setQReturn(e.target.value)}
                  className="w-full rounded-md border border-[var(--border)] bg-[var(--bg)] px-2.5 py-1.5 font-mono"
                />
              </label>
              <label className="space-y-1 sm:col-span-2">
                <span className="text-[var(--muted)]">
                  Datasets (comma-separated or pick from catalog)
                </span>
                <input
                  type="text"
                  value={qDatasets.join(", ")}
                  onChange={(e) =>
                    setQDatasets(
                      e.target.value
                        .split(",")
                        .map((s) => s.trim())
                        .filter(Boolean)
                    )
                  }
                  className="w-full rounded-md border border-[var(--border)] bg-[var(--bg)] px-2.5 py-1.5 font-mono"
                />
                {catalog.length > 0 && (
                  <div className="flex flex-wrap gap-1 pt-1">
                    {catalog.slice(0, 12).map((c) => {
                      const n = datasetName(c);
                      if (!n) return null;
                      const picked = qDatasets.includes(n);
                      return (
                        <button
                          key={n}
                          type="button"
                          onClick={() =>
                            setQDatasets((prev) =>
                              prev.includes(n)
                                ? prev.filter((x) => x !== n)
                                : [...prev, n]
                            )
                          }
                          className={cn(
                            "rounded border px-1.5 py-0.5 font-mono text-[10px] cursor-pointer",
                            picked
                              ? "border-[var(--accent)] bg-[var(--accent)]/20"
                              : "border-[var(--border)] text-[var(--muted)]"
                          )}
                        >
                          {n}
                        </button>
                      );
                    })}
                  </div>
                )}
              </label>
              <label className="space-y-1">
                <span className="text-[var(--muted)]">Limit</span>
                <input
                  type="number"
                  min={1}
                  max={10000}
                  value={qLimit}
                  onChange={(e) => setQLimit(e.target.value)}
                  className="w-full rounded-md border border-[var(--border)] bg-[var(--bg)] px-2.5 py-1.5"
                />
              </label>
              <div className="grid grid-cols-2 gap-2">
                <label className="space-y-1">
                  <span className="text-[var(--muted)]">
                    Product ID (optional gate)
                  </span>
                  <input
                    type="text"
                    value={qProductId}
                    onChange={(e) => setQProductId(e.target.value)}
                    placeholder="dp.districts"
                    className="w-full rounded-md border border-[var(--border)] bg-[var(--bg)] px-2.5 py-1.5 font-mono"
                  />
                </label>
                <label className="space-y-1">
                  <span className="text-[var(--muted)]">Product version</span>
                  <input
                    type="number"
                    min={1}
                    value={qProductVersion}
                    onChange={(e) => setQProductVersion(e.target.value)}
                    placeholder="1"
                    className="w-full rounded-md border border-[var(--border)] bg-[var(--bg)] px-2.5 py-1.5"
                  />
                </label>
              </div>
            </div>
          ) : (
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
          )}

          <div className="flex items-center gap-2">
            <button
              type="button"
              onClick={() => void runGovernedQuery()}
              disabled={queryRunning}
              className="inline-flex items-center gap-1.5 rounded-md bg-[var(--accent)] px-3 py-1.5 text-xs font-medium text-white hover:opacity-90 disabled:opacity-50 cursor-pointer"
            >
              <Play className="w-3.5 h-3.5" />
              {queryRunning ? "Running…" : "Execute governed query"}
            </button>
          </div>
          {queryError && (
            <div className="rounded-md border border-red-500/40 bg-red-500/10 p-3 text-xs text-red-200 space-y-1">
              <div className="font-semibold flex items-center gap-1.5">
                <XCircle className="w-4 h-4 shrink-0" />
                {queryError.code ? `${queryError.code}: ` : ""}
                {queryError.message}
              </div>
              {queryError.reasons && queryError.reasons.length > 0 && (
                <ul className="list-disc pl-5 font-mono text-[11px]">
                  {queryError.reasons.map((r, i) => (
                    <li key={i}>{r}</li>
                  ))}
                </ul>
              )}
            </div>
          )}
          {queryResult && (
            <pre className="max-h-96 overflow-auto rounded-md border border-[var(--border)] bg-[var(--surface)] p-3 font-mono text-xs">
              {queryResult}
            </pre>
          )}
        </div>
      )}

      {/* AUDIT */}
      {tab === "audit" && !unavailableMsg && (
        <div className="space-y-3">
          <div className="flex flex-wrap items-center gap-2">
            <div className="relative flex-1 min-w-[180px]">
              <Search className="w-3.5 h-3.5 text-[var(--muted)] absolute left-2.5 top-2" />
              <input
                type="text"
                value={auditSearch}
                onChange={(e) => setAuditSearch(e.target.value)}
                placeholder="Filter by actor, action, resource…"
                className="w-full rounded-md border border-[var(--border)] bg-[var(--surface)] pl-8 pr-3 py-1.5 text-xs"
              />
            </div>
            <select
              value={auditDecisionFilter}
              onChange={(e) =>
                setAuditDecisionFilter(
                  e.target.value as "all" | "allowed" | "denied"
                )
              }
              className="rounded-md border border-[var(--border)] bg-[var(--surface)] px-2.5 py-1.5 text-xs"
            >
              <option value="all">All decisions</option>
              <option value="allowed">Allowed only</option>
              <option value="denied">Denied only</option>
            </select>
          </div>
          <div className="overflow-x-auto rounded-lg border border-[var(--border)]">
            <table className="w-full text-left text-xs">
              <thead className="bg-[var(--surface-elevated)] text-[var(--muted)]">
                <tr>
                  <th className="px-3 py-2 font-medium">Time</th>
                  <th className="px-3 py-2 font-medium">Actor</th>
                  <th className="px-3 py-2 font-medium">Action</th>
                  <th className="px-3 py-2 font-medium">Resource</th>
                  <th className="px-3 py-2 font-medium">Decision</th>
                </tr>
              </thead>
              <tbody className="divide-y divide-[var(--border)]">
                {filteredAudit.length === 0 ? (
                  <tr>
                    <td
                      colSpan={5}
                      className="px-3 py-6 text-center text-[var(--muted)]"
                    >
                      {loading
                        ? "Loading audit trail…"
                        : "No matching audit entries."}
                    </td>
                  </tr>
                ) : (
                  filteredAudit.map((e, idx) => (
                    <tr
                      key={`${e.ts ?? ""}-${idx}`}
                      className="hover:bg-[var(--surface-elevated)]/60"
                    >
                      <td className="px-3 py-2 font-mono whitespace-nowrap">
                        {e.ts ?? "—"}
                      </td>
                      <td className="px-3 py-2">{e.actor ?? "—"}</td>
                      <td className="px-3 py-2 font-mono">{e.action ?? "—"}</td>
                      <td className="px-3 py-2 font-mono">
                        {e.resource_id ?? "—"}
                      </td>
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
        </div>
      )}
    </div>
  );
}
