import { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from "react";
import {
  TerminalSquare,
  Network,
  FolderTree,
  FileText,
  SearchCode,
  Shapes,
  Plug,
  Layers,
  Sparkles,
  Activity,
  ShieldCheck,
  Command,
  Building2,
  SunMoon,
  LogOut,
  Menu,
  X,
  Database,
  BookOpen,
  Briefcase,
  ChartNoAxesCombined,
  Clock3,
  GitCommit,
  Bug,
  Timer,
} from "lucide-react";
import { apiGet, apiPost, invalidateApiSession, setBearerToken, setUnauthorizedHandler } from "@/lib/api";
import { cn, storageGet, storageRemove, storageSet } from "@/lib/utils";
import { migrateClassicWorkspace, queryWorkspaceKey } from "@/lib/queryWorkspace";
import type { PanelId, SessionInfo, TenantOption, ThemeMode, ToastItem } from "@/types";
import { SchemaSidebar } from "@/components/SchemaSidebar";
import { LoginView } from "@/components/LoginView";
import { CommandPalette } from "@/components/CommandPalette";
import { Toasts } from "@/components/Toasts";
import { QueryPanel } from "@/panels/QueryPanel";
import { SourcesPanel } from "@/panels/SourcesPanel";
import { OntologyPanel } from "@/panels/OntologyPanel";
import { ExplorerPanel } from "@/panels/ExplorerPanel";
import { DocumentsPanel } from "@/panels/DocumentsPanel";
import { InspectorPanel } from "@/panels/InspectorPanel";
import { AskPanel } from "@/panels/AskPanel";
import { HealthPanel } from "@/panels/HealthPanel";
import { AdminPanel } from "@/panels/AdminPanel";
import { GraphPreviewPanel } from "@/panels/GraphPreviewPanel";
import { FabricPanel } from "@/panels/FabricPanel";
import { QueryGuidePanel } from "@/panels/QueryGuidePanel";
import { MemoryPanel } from "@/panels/MemoryPanel";
import { WorkbenchTools } from "@/panels/WorkbenchTools";
import { SolutionsPanel } from "@/panels/SolutionsPanel";

const THEME_KEY = "aikoql.studio.theme";
const TENANT_KEY = "aikoql.studio-next.tenant";

const NAV_ITEMS: {
  id: PanelId;
  label: string;
  group: "Explore & Query" | "Build & Govern" | "Operate";
  description: string;
  icon: typeof TerminalSquare;
}[] = [
  {
    id: "query",
    label: "Query Workbench",
    group: "Explore & Query",
    description: "Run AIKOQL, explain plans, history & exports",
    icon: TerminalSquare,
  },
  {
    id: "memory",
    label: "Agent Memory",
    group: "Explore & Query",
    description: "Working, episodic, semantic, procedural memory & conflicts",
    icon: Sparkles,
  },
  {
    id: "solutions",
    label: "Solutions",
    group: "Explore & Query",
    description: "Compliance, ADRs, legal redlines, codebase guard & research",
    icon: Briefcase,
  },
  {
    id: "guide",
    label: "Query Guide",
    group: "Explore & Query",
    description: "Syntax reference, examples & optimization tips",
    icon: BookOpen,
  },
  {
    id: "ask",
    label: "Ask",
    group: "Explore & Query",
    description: "Grounded natural-language Q&A",
    icon: Sparkles,
  },
  {
    id: "graph",
    label: "Knowledge Graph",
    group: "Explore & Query",
    description: "Graph nodes, edges and schema overlay",
    icon: Network,
  },
  {
    id: "explorer",
    label: "Data Explorer",
    group: "Explore & Query",
    description: "Browse stored types and instances",
    icon: FolderTree,
  },
  {
    id: "documents",
    label: "Documents",
    group: "Explore & Query",
    description: "Ingested documents, status, compile & commit",
    icon: FileText,
  },
  {
    id: "inspector",
    label: "Inspector",
    group: "Explore & Query",
    description: "KOID details, provenance trace & proofs",
    icon: SearchCode,
  },
  {
    id: "ontology",
    label: "Ontology Studio",
    group: "Build & Govern",
    description: "Classes, relationships, validate & export",
    icon: Shapes,
  },
  {
    id: "sources",
    label: "Sources & Connectors",
    group: "Build & Govern",
    description: "Configured sources & P2 connector catalog",
    icon: Plug,
  },
  {
    id: "fabric",
    label: "Data Fabric",
    group: "Build & Govern",
    description: "Federated fabric overview",
    icon: Layers,
  },
  {
    id: "admin",
    label: "Users & Audit",
    group: "Operate",
    description: "RBAC users, tenant scopes, license & audit logs",
    icon: ShieldCheck,
  },
  { id: "schema", label: "Schema", group: "Build & Govern", description: "Browse classes, property types and relationships", icon: Shapes },
  { id: "timeline", label: "Timeline", group: "Explore & Query", description: "Object version history", icon: Clock3 },
  { id: "provenance", label: "Provenance", group: "Explore & Query", description: "Follow object provenance", icon: GitCommit },
  { id: "debugger", label: "Program Debugger", group: "Operate", description: "Inspect and run stored programs", icon: Bug },
  { id: "benchmarks", label: "Benchmark Center", group: "Operate", description: "Deploy and run read query benchmarks", icon: Timer },
  { id: "profiler", label: "Query Profiler", group: "Operate", description: "Measure queries and explain objects", icon: ChartNoAxesCombined },
  { id: "providers", label: "Provider Manager", group: "Build & Govern", description: "List and deploy connector plugins", icon: Plug },
  {
    id: "health",
    label: "Health & Ops",
    group: "Operate",
    description: "Probes, metrics, backups & compliance",
    icon: Activity,
  },
];

const NAV_GROUPS: Array<"Explore & Query" | "Build & Govern" | "Operate"> = [
  "Explore & Query",
  "Build & Govern",
  "Operate",
];

function parseHashPanel(hash: string): PanelId {
  const [raw] = hash.replace(/^#\/?/, "").split(/[/?]/);
  switch (raw) {
    case "fabric-query": return "fabric";
    case "chat": return "ask";
    default: return NAV_ITEMS.find((item) => item.id === raw)?.id ?? "query";
  }
}

function applyThemeToDom(mode: ThemeMode) {
  const root = document.documentElement;
  if (mode === "auto") {
    delete root.dataset.theme;
    storageRemove(THEME_KEY);
  } else {
    root.dataset.theme = mode;
    storageSet(THEME_KEY, mode);
  }
}

export function App() {
  const [authState, setAuthState] = useState<"checking" | "anon" | "authed">(
    "checking"
  );
  const [session, setSession] = useState<SessionInfo | null>(null);
  const [loginError, setLoginError] = useState<string | undefined>();
  const [hash, setHash] = useState(() => window.location.hash);
  const activePanel = parseHashPanel(hash);
  const [inspectKoid, setInspectKoid] = useState("");
  const [tenant, setTenant] = useState(() => {
    try {
      const fromUrl = new URLSearchParams(window.location.search).get("tenant");
      if (fromUrl && fromUrl.trim()) return fromUrl.trim();
    } catch {
      // ignore
    }
    return storageGet<string>(TENANT_KEY, "");
  });
  const [tenantOptions, setTenantOptions] = useState<TenantOption[]>([]);
  const [theme, setTheme] = useState<ThemeMode>(() => {
    const saved = storageGet<string | null>(THEME_KEY, null);
    if (saved === "light" || saved === "dark") return saved;
    // Also check legacy plain string format
    try {
      const raw = window.localStorage.getItem(THEME_KEY);
      if (raw === "light" || raw === "dark") return raw;
    } catch {
      // ignore
    }
    return "auto";
  });
  const [paletteOpen, setPaletteOpen] = useState(false);
  const [mobileNavOpen, setMobileNavOpen] = useState(false);
  const [toasts, setToasts] = useState<ToastItem[]>([]);

  const workspace = session ? queryWorkspaceKey(session.username, tenant, session.project_org) : "";
  const scopeRef = useRef<object | null>(null);
  const bootstrapRequest = useRef(0);
  const [scopeGeneration, setScopeGeneration] = useState(0);
  const current = useMemo(() => ({}), [workspace, scopeGeneration]);
  useLayoutEffect(() => {
    scopeRef.current = current;
    setToasts([]);
    return () => { scopeRef.current = null; };
  }, [current]);

  const notify = useCallback(
    (kind: "info" | "success" | "error", message: string) => {
      if (scopeRef.current !== current) return;
      const id = `${Date.now()}-${Math.random().toString(36).slice(2, 6)}`;
      setToasts((prev) => [...prev.slice(-3), { id, kind, message }]);
      window.setTimeout(
        () => setToasts((prev) => prev.filter((t) => t.id !== id)),
        kind === "error" ? 7000 : 3500
      );
    },
    [current]
  );

  useEffect(() => {
    if (session && activePanel === "admin" && !session.roles?.includes("admin")) {
      setHash("#/query");
      window.history.replaceState(null, "", "#/query");
    }
  }, [activePanel, session]);

  const navigate = useCallback((panel: PanelId) => {
    const route = panel === "fabric" ? "#/fabric/overview" : `#/${panel}`;
    setHash(route);
    setMobileNavOpen(false);
    if (window.location.hash !== route) window.location.hash = route;
  }, []);

  const handleInspectKoid = useCallback(
    (koid: string) => {
      if (scopeRef.current !== current) return;
      setInspectKoid(koid);
      navigate("inspector");
    },
    [current, navigate]
  );

  const openQuery = (query: string) => {
    if (scopeRef.current !== current) return;
    storageSet(`${workspace}.draft`, query);
    navigate("query");
  };

  const selectTenant = (selected: string) => {
    if (selected === tenant) return;
    invalidateApiSession();
    setInspectKoid("");
    setTenant(selected);
    if (activePanel === "graph") navigate("graph");
  };

  const clearSession = useCallback(() => {
    bootstrapRequest.current++;
    invalidateApiSession();
    setBearerToken(null);
    setSession(null);
    setScopeGeneration((generation) => generation + 1);
    setInspectKoid("");
    setPaletteOpen(false);
    setMobileNavOpen(false);
    try {
      window.sessionStorage.removeItem("aikoql.studio-next.bearer");
    } catch {
      // Storage can be disabled.
    }
  }, []);

  const handleSetTheme = useCallback((mode: ThemeMode) => {
    setTheme(mode);
    applyThemeToDom(mode);
  }, []);

  const cycleTheme = useCallback(() => {
    const order: ThemeMode[] = ["auto", "light", "dark"];
    handleSetTheme(order[(order.indexOf(theme) + 1) % order.length]);
  }, [handleSetTheme, theme]);

  useEffect(() => {
    applyThemeToDom(theme);
  }, [theme]);

  useEffect(() => {
    storageSet(TENANT_KEY, tenant);
  }, [tenant]);

  useEffect(() => {
    const onHash = () => setHash(window.location.hash);
    window.addEventListener("hashchange", onHash);
    return () => window.removeEventListener("hashchange", onHash);
  }, []);

  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if ((e.ctrlKey || e.metaKey) && e.key.toLowerCase() === "k") {
        e.preventDefault();
        setPaletteOpen((open) => !open);
      }
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, []);

  const bootstrap = useCallback(async () => {
    const request = ++bootstrapRequest.current;
    try {
      const hash = window.location.hash || "";
      if (hash.includes("token=")) {
        const params = new URLSearchParams(hash.replace(/^#/, ""));
        const tok = params.get("token");
        if (tok) {
          setBearerToken(tok);
          try {
            window.sessionStorage.setItem("aikoql.studio-next.bearer", tok);
          } catch {
            // ignore
          }
          try {
            window.history.replaceState(null, "", window.location.pathname + window.location.search + "#/query");
            setHash("#/query");
          } catch {
            // ignore
          }
        }
      } else if (window.location.hash === "#cloud") {
        setBearerToken(null);
        window.sessionStorage.removeItem("aikoql.studio-next.bearer");
        window.history.replaceState(null, "", window.location.pathname);
      } else {
        try {
          const saved = window.sessionStorage.getItem("aikoql.studio-next.bearer");
          if (saved) setBearerToken(saved);
        } catch {
          // ignore
        }
      }
      const me = await apiGet<SessionInfo>("/api/session", {
        skipAuthRedirect: true,
      });
      if (request !== bootstrapRequest.current) return;
      const tenancy = await apiGet<{
        data?: { tenants: string[]; requires_tenant?: boolean };
      }>("/api/v1/tenants", { skipAuthRedirect: true });
      if (request !== bootstrapRequest.current) return;
      const projectOrg = me.project_org;
      const options: TenantOption[] = (tenancy?.data?.tenants ?? []).map((name) => ({
        value: name,
        label: name === projectOrg ? `${name} (named tenant)` : name,
      }));
      if (!tenancy?.data?.requires_tenant) {
        options.unshift({ value: "", label: projectOrg || "Default tenant" });
      }
      setTenantOptions(options);
      setTenant((saved) =>
        options.some(({ value }) => value === saved) ? saved : options[0]?.value ?? ""
      );
      if (!projectOrg && options.length === 1 && options[0].value === "") {
        migrateClassicWorkspace(queryWorkspaceKey(me.username, ""), me.username);
      }
      setSession(me);
      setAuthState("authed");
    } catch {
      if (request !== bootstrapRequest.current) return;
      clearSession();
      setAuthState("anon");
    }
  }, [clearSession]);

  useEffect(() => {
    setUnauthorizedHandler(() => {
      clearSession();
      setLoginError("Session expired — sign in again");
      setAuthState("anon");
    });
    bootstrap();
    return () => setUnauthorizedHandler(null);
  }, [bootstrap, clearSession]);

  const logout = useCallback(async () => {
    const request = apiPost("/api/logout", {}, { skipAuthRedirect: true });
    clearSession();
    setTenant("");
    storageRemove(TENANT_KEY);
    setLoginError(undefined);
    setAuthState("checking");
    try {
      await request;
    } catch {
      // The local session has already been cleared.
    } finally {
      setAuthState("anon");
    }
  }, [clearSession]);

  if (authState === "checking") {
    return (
      <div className="flex h-screen items-center justify-center bg-[var(--bg)] text-sm text-[var(--muted)]">
        Loading Aikoql Studio...
      </div>
    );
  }

  if (authState === "anon") {
    return (
      <LoginView
        initialError={loginError}
        onSuccess={() => {
          setLoginError(undefined);
          bootstrap();
        }}
      />
    );
  }

  return (
    <div className="flex h-screen overflow-hidden bg-[var(--bg)] text-[var(--text)]">
      {/* Mobile backdrop */}
      {mobileNavOpen && (
        <div
          className="fixed inset-0 z-30 bg-black/50 lg:hidden"
          onClick={() => setMobileNavOpen(false)}
        />
      )}

      {/* Sidebar */}
      <aside
        aria-label="Primary navigation"
        className={cn(
          "fixed inset-y-0 left-0 z-40 flex w-60 shrink-0 flex-col border-r border-[var(--border)] bg-[var(--surface)] transition-transform lg:static lg:translate-x-0",
          mobileNavOpen ? "translate-x-0" : "-translate-x-full"
        )}
      >
        <div className="flex h-14 items-center justify-between border-b border-[var(--border)] px-4">
          <div className="flex items-center gap-2.5">
            <div className="flex h-8 w-8 items-center justify-center rounded-lg bg-[var(--accent-soft)] text-[var(--accent)]">
              <Database className="h-4 w-4" />
            </div>
            <div className="leading-tight">
              <div className="text-sm font-semibold text-[var(--text-strong)]">
                Aikoql Studio
              </div>
              <div className="text-[10px] font-medium uppercase tracking-wider text-[var(--accent)]">
                Next Preview
              </div>
            </div>
          </div>
          <button
            type="button"
            aria-label="Close navigation"
            onClick={() => setMobileNavOpen(false)}
            className="text-[var(--muted)] lg:hidden cursor-pointer"
          >
            <X className="h-4 w-4" />
          </button>
        </div>

        <nav className="flex-1 overflow-y-auto px-2.5 py-3 space-y-5">
          {NAV_GROUPS.map((group) => (
            <div key={group}>
              <div className="mb-1.5 px-2.5 text-[10px] font-semibold uppercase tracking-wider text-[var(--muted)]">
                {group}
              </div>
              <div className="space-y-0.5">
                {NAV_ITEMS.filter((item) => item.group === group && (item.id !== "admin" || session?.roles?.includes("admin"))).map(
                  (item) => {
                    const Icon = item.icon;
                    const active = activePanel === item.id;
                    return (
                      <button
                        key={item.id}
                        type="button"
                        aria-current={active ? "page" : undefined}
                        onClick={() => navigate(item.id)}
                        className={cn(
                          "flex w-full items-center gap-2.5 rounded-lg px-2.5 py-2 text-left text-xs font-medium transition-colors cursor-pointer",
                          active
                            ? "bg-[var(--accent-soft)] text-[var(--accent)]"
                            : "text-[var(--text)] hover:bg-[var(--surface-elevated)] hover:text-[var(--text-strong)]"
                        )}
                      >
                        <Icon className="h-4 w-4 shrink-0" />
                        <span className="truncate">{item.label}</span>
                      </button>
                    );
                  }
                )}
              </div>
            </div>
          ))}
        </nav>

        <div className="border-t border-[var(--border)] p-3 space-y-2">
          <div className="flex items-center justify-between px-1 text-xs">
            <span className="truncate font-medium text-[var(--text-strong)]">
              {session?.username ?? "user"}
            </span>
            <button
              type="button"
              onClick={logout}
              title="Sign out"
              className="inline-flex items-center gap-1 text-[var(--muted)] hover:text-[var(--red)] cursor-pointer"
            >
              <LogOut className="h-3.5 w-3.5" /> Sign out
            </button>
          </div>
        </div>
      </aside>

      {/* Main area */}
      <div className="flex min-w-0 flex-1 flex-col">
        <header className="flex h-14 shrink-0 items-center justify-between gap-3 border-b border-[var(--border)] bg-[var(--surface)] px-4">
          <div className="flex items-center gap-2.5 min-w-0">
            <button
              type="button"
              aria-label="Open navigation"
              onClick={() => setMobileNavOpen(true)}
              className="rounded-md p-1.5 text-[var(--muted)] hover:bg-[var(--surface-elevated)] lg:hidden cursor-pointer"
            >
              <Menu className="h-4 w-4" />
            </button>
            <button
              type="button"
              onClick={() => setPaletteOpen(true)}
              className="inline-flex items-center gap-2 rounded-lg border border-[var(--border)] bg-[var(--bg)] px-3 py-1.5 text-xs text-[var(--muted)] hover:border-[var(--border-strong)] hover:text-[var(--text-strong)] cursor-pointer"
            >
              <Command className="h-3.5 w-3.5" />
              <span className="hidden sm:inline">Search commands...</span>
              <kbd className="hidden rounded border border-[var(--border)] bg-[var(--surface-elevated)] px-1 text-[10px] font-mono sm:inline">
                Ctrl+K
              </kbd>
            </button>
          </div>

          <div className="flex items-center gap-2">
            <label className="flex items-center gap-1.5 rounded-lg border border-[var(--border)] bg-[var(--bg)] px-2.5 py-1 text-xs">
              <Building2 className="h-3.5 w-3.5 text-[var(--purple)]" />
              <span className="sr-only">Active tenant</span>
              <select
                value={tenant}
                onChange={(e) => selectTenant(e.target.value)}
                className="bg-transparent text-xs font-medium text-[var(--text-strong)] focus:outline-none cursor-pointer"
              >
                {tenantOptions.map(({ value, label }) => (
                  <option key={value} value={value}>{label}</option>
                ))}
              </select>
            </label>

            {session?.cloud_account_url && (
              <a className="text-xs text-[var(--accent)]" href={session.cloud_account_url}>Cloud account</a>
            )}
            <button
              type="button"
              onClick={cycleTheme}
              title={`Theme: ${theme}`}
              className="inline-flex items-center gap-1.5 rounded-lg border border-[var(--border)] bg-[var(--bg)] px-2.5 py-1.5 text-xs font-medium text-[var(--text)] hover:border-[var(--border-strong)] hover:text-[var(--text-strong)] cursor-pointer"
            >
              <SunMoon className="h-3.5 w-3.5 text-[var(--amber)]" />
              <span className="capitalize hidden sm:inline">{theme}</span>
            </button>
          </div>
        </header>

        <main key={`${workspace}:${scopeGeneration}`} className="flex-1 overflow-y-auto p-4 md:p-6">
          {activePanel === "query" && (
            <QueryPanel
              tenant={tenant}
              workspace={workspace}
              onInspectKoid={handleInspectKoid}
              onNotify={notify}
            />
          )}
          {activePanel === "memory" && (
            <MemoryPanel
              tenant={tenant}
              onInspectKoid={handleInspectKoid}
              onQuery={openQuery}
              onNotify={notify}
            />
          )}
          {activePanel === "solutions" && (
            <SolutionsPanel
              tenant={tenant}
              onInspectKoid={handleInspectKoid}
              onQuery={openQuery}
              onNotify={notify}
            />
          )}
          {activePanel === "ask" && (
            <AskPanel key={hash} tenant={tenant} initialMode={
              hash.startsWith("#/ask/documents") ? "evidence" :
              hash.startsWith("#/ask/knowledge") ? "knowledge" : "smart"
            } />
          )}
          {activePanel === "guide" && (
            <QueryGuidePanel
              onTryQuery={(q) => {
                openQuery(q);
                notify("info", "Loaded example into Query Workbench");
              }}
              onNotify={notify}
            />
          )}
          {activePanel === "graph" && (
            <GraphPreviewPanel
              key={hash}
              tenant={tenant}
              documentKoid={new URLSearchParams(hash.split("?")[1]).get("document")}
              theme={theme}
              title="Knowledge Graph"
              description="Inspect graph nodes and edges."
              onInspectKoid={handleInspectKoid}
              onNotify={notify}
            />
          )}
          {activePanel === "explorer" && (
            <ExplorerPanel
              tenant={tenant}
              onInspectKoid={handleInspectKoid}
              onQueryType={(typeName) => {
                openQuery(`MATCH ${typeName} LIMIT 25 RETURN *`);
                notify("info", `Loaded ${typeName} into Query Workbench`);
              }}
              onNotify={notify}
            />
          )}
          {activePanel === "documents" && (
            <DocumentsPanel key={tenant} tenant={tenant} onInspectKoid={handleInspectKoid} onNotify={notify} />
          )}
          {activePanel === "inspector" && (
            <InspectorPanel tenant={tenant} initialKoid={inspectKoid} onNotify={notify} />
          )}
          {activePanel === "schema" && (
            <section className="mx-auto max-w-3xl space-y-3">
              <h2 className="text-base font-semibold text-[var(--text-strong)]">Schema</h2>
              <SchemaSidebar tenant={tenant} onRunQuery={openQuery} />
            </section>
          )}
          {activePanel === "ontology" && (
            <OntologyPanel tenant={tenant} onNotify={notify} />
          )}
          {activePanel === "sources" && (
            <SourcesPanel tenant={tenant} onNotify={notify} />
          )}
          {activePanel === "fabric" && (
            <FabricPanel key={hash} tenant={tenant} onNotify={notify} initialTab={
              hash.startsWith("#/fabric-query") ? "query" : hash === "#/fabric" ? "catalog" : "overview"
            } />
          )}
          {activePanel === "admin" && session?.roles?.includes("admin") && <AdminPanel onNotify={notify} />}
          {activePanel === "health" && <HealthPanel tenant={tenant} canBackup={session?.roles?.includes("admin")} />}
          {(activePanel === "timeline" || activePanel === "provenance" || activePanel === "debugger" ||
            activePanel === "benchmarks" || activePanel === "profiler" || activePanel === "providers") && (
            <WorkbenchTools key={activePanel} tool={activePanel} tenant={tenant} />
          )}
        </main>
      </div>

      <CommandPalette
        open={paletteOpen}
        onOpenChange={setPaletteOpen}
        navItems={NAV_ITEMS.filter(item => item.id !== "admin" || session?.roles?.includes("admin"))}
        tenantOptions={tenantOptions}
        theme={theme}
        onNavigate={navigate}
        onSelectTenant={selectTenant}
        onSetTheme={handleSetTheme}
        onLogout={logout}
      />

      <Toasts
        items={toasts}
        onDismiss={(id) =>
          setToasts((prev) => prev.filter((t) => t.id !== id))
        }
      />
    </div>
  );
}
