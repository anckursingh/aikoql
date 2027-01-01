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
  Cpu,
} from "lucide-react";
import { ApiError, apiGet, apiPost } from "@/lib/api";
import { cn } from "@/lib/utils";

type FabricTab = "overview" | "catalog" | "products" | "query" | "plugins" | "audit";

interface InsightCheckResult {
  id?: string;
  run_id?: string;
  check_id?: string;
  plugin_id?: string;
  plugin_version?: string;
  artifact_digest?: string;
  resource_id?: string;
  status?: string;
  evidence?: Record<string, unknown>;
  created_at?: string;
}

interface InsightFinding {
  id?: string;
  run_id?: string;
  check_result_id?: string;
  plugin_id?: string;
  plugin_version?: string;
  resource_id?: string;
  field?: string;
  severity?: string;
  score?: number;
  status?: string;
  evidence?: Record<string, unknown>;
  created_at?: string;
}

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
  dataset_id?: string;
  title?: string;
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
  initialTab?: FabricTab;
  onNotify: (kind: "success" | "error" | "info", message: string) => void;
}

const DEFAULT_QUERY_JSON = JSON.stringify(
  {
    entity: "",
    return: [],
    datasets: [],
    limit: 50,
  },
  null,
  2
);

function tenantHeaders(tenant: string): HeadersInit | undefined {
  const t = tenant.trim();
  return t ? { "X-Aikoql-Tenant": t } : undefined;
}

function datasetName(c: CatalogEntry): string {
  return c.dataset_id || c.dataset || c.id || "";
}

export function FabricPanel({ tenant, initialTab = "overview", onNotify }: Props) {
  const [tab, setTab] = useState<FabricTab>(initialTab);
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
  const [mutatingByTenant, setMutatingByTenant] = useState<
    Record<string, boolean>
  >({});
  const mutating = Boolean(mutatingByTenant[tenant || "local"]);

  // Governed Query state (Form + JSON modes)
  const [queryMode, setQueryMode] = useState<"form" | "json">("form");
  const [qEntity, setQEntity] = useState("");
  const [qReturn, setQReturn] = useState("");
  const [datasetInput, setDatasetInput] = useState("");
  const qDatasets = datasetInput.split(",").map((dataset) => dataset.trim()).filter(Boolean);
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

  // Plugin Plane (read-only evidence + allow-listed runner) state
  const [pluginCandidateId, setPluginCandidateId] = useState("");
  const pluginCandidateIdRef = useRef("");
  pluginCandidateIdRef.current = pluginCandidateId;
  const [checkResults, setCheckResults] = useState<InsightCheckResult[]>([]);
  const [findings, setFindings] = useState<InsightFinding[]>([]);
  const [availablePlugins, setAvailablePlugins] = useState<
    {
      id: string;
      version: string;
      name: string;
      description: string;
      mode: string;
      default_field: string;
    }[]
  >([]);
  const [pluginClasses, setPluginClasses] = useState<string[]>([
    "Invoice",
    "Customer",
    "Album",
    "Artist",
    "Track",
    "InvoiceLine",
  ]);
  const [selectedPluginId, setSelectedPluginId] = useState(
    "anomaly-isolation-forest"
  );
  const [pluginTypeName, setPluginTypeName] = useState("Invoice");
  const [pluginField, setPluginField] = useState("total");
  const [pluginLimit, setPluginLimit] = useState("100");
  const [pluginRunning, setPluginRunning] = useState(false);
  const [pluginRunSummary, setPluginRunSummary] = useState<string | null>(null);
  const [persistToCandidate, setPersistToCandidate] = useState(false);
  const [pluginRunPersisted, setPluginRunPersisted] = useState<{
    runId: string;
    candidateId: string;
    checks: number;
    findings: number;
  } | null>(null);

  // Separate version counters prevent tab loads from stranding query spinners
  // and enforce AGENTS.md §16 across tenant, tab, and selection switches.
  const tabVerRef = useRef(0);
  const queryVerRef = useRef(0);
  const detailVerRef = useRef(0);
  const tenantRef = useRef(tenant);
  tenantRef.current = tenant;

  const invalidateQuery = useCallback(() => {
    queryVerRef.current++;
    setQueryResult(null);
    setQueryError(null);
    setQueryRunning(false);
  }, []);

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
    setCatalogSearch("");
    setCatalogDomain("");
    setCatalogCategory("");
    setProducts([]);
    setShowCreateProduct(false);
    setNewDpId("");
    setNewDpTitle("");
    setNewDpOwner("");
    setNewVersionInputs("");
    setAuditEntries([]);
    setAuditSearch("");
    setCheckResults([]);
    setFindings([]);
    setPluginRunSummary(null);
    setPluginRunPersisted(null);
    setPluginRunning(false);
    setQueryResult(null);
    setQueryError(null);
    setErrorMsg(null);
    setUnavailableMsg(null);
    setLoading(false);
    setQueryRunning(false);
    clearSelection();
  }, [clearSelection]);

  const setTenantMutating = (t: string, busy: boolean) => {
    const key = t || "local";
    setMutatingByTenant((prev) => ({ ...prev, [key]: busy }));
  };

  const loadCurrentTab = useCallback(
    async (targetTab: FabricTab, targetTenant: string) => {
      const ver = ++tabVerRef.current;
      setLoading(true);
      setErrorMsg(null);
      setUnavailableMsg(null);
      const headers = tenantHeaders(targetTenant);
      try {
        if (targetTab === "overview") {
          const data = await apiGet<FabricOverview>(
            "/fabric/v1/fabric/overview",
            { skipAuthRedirect: true, headers }
          );
          if (tabVerRef.current !== ver) return;
          setOverview(data ?? null);
        } else if (targetTab === "catalog" || targetTab === "query") {
          const data = await apiGet<{
            entries?: CatalogEntry[];
            datasets?: CatalogEntry[];
          }>("/fabric/v1/catalog", { skipAuthRedirect: true, headers });
          if (tabVerRef.current !== ver) return;
          const list = Array.isArray(data?.entries)
            ? data.entries
            : Array.isArray(data?.datasets)
            ? data.datasets
            : null;
          if (!list) {
            throw new Error("Malformed catalog response from fabric service.");
          }
          setCatalog(list);
        } else if (targetTab === "products") {
          const data = await apiGet<
            { products?: DataProduct[] } | DataProduct[]
          >("/fabric/v1/data-products", { skipAuthRedirect: true, headers });
          if (tabVerRef.current !== ver) return;
          const list = Array.isArray(data)
            ? data
            : Array.isArray(data?.products)
            ? data.products
            : null;
          if (!list) {
            throw new Error("Malformed data-products response from fabric service.");
          }
          setProducts(list);
        } else if (targetTab === "plugins") {
          const [plRes, ontRes] = await Promise.all([
            apiGet<{
              data?: {
                plugins?: {
                  id: string;
                  version: string;
                  name: string;
                  description: string;
                  mode: string;
                  default_field: string;
                }[];
              };
              plugins?: {
                id: string;
                version: string;
                name: string;
                description: string;
                mode: string;
                default_field: string;
              }[];
            }>("/fabric/v1/plugins", { skipAuthRedirect: true, headers }).catch(
              () => null
            ),
            apiGet<{
              data?: { properties?: { classes?: { name?: string }[] } };
            }>(
              `/api/v1/ontology${targetTenant ? `?tenant=${encodeURIComponent(targetTenant)}` : ""}`,
              { skipAuthRedirect: true, headers }
            ).catch(() => null),
          ]);
          if (tabVerRef.current !== ver) return;
          const pluginsList = plRes?.data?.plugins ?? plRes?.plugins;
          if (Array.isArray(pluginsList) && pluginsList.length > 0) {
            setAvailablePlugins(pluginsList);
          }
          const classes = ontRes?.data?.properties?.classes;
          if (Array.isArray(classes) && classes.length > 0) {
            const names = classes
              .map((c) => c?.name)
              .filter((n): n is string => Boolean(n));
            if (names.length > 0) setPluginClasses(names);
          }
          const cid = pluginCandidateIdRef.current.trim();
          if (!cid) {
            return;
          }
          const qs = `?candidate_id=${encodeURIComponent(cid)}`;
          const [crRes, fRes] = await Promise.all([
            apiGet<{ check_results?: InsightCheckResult[]; results?: InsightCheckResult[] }>(
              `/fabric/v1/insights/check-results${qs}`,
              { skipAuthRedirect: true, headers }
            ),
            apiGet<{ findings?: InsightFinding[] }>(
              `/fabric/v1/insights/findings${qs}`,
              { skipAuthRedirect: true, headers }
            ),
          ]);
          if (tabVerRef.current !== ver) return;
          const crList = Array.isArray(crRes)
            ? (crRes as unknown as InsightCheckResult[])
            : Array.isArray(crRes?.check_results)
            ? crRes.check_results
            : Array.isArray(crRes?.results)
            ? crRes.results
            : [];
          const fList = Array.isArray(fRes)
            ? (fRes as unknown as InsightFinding[])
            : Array.isArray(fRes?.findings)
            ? fRes.findings
            : [];
          setCheckResults(crList);
          setFindings(fList);
        } else if (targetTab === "audit") {
          const data = await apiGet<{ entries?: AuditEntry[] }>(
            "/fabric/v1/audit?limit=100",
            { skipAuthRedirect: true, headers }
          );
          if (tabVerRef.current !== ver) return;
          if (!Array.isArray(data?.entries)) {
            throw new Error("Malformed audit response from fabric service.");
          }
          setAuditEntries(data.entries);
        }
      } catch (err) {
        if (tabVerRef.current !== ver) return;
        if (err instanceof ApiError && err.status === 503) {
          setUnavailableMsg(
            "Fabric control plane is not connected. Set AIKOQL_FABRIC_URL (and AIKOQL_FABRIC_TOKEN) on the AIKOQL server to enable /fabric/*."
          );
        } else {
          setErrorMsg(err instanceof Error ? err.message : String(err));
        }
      } finally {
        if (tabVerRef.current === ver) {
          setLoading(false);
        }
      }
    },
    []
  );

  useEffect(() => {
    setQEntity("");
    setQReturn("");
    setDatasetInput("");
    setQLimit("50");
    setQProductId("");
    setQProductVersion("");
    setQueryMode("form");
    setQueryText(DEFAULT_QUERY_JSON);
  }, [tenant]);

  // Immediately clear state and invalidate pending calls on tenant/tab switch.
  useEffect(() => {
    tabVerRef.current++;
    queryVerRef.current++;
    clearAll();
    void loadCurrentTab(tab, tenant);
  }, [tenant, tab, clearAll, loadCurrentTab]);

  const runPlugin = async () => {
    const typeName = pluginTypeName.trim();
    if (!typeName) {
      setErrorMsg("Enter a dataset/class name to scan.");
      return;
    }
    const candidateId = pluginCandidateId.trim();
    if (persistToCandidate && !candidateId) {
      setErrorMsg("Enter a Fabric candidate_id below to persist evidence to the promotion gate.");
      return;
    }
    const ver = tabVerRef.current;
    const reqTenant = tenant;
    const headers = tenantHeaders(reqTenant);
    setPluginRunning(true);
    setPluginRunSummary(null);
    setPluginRunPersisted(null);
    setErrorMsg(null);
    try {
      const limitNum = Math.min(100, Math.max(1, Number(pluginLimit) || 100));
      const reqBody: Record<string, unknown> = {
        plugin_id: selectedPluginId,
        type_name: typeName,
        field: pluginField.trim(),
        limit: limitNum,
      };
      if (persistToCandidate && candidateId) {
        reqBody.candidate_id = candidateId;
        reqBody.persist_evidence = true;
      }
      const res = await apiPost<{
        data?: {
          artifact_digest?: string;
          rows_sent_to_plugin?: number;
          type_name?: string;
          evidence_persisted?: boolean;
          candidate_id?: string;
          run_id?: string;
          check_results_persisted?: number;
          findings_persisted?: number;
          output?: {
            plugin_id?: string;
            plugin_version?: string;
            summary?: string;
            check_results?: InsightCheckResult[];
            findings?: InsightFinding[];
          };
        };
        artifact_digest?: string;
        rows_sent_to_plugin?: number;
        type_name?: string;
        evidence_persisted?: boolean;
        candidate_id?: string;
        run_id?: string;
        check_results_persisted?: number;
        findings_persisted?: number;
        output?: {
          plugin_id?: string;
          plugin_version?: string;
          summary?: string;
          check_results?: InsightCheckResult[];
          findings?: InsightFinding[];
        };
      }>("/fabric/v1/plugins/run", reqBody, { skipAuthRedirect: true, headers });
      if (tabVerRef.current !== ver || tenantRef.current !== reqTenant) return;
      const payload = res?.data ?? res;
      const out = payload?.output;
      const digest = payload?.artifact_digest ?? "";
      const pid = out?.plugin_id ?? selectedPluginId;
      const pver = out?.plugin_version ?? "0.1.0";
      const mappedChecks: InsightCheckResult[] = (out?.check_results ?? []).map(
        (cr, idx) => ({
          ...cr,
          id: `live-cr-${idx}`,
          plugin_id: pid,
          plugin_version: pver,
          resource_id: payload?.type_name ?? typeName,
          artifact_digest: digest,
        })
      );
      const mappedFindings: InsightFinding[] = (out?.findings ?? []).map(
        (f, idx) => ({
          ...f,
          id: `live-f-${idx}`,
          plugin_id: pid,
          plugin_version: pver,
          resource_id: payload?.type_name ?? typeName,
        })
      );
      setCheckResults(mappedChecks);
      setFindings(mappedFindings);
      const persisted = Boolean(payload?.evidence_persisted && payload?.run_id);
      if (persisted && payload?.run_id) {
        setPluginRunPersisted({
          runId: payload.run_id,
          candidateId: payload.candidate_id ?? candidateId,
          checks: payload.check_results_persisted ?? mappedChecks.length,
          findings: payload.findings_persisted ?? mappedFindings.length,
        });
        void loadCurrentTab("plugins", reqTenant);
      }
      const msg = `${out?.summary ?? "Plugin run completed."} (${payload?.rows_sent_to_plugin ?? 0} rows scanned · ${digest ? digest.slice(0, 19) : "verified"}${persisted ? ` · persisted to ${payload?.candidate_id ?? candidateId}` : ""})`;
      setPluginRunSummary(msg);
      onNotify("success", msg);
    } catch (err) {
      if (tabVerRef.current !== ver || tenantRef.current !== reqTenant) return;
      setErrorMsg(err instanceof Error ? err.message : String(err));
    } finally {
      if (tabVerRef.current === ver && tenantRef.current === reqTenant) {
        setPluginRunning(false);
      }
    }
  };

  // Load versions for a selected product.
  const openProduct = async (product: DataProduct, targetTenant = tenant) => {
    const dv = ++detailVerRef.current;
    const headers = tenantHeaders(targetTenant);
    setSelectedProduct(product);
    setVersions([]);
    setSelectedVersion(null);
    setCerts([]);
    setManifestData(null);
    setErrorMsg(null);
    try {
      const data = await apiGet<{ versions?: ProductVersion[] } | ProductVersion[]>(
        `/fabric/v1/data-products/${encodeURIComponent(product.id)}/versions`,
        { skipAuthRedirect: true, headers }
      );
      if (detailVerRef.current !== dv || tenantRef.current !== targetTenant) return;
      const list = Array.isArray(data)
        ? data
        : Array.isArray(data?.versions)
        ? data.versions
        : [];
      setVersions(list);
      if (list.length > 0) {
        const latest = list[list.length - 1].version;
        void loadVersionDetails(product.id, latest, targetTenant);
      }
    } catch (err) {
      if (detailVerRef.current !== dv || tenantRef.current !== targetTenant) return;
      setErrorMsg(err instanceof Error ? err.message : String(err));
    }
  };

  const loadVersionDetails = async (
    productId: string,
    version: number,
    targetTenant = tenant
  ) => {
    const dv = ++detailVerRef.current;
    const headers = tenantHeaders(targetTenant);
    setSelectedVersion(version);
    setCerts([]);
    setManifestData(null);
    try {
      const [cRes, mRes] = await Promise.allSettled([
        apiGet<{ certifications?: Certification[] } | Certification[]>(
          `/fabric/v1/data-products/${encodeURIComponent(productId)}/versions/${version}/certifications`,
          { skipAuthRedirect: true, headers }
        ),
        apiGet<Record<string, unknown>>(
          `/fabric/v1/data-products/${encodeURIComponent(productId)}/versions/${version}/manifest`,
          { skipAuthRedirect: true, headers }
        ),
      ]);
      if (detailVerRef.current !== dv || tenantRef.current !== targetTenant) return;
      const errors: string[] = [];
      if (cRes.status === "fulfilled") {
        const val = cRes.value;
        setCerts(
          Array.isArray(val)
            ? val
            : Array.isArray(val?.certifications)
            ? val.certifications
            : []
        );
      } else {
        const msg = cRes.reason instanceof Error ? cRes.reason.message : String(cRes.reason);
        errors.push(`Certifications: ${msg}`);
      }
      if (mRes.status === "fulfilled") {
        setManifestData(mRes.value ?? null);
      } else {
        const msg = mRes.reason instanceof Error ? mRes.reason.message : String(mRes.reason);
        errors.push(`Manifest: ${msg}`);
      }
      if (errors.length > 0) setErrorMsg(errors.join(" | "));
    } catch (err) {
      if (detailVerRef.current !== dv || tenantRef.current !== targetTenant) return;
      setErrorMsg(err instanceof Error ? err.message : String(err));
    }
  };

  const handleCreateProduct = async () => {
    const targetTenant = tenant;
    const dpId = newDpId.trim();
    if (!dpId) {
      setErrorMsg("Product ID is required.");
      return;
    }
    const ver = tabVerRef.current;
    setTenantMutating(targetTenant, true);
    setErrorMsg(null);
    try {
      const created = await apiPost<DataProduct>(
        "/fabric/v1/data-products",
        {
          id: dpId,
          title: newDpTitle.trim() || dpId,
          owner_org: newDpOwner.trim() || targetTenant || "local",
          classification: newDpClass,
        },
        { skipAuthRedirect: true, headers: tenantHeaders(targetTenant) }
      );
      onNotify(
        "success",
        `Created data product ${created.id} (tenant ${targetTenant || "local"})`
      );
      if (tenantRef.current !== targetTenant || tabVerRef.current !== ver) return;
      setNewDpId("");
      setNewDpTitle("");
      setShowCreateProduct(false);
      await loadCurrentTab("products", targetTenant);
      if (tenantRef.current === targetTenant) {
        void openProduct(created, targetTenant);
      }
    } catch (err) {
      if (tenantRef.current === targetTenant) {
        setErrorMsg(err instanceof Error ? err.message : String(err));
      }
    } finally {
      setTenantMutating(targetTenant, false);
    }
  };

  const handleCreateVersion = async () => {
    if (!selectedProduct) return;
    const targetTenant = tenant;
    const targetProduct = selectedProduct;
    const dv = detailVerRef.current;
    const inputs = newVersionInputs
      .split(",")
      .map((s) => s.trim())
      .filter(Boolean);
    if (inputs.length === 0) {
      setErrorMsg("Enter at least one input dataset version (e.g. dataset-name@v1).");
      return;
    }
    setTenantMutating(targetTenant, true);
    setErrorMsg(null);
    try {
      await apiPost(
        `/fabric/v1/data-products/${encodeURIComponent(targetProduct.id)}/versions`,
        { input_dataset_versions: inputs },
        { skipAuthRedirect: true, headers: tenantHeaders(targetTenant) }
      );
      onNotify(
        "success",
        `Created new version for ${targetProduct.id} (tenant ${targetTenant || "local"})`
      );
      if (tenantRef.current !== targetTenant || detailVerRef.current !== dv) return;
      setNewVersionInputs("");
      await openProduct(targetProduct, targetTenant);
    } catch (err) {
      if (tenantRef.current === targetTenant) {
        setErrorMsg(err instanceof Error ? err.message : String(err));
      }
    } finally {
      setTenantMutating(targetTenant, false);
    }
  };

  const handleIssueCert = async () => {
    if (!selectedProduct || !selectedVersion) return;
    const targetTenant = tenant;
    const targetProductId = selectedProduct.id;
    const targetVersion = selectedVersion;
    const dv = detailVerRef.current;
    const certifiers = certifiersInput
      .split(",")
      .map((s) => s.trim())
      .filter(Boolean);
    if (certifiers.length === 0) {
      setErrorMsg("Enter at least one certifier.");
      return;
    }
    const rawHrs = Number(certExpiryHours);
    if (!Number.isFinite(rawHrs) || rawHrs < 1 || rawHrs > 87600) {
      setErrorMsg("Certification expiry must be between 1 and 87600 hours.");
      return;
    }
    const expiresAt = new Date(Date.now() + rawHrs * 3600_000).toISOString();
    setTenantMutating(targetTenant, true);
    setErrorMsg(null);
    try {
      await apiPost(
        `/fabric/v1/data-products/${encodeURIComponent(targetProductId)}/versions/${targetVersion}/certifications`,
        { certifiers, expires_at: expiresAt },
        { skipAuthRedirect: true, headers: tenantHeaders(targetTenant) }
      );
      onNotify(
        "success",
        `Issued certification for ${targetProductId}@v${targetVersion} (tenant ${targetTenant || "local"})`
      );
      if (tenantRef.current !== targetTenant || detailVerRef.current !== dv) return;
      await loadVersionDetails(targetProductId, targetVersion, targetTenant);
    } catch (err) {
      if (tenantRef.current === targetTenant) {
        setErrorMsg(err instanceof Error ? err.message : String(err));
      }
    } finally {
      setTenantMutating(targetTenant, false);
    }
  };

  const handleRevokeCert = async (certId: string) => {
    if (!selectedProduct || !selectedVersion) return;
    const targetTenant = tenant;
    const targetProductId = selectedProduct.id;
    const targetVersion = selectedVersion;
    const dv = detailVerRef.current;
    setTenantMutating(targetTenant, true);
    setErrorMsg(null);
    try {
      await apiPost(
        `/fabric/v1/certifications/${encodeURIComponent(certId)}/revoke`,
        {},
        { skipAuthRedirect: true, headers: tenantHeaders(targetTenant) }
      );
      onNotify(
        "info",
        `Revoked certification ${certId} (tenant ${targetTenant || "local"})`
      );
      if (tenantRef.current !== targetTenant || detailVerRef.current !== dv) return;
      await loadVersionDetails(targetProductId, targetVersion, targetTenant);
    } catch (err) {
      if (tenantRef.current === targetTenant) {
        setErrorMsg(err instanceof Error ? err.message : String(err));
      }
    } finally {
      setTenantMutating(targetTenant, false);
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
    const parsedLimit = Number(qLimit);
    const limit =
      qLimit.trim() !== "" && Number.isFinite(parsedLimit) && parsedLimit >= 1
        ? Math.floor(parsedLimit)
        : 50;
    const payload: Record<string, unknown> = {
      entity: qEntity.trim(),
      return: fields,
      datasets: qDatasets,
      limit,
    };
    if (qProductId.trim()) {
      payload.product_id = qProductId.trim();
      const pv = Number(qProductVersion);
      if (pv > 0) payload.product_version = pv;
    }
    return payload;
  };

  const runGovernedQuery = async () => {
    const parsed = buildQueryPayload();
    if (!parsed) return;
    const ver = ++queryVerRef.current;
    const targetTenant = tenant;
    setQueryError(null);
    setQueryResult(null);
    setQueryRunning(true);
    try {
      const data = await apiPost("/fabric/v1/query", parsed, {
        skipAuthRedirect: true,
        headers: tenantHeaders(targetTenant),
      });
      if (queryVerRef.current !== ver || tenantRef.current !== targetTenant) return;
      setQueryResult(JSON.stringify(data, null, 2));
      onNotify("success", "Governed query completed");
    } catch (err) {
      if (queryVerRef.current !== ver || tenantRef.current !== targetTenant) return;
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
      if (queryVerRef.current === ver) {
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
      invalidateQuery();
      setDatasetInput(name);
      setQProductId("");
      setQProductVersion("");
      setQueryText(
        JSON.stringify(
          { entity: qEntity, return: qReturn.split(",").map((field) => field.trim()).filter(Boolean), datasets: [name], limit: 50 },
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
    { id: "plugins", label: "Plugins & Findings", icon: Cpu },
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
                          className={cn(
                            "transition-colors",
                            active
                              ? "bg-[var(--accent)]/15"
                              : "hover:bg-[var(--surface-elevated)]/60"
                          )}
                        >
                          <td className="px-3 py-2 font-mono">
                            {name ? (
                              <button type="button" className="text-[var(--accent)] hover:underline cursor-pointer"
                                aria-pressed={Boolean(active)} onClick={() => setSelectedDataset(c)}>
                                {name}
                              </button>
                            ) : "—"}
                          </td>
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
                placeholder="id (e.g. dp.public-data)"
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
                        placeholder="dataset-name@v1, ..."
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
                            const expired =
                              !revoked &&
                              (c.active === false ||
                                (Boolean(c.expires_at) &&
                                  Date.parse(c.expires_at as string) <=
                                    Date.now()));
                            const badgeLabel = revoked
                              ? "REVOKED"
                              : expired
                              ? "EXPIRED"
                              : "ACTIVE";
                            const badgeClass = revoked
                              ? "bg-red-500/15 text-red-300"
                              : expired
                              ? "bg-amber-500/15 text-amber-300"
                              : "bg-emerald-500/15 text-emerald-300";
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
                                      badgeClass
                                    )}
                                  >
                                    {badgeLabel}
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
                        Manifest Content Digest (server-reported)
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
                  revocation, and inspect its manifest digest.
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
                onClick={() => {
                  invalidateQuery();
                  setQueryMode("form");
                }}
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
                onClick={() => {
                  invalidateQuery();
                  setQueryMode("json");
                }}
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
                    invalidateQuery();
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
                  onChange={(e) => {
                    invalidateQuery();
                    setQReturn(e.target.value);
                  }}
                  className="w-full rounded-md border border-[var(--border)] bg-[var(--bg)] px-2.5 py-1.5 font-mono"
                />
              </label>
              <label className="space-y-1 sm:col-span-2">
                <span className="text-[var(--muted)]">
                  Datasets (comma-separated or pick from catalog)
                </span>
                <input
                  type="text"
                  value={datasetInput}
                  onChange={(e) => {
                    invalidateQuery();
                    setDatasetInput(e.target.value);
                  }}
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
                          aria-pressed={picked}
                          onClick={() => {
                            invalidateQuery();
                            const next = picked ? qDatasets.filter((dataset) => dataset !== n) : [...qDatasets, n];
                            setDatasetInput(next.join(", "));
                          }}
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
                  onChange={(e) => {
                    invalidateQuery();
                    setQLimit(e.target.value);
                  }}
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
                    onChange={(e) => {
                      invalidateQuery();
                      setQProductId(e.target.value);
                    }}
                    placeholder="dp.public-data"
                    className="w-full rounded-md border border-[var(--border)] bg-[var(--bg)] px-2.5 py-1.5 font-mono"
                  />
                </label>
                <label className="space-y-1">
                  <span className="text-[var(--muted)]">Product version</span>
                  <input
                    type="number"
                    min={1}
                    value={qProductVersion}
                    onChange={(e) => {
                      invalidateQuery();
                      setQProductVersion(e.target.value);
                    }}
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
                invalidateQuery();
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
      {tab === "plugins" && !unavailableMsg && (
        <div className="space-y-4">
          {/* One-Click Allow-Listed Plugin Launcher */}
          <form
            onSubmit={(e) => {
              e.preventDefault();
              void runPlugin();
            }}
            className="rounded-xl border border-[var(--accent)]/30 bg-[var(--surface)] p-4 space-y-3"
          >
            <div className="flex flex-wrap items-center justify-between gap-2">
              <div>
                <h3 className="text-sm font-semibold text-[var(--text-strong)]">
                  Run Plugin on Knowledge Base
                </h3>
                <p className="text-xs text-[var(--muted)]">
                  Runs a server-allow-listed plugin out-of-process with scrubbed
                  env, timeout, and 1 MiB output cap. Findings are always{" "}
                  <code className="font-mono">PROPOSED</code> only.
                </p>
              </div>
              <button
                type="submit"
                disabled={pluginRunning}
                className="inline-flex items-center gap-1.5 rounded-md bg-[var(--accent)] px-3.5 py-1.5 text-xs font-semibold text-[var(--on-accent)] hover:bg-[var(--accent-hover)] disabled:opacity-50 cursor-pointer"
              >
                <Play className="h-3.5 w-3.5" />
                {pluginRunning ? "Running..." : "Run Plugin"}
              </button>
            </div>
            <div className="grid grid-cols-1 gap-3 sm:grid-cols-4">
              <label className="space-y-1 text-xs">
                <span className="font-medium text-[var(--text)]">Plugin</span>
                <select
                  aria-label="Select plugin"
                  value={selectedPluginId}
                  onChange={(e) => {
                    const next = e.target.value;
                    setSelectedPluginId(next);
                    const spec = availablePlugins.find((p) => p.id === next);
                    if (spec?.default_field) {
                      setPluginField(spec.default_field);
                    } else if (next === "pii-dpdp-triage") {
                      setPluginField("");
                    } else {
                      setPluginField("total");
                    }
                  }}
                  className="block w-full rounded-md border border-[var(--border)] bg-[var(--bg)] px-2.5 py-1.5 text-xs text-[var(--text-strong)]"
                >
                  {(availablePlugins.length > 0
                    ? availablePlugins
                    : [
                        {
                          id: "anomaly-isolation-forest",
                          name: "Fraud & Anomaly Detection",
                          version: "0.1.0",
                          description: "",
                          mode: "numeric",
                          default_field: "total",
                        },
                        {
                          id: "pii-dpdp-triage",
                          name: "PII / DPDP Risk Triage",
                          version: "0.1.0",
                          description: "",
                          mode: "text",
                          default_field: "",
                        },
                      ]
                  ).map((p) => (
                    <option key={p.id} value={p.id}>
                      {p.name} ({p.version})
                    </option>
                  ))}
                </select>
              </label>
              <label className="space-y-1 text-xs">
                <span className="font-medium text-[var(--text)]">
                  Dataset / Class
                </span>
                <input
                  type="text"
                  list="aikoql-plugin-classes"
                  value={pluginTypeName}
                  onChange={(e) => setPluginTypeName(e.target.value)}
                  placeholder="Invoice"
                  className="block w-full rounded-md border border-[var(--border)] bg-[var(--bg)] px-2.5 py-1.5 font-mono text-xs text-[var(--text-strong)]"
                />
                <datalist id="aikoql-plugin-classes">
                  {pluginClasses.map((name) => (
                    <option key={name} value={name} />
                  ))}
                </datalist>
              </label>
              <label className="space-y-1 text-xs">
                <span className="font-medium text-[var(--text)]">
                  Field{" "}
                  <span className="font-normal text-[var(--muted)]">
                    (blank = all for PII)
                  </span>
                </span>
                <input
                  type="text"
                  value={pluginField}
                  onChange={(e) => setPluginField(e.target.value)}
                  placeholder={
                    selectedPluginId === "pii-dpdp-triage"
                      ? "all text fields"
                      : "total"
                  }
                  className="block w-full rounded-md border border-[var(--border)] bg-[var(--bg)] px-2.5 py-1.5 font-mono text-xs text-[var(--text-strong)]"
                />
              </label>
              <label className="space-y-1 text-xs">
                <span className="font-medium text-[var(--text)]">
                  Row Limit (max 100)
                </span>
                <input
                  type="number"
                  min={1}
                  max={100}
                  value={pluginLimit}
                  onChange={(e) => setPluginLimit(e.target.value)}
                  className="block w-full rounded-md border border-[var(--border)] bg-[var(--bg)] px-2.5 py-1.5 font-mono text-xs text-[var(--text-strong)]"
                />
              </label>
            </div>
            <div className="flex flex-wrap items-center justify-between gap-2 border-t border-[var(--border)]/70 pt-2.5 text-xs">
              <label className="inline-flex items-center gap-2 text-[var(--text)] cursor-pointer select-none">
                <input
                  type="checkbox"
                  checked={persistToCandidate}
                  onChange={(e) => setPersistToCandidate(e.target.checked)}
                  className="rounded border-[var(--border)] accent-[var(--accent)]"
                />
                <span>
                  Persist results to Candidate Gate{" "}
                  <span className="text-[var(--muted)]">
                    (records run, checks &amp; <code className="font-mono">PROPOSED</code> findings server-side)
                  </span>
                </span>
              </label>
              {persistToCandidate && (
                <span className="font-mono text-[11px] text-[var(--muted)]">
                  Target:{" "}
                  {pluginCandidateId.trim() ? (
                    <span className="text-[var(--text-strong)]">
                      {pluginCandidateId.trim()}
                    </span>
                  ) : (
                    <span className="text-amber-500">set candidate_id below</span>
                  )}
                </span>
              )}
            </div>
            {pluginRunSummary && (
              <div className="flex flex-wrap items-center gap-2 rounded-lg border border-emerald-500/30 bg-emerald-500/10 px-3 py-2 text-xs text-emerald-800 dark:text-emerald-300">
                <CheckCircle2 className="h-4 w-4 shrink-0" />
                <span>{pluginRunSummary}</span>
                {pluginRunPersisted && (
                  <span className="ml-auto inline-flex items-center gap-1 rounded-full border border-emerald-500/40 bg-emerald-500/15 px-2 py-0.5 font-mono text-[10px]">
                    Gate persisted · {pluginRunPersisted.checks} check(s) ·{" "}
                    {pluginRunPersisted.findings} finding(s) ·{" "}
                    {pluginRunPersisted.runId.slice(0, 18)}
                  </span>
                )}
              </div>
            )}
          </form>

          <div className="grid grid-cols-2 gap-3 sm:grid-cols-4">
            <div className="rounded-xl border border-[var(--border)] bg-[var(--surface)] p-3">
              <div className="text-[10px] font-semibold uppercase tracking-wider text-[var(--muted)]">
                Check Results
              </div>
              <div className="mt-1 text-xl font-semibold text-[var(--text-strong)]">
                {checkResults.length}
              </div>
            </div>
            <div className="rounded-xl border border-[var(--border)] bg-[var(--surface)] p-3">
              <div className="text-[10px] font-semibold uppercase tracking-wider text-[var(--muted)]">
                Findings
              </div>
              <div className="mt-1 text-xl font-semibold text-[var(--text-strong)]">
                {findings.length}
              </div>
            </div>
            <div className="rounded-xl border border-[var(--border)] bg-[var(--surface)] p-3">
              <div className="text-[10px] font-semibold uppercase tracking-wider text-[var(--muted)]">
                High / Critical
              </div>
              <div className="mt-1 text-xl font-semibold text-amber-400">
                {
                  findings.filter(
                    (f) => f.severity === "HIGH" || f.severity === "CRITICAL"
                  ).length
                }
              </div>
            </div>
            <div className="rounded-xl border border-[var(--border)] bg-[var(--surface)] p-3">
              <div className="text-[10px] font-semibold uppercase tracking-wider text-[var(--muted)]">
                Plugins Seen
              </div>
              <div className="mt-1 text-xl font-semibold text-[var(--text-strong)]">
                {
                  new Set(
                    [...checkResults, ...findings]
                      .map((x) =>
                        x.plugin_id
                          ? `${x.plugin_id}@${x.plugin_version ?? "?"}`
                          : ""
                      )
                      .filter(Boolean)
                  ).size
                }
              </div>
            </div>
          </div>

          <form
            onSubmit={(e) => {
              e.preventDefault();
              void loadCurrentTab("plugins", tenant);
            }}
            className="flex flex-wrap items-center gap-2 rounded-xl border border-[var(--border)] bg-[var(--surface)] p-3 text-xs"
          >
            <input
              type="text"
              value={pluginCandidateId}
              onChange={(e) => setPluginCandidateId(e.target.value)}
              placeholder="Enter Fabric candidate_id (e.g. cand-123)..."
              className="flex-1 min-w-[220px] rounded-md border border-[var(--border)] bg-[var(--bg)] px-2.5 py-1.5 font-mono text-xs text-[var(--text-strong)] placeholder:text-[var(--muted)] focus:border-[var(--accent)] focus:outline-none"
            />
            <button
              type="submit"
              disabled={loading || !pluginCandidateId.trim()}
              className="rounded-md bg-[var(--accent)] px-3 py-1.5 text-xs font-semibold text-[var(--on-accent)] hover:bg-[var(--accent-hover)] disabled:opacity-50 cursor-pointer"
            >
              {loading ? "Loading..." : "Load Evidence"}
            </button>
          </form>

          <div className="rounded-xl border border-[var(--border)] bg-[var(--surface)] p-3 text-xs text-[var(--muted)]">
            Read-only view of HMAC-verified evidence ingested from out-of-process
            plugins hosted by Fabric (
            <code className="font-mono">POST /fabric/v1/plugins/run</code>).
            Browser write routes remain disabled so plugins cannot self-approve
            findings.
          </div>

          <div className="overflow-hidden rounded-xl border border-[var(--border)] bg-[var(--surface)]">
            <div className="border-b border-[var(--border)] bg-[var(--surface-elevated)] px-3.5 py-2 text-xs font-semibold text-[var(--text-strong)]">
              Check Results ({checkResults.length})
            </div>
            <div className="overflow-x-auto">
              <table className="w-full text-left text-xs">
                <thead className="border-b border-[var(--border)] text-[10px] uppercase tracking-wider text-[var(--muted)]">
                  <tr>
                    <th className="px-3 py-2">Plugin</th>
                    <th className="px-3 py-2">Check</th>
                    <th className="px-3 py-2">Resource</th>
                    <th className="px-3 py-2">Status</th>
                    <th className="px-3 py-2">Artifact Digest</th>
                  </tr>
                </thead>
                <tbody className="divide-y divide-[var(--border)]">
                  {checkResults.length === 0 ? (
                    <tr>
                      <td
                        colSpan={5}
                        className="px-3 py-6 text-center text-[var(--muted)]"
                      >
                        No plugin check results ingested yet. Use the{" "}
                        <strong className="text-[var(--text)]">Run Plugin</strong>{" "}
                        action above or run Fabric&apos;s{" "}
                        <code className="font-mono">
                          python3 plugins/runner.py --submit-fabric
                        </code>{" "}
                        to submit anomaly or PII triage evidence.
                      </td>
                    </tr>
                  ) : (
                    checkResults.map((cr, idx) => (
                      <tr
                        key={cr.id ?? idx}
                        className="hover:bg-[var(--surface-elevated)]/60"
                      >
                        <td className="px-3 py-2 font-mono text-[var(--text-strong)]">
                          {cr.plugin_id ?? "—"}@{cr.plugin_version ?? "?"}
                        </td>
                        <td className="px-3 py-2 font-mono">{cr.check_id ?? "—"}</td>
                        <td className="px-3 py-2 font-mono">{cr.resource_id ?? "—"}</td>
                        <td className="px-3 py-2">
                          <span
                            className={cn(
                              "inline-flex rounded px-1.5 py-0.5 text-[10px] font-semibold",
                              cr.status === "PASS"
                                ? "bg-emerald-500/15 text-emerald-300"
                                : cr.status === "FAIL"
                                ? "bg-red-500/15 text-red-300"
                                : "bg-amber-500/15 text-amber-300"
                            )}
                          >
                            {cr.status ?? "UNKNOWN"}
                          </span>
                        </td>
                        <td className="px-3 py-2 font-mono text-[10px] text-[var(--muted)]">
                          {cr.artifact_digest
                            ? `${cr.artifact_digest.slice(0, 20)}…`
                            : "—"}
                        </td>
                      </tr>
                    ))
                  )}
                </tbody>
              </table>
            </div>
          </div>

          <div className="overflow-hidden rounded-xl border border-[var(--border)] bg-[var(--surface)]">
            <div className="border-b border-[var(--border)] bg-[var(--surface-elevated)] px-3.5 py-2 text-xs font-semibold text-[var(--text-strong)]">
              Findings ({findings.length})
            </div>
            <div className="overflow-x-auto">
              <table className="w-full text-left text-xs">
                <thead className="border-b border-[var(--border)] text-[10px] uppercase tracking-wider text-[var(--muted)]">
                  <tr>
                    <th className="px-3 py-2">Severity</th>
                    <th className="px-3 py-2">Score</th>
                    <th className="px-3 py-2">Field</th>
                    <th className="px-3 py-2">Plugin</th>
                    <th className="px-3 py-2">Status</th>
                    <th className="px-3 py-2">Evidence</th>
                  </tr>
                </thead>
                <tbody className="divide-y divide-[var(--border)]">
                  {findings.length === 0 ? (
                    <tr>
                      <td
                        colSpan={6}
                        className="px-3 py-6 text-center text-[var(--muted)]"
                      >
                        No findings recorded.
                      </td>
                    </tr>
                  ) : (
                    findings.map((f, idx) => (
                      <tr
                        key={f.id ?? idx}
                        className="hover:bg-[var(--surface-elevated)]/60"
                      >
                        <td className="px-3 py-2">
                          <span
                            className={cn(
                              "inline-flex rounded px-1.5 py-0.5 text-[10px] font-semibold",
                              f.severity === "CRITICAL" || f.severity === "HIGH"
                                ? "bg-red-500/15 text-red-300"
                                : f.severity === "MEDIUM"
                                ? "bg-amber-500/15 text-amber-300"
                                : "bg-sky-500/15 text-sky-300"
                            )}
                          >
                            {f.severity ?? "LOW"}
                          </span>
                        </td>
                        <td className="px-3 py-2 font-mono">
                          {typeof f.score === "number" ? f.score.toFixed(3) : "—"}
                        </td>
                        <td className="px-3 py-2 font-mono">{f.field ?? "—"}</td>
                        <td className="px-3 py-2 font-mono">
                          {f.plugin_id ?? "—"}@{f.plugin_version ?? "?"}
                        </td>
                        <td className="px-3 py-2">
                          <span className="inline-flex rounded bg-[var(--surface-elevated)] px-1.5 py-0.5 text-[10px] font-medium text-[var(--text)]">
                            {f.status ?? "PROPOSED"}
                          </span>
                        </td>
                        <td className="px-3 py-2 font-mono text-[10px] text-[var(--muted)] max-w-xs truncate">
                          {f.evidence ? JSON.stringify(f.evidence) : "—"}
                        </td>
                      </tr>
                    ))
                  )}
                </tbody>
              </table>
            </div>
          </div>
        </div>
      )}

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
