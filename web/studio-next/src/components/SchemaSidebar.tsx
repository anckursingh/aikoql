import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import {
  ChevronDown,
  ChevronRight,
  Database,
  FolderTree,
  GitFork,
  KeyRound,
  Layers,
  Play,
  RefreshCw,
  Search,
  Table2,
  GitBranch,
  Plus,
} from "lucide-react";
import { apiGet } from "@/lib/api";
import { cn } from "@/lib/utils";

export interface KbClassNode {
  name: string;
  count?: number;
  properties: { name: string; isKey?: boolean; dataType?: string }[];
  relationships: { name: string; target?: string }[];
  mappings: { source: string; container: string }[];
  inOntology: boolean;
  isSystem: boolean;
}

export interface SourceNode {
  name: string;
  kind: string;
  status?: string;
  mappedClasses: string[];
  containerNames: string[];
}

interface SchemaSidebarProps {
  tenant: string;
  onRunQuery: (query: string) => void;
  onInsertText?: (text: string) => void;
  onExplainQuery?: (query: string) => void;
  onNotify?: (kind: "info" | "success" | "error", msg: string) => void;
}

function asRecord(v: unknown): Record<string, unknown> | null {
  return v && typeof v === "object" && !Array.isArray(v)
    ? (v as Record<string, unknown>)
    : null;
}

function extractOntologyClasses(raw: unknown): {
  classes: Map<string, KbClassNode>;
  version?: string | number;
} {
  const classes = new Map<string, KbClassNode>();
  const root = asRecord(raw);
  const data = asRecord(root?.data) ?? root;
  const ont =
    asRecord(data?.properties) ?? asRecord(data?.ontology) ?? data;
  const version =
    typeof data?.version === "number" || typeof data?.version === "string"
      ? data.version
      : typeof ont?.version === "number" || typeof ont?.version === "string"
      ? ont.version
      : undefined;

  const rawClasses = ont?.classes;
  const entries: [string, Record<string, unknown>][] = [];
  if (Array.isArray(rawClasses)) {
    for (const item of rawClasses) {
      const obj = asRecord(item);
      const name = typeof obj?.name === "string" ? obj.name : "";
      if (obj && name) entries.push([name, obj]);
    }
  } else {
    const objMap = asRecord(rawClasses);
    if (objMap) {
      for (const [name, val] of Object.entries(objMap)) {
        const obj = asRecord(val);
        if (obj) entries.push([name, obj]);
      }
    }
  }

  for (const [name, cls] of entries) {
    const keySet = new Set<string>();
    const rawKeys =
      cls.identity_keys ?? cls.identity ?? cls.primary_key ?? cls.keys;
    if (Array.isArray(rawKeys)) {
      for (const k of rawKeys) {
        if (typeof k === "string") keySet.add(k);
      }
    } else if (typeof rawKeys === "string") {
      keySet.add(rawKeys);
    }

    const properties: KbClassNode["properties"] = [];
    const seenProps = new Set<string>();
    const rawProps = cls.properties ?? cls.fields ?? cls.attributes;
    if (Array.isArray(rawProps)) {
      for (const p of rawProps) {
        if (typeof p === "string" && !seenProps.has(p)) {
          seenProps.add(p);
          properties.push({ name: p, isKey: keySet.has(p) });
        } else {
          const po = asRecord(p);
          const pn = typeof po?.name === "string" ? po.name : "";
          if (pn && !seenProps.has(pn)) {
            seenProps.add(pn);
            properties.push({
              name: pn,
              isKey: keySet.has(pn) || po?.is_primary_key === true,
              dataType:
                typeof po?.type === "string"
                  ? po.type
                  : typeof po?.data_type === "string"
                  ? po.data_type
                  : undefined,
            });
          }
        }
      }
    } else {
      const propMap = asRecord(rawProps);
      if (propMap) {
        for (const [pn, pv] of Object.entries(propMap)) {
          if (seenProps.has(pn)) continue;
          seenProps.add(pn);
          const po = asRecord(pv);
          properties.push({
            name: pn,
            isKey: keySet.has(pn) || po?.is_primary_key === true,
            dataType:
              typeof po?.type === "string"
                ? po.type
                : typeof pv === "string"
                ? pv
                : undefined,
          });
        }
      }
    }

    const relationships: KbClassNode["relationships"] = [];
    const rawRels = cls.relationships ?? cls.links ?? ont?.relationships;
    if (Array.isArray(rawRels)) {
      for (const r of rawRels) {
        const ro = asRecord(r);
        if (!ro) continue;
        // Filter top-level ontology relationships to those originating on this class.
        const from =
          typeof ro.from === "string"
            ? ro.from
            : typeof ro.from_class === "string"
            ? ro.from_class
            : typeof ro.source === "string"
            ? ro.source
            : "";
        if (from && from !== name) continue;
        const rn =
          typeof ro.name === "string"
            ? ro.name
            : typeof ro.predicate === "string"
            ? ro.predicate
            : "";
        const target =
          typeof ro.to === "string"
            ? ro.to
            : typeof ro.to_class === "string"
            ? ro.to_class
            : typeof ro.target === "string"
            ? ro.target
            : undefined;
        if (rn && !relationships.some((x) => x.name === rn)) {
          relationships.push({ name: rn, target });
        }
      }
    }

    const mappings: KbClassNode["mappings"] = [];
    const rawMaps = cls.mappings ?? cls.physical_mappings ?? cls.sources;
    if (Array.isArray(rawMaps)) {
      for (const m of rawMaps) {
        const mo = asRecord(m);
        if (!mo) continue;
        const src =
          typeof mo.source === "string"
            ? mo.source
            : typeof mo.source_name === "string"
            ? mo.source_name
            : "";
        const container =
          typeof mo.container === "string"
            ? mo.container
            : typeof mo.table === "string"
            ? mo.table
            : typeof mo.entity === "string"
            ? mo.entity
            : "";
        if (src || container) {
          mappings.push({ source: src, container });
        }
      }
    }

    classes.set(name, {
      name,
      properties,
      relationships,
      mappings,
      inOntology: true,
      isSystem: name.startsWith("aikoql:"),
    });
  }

  return { classes, version };
}

export function SchemaSidebar({
  tenant,
  onRunQuery,
  onInsertText,
  onExplainQuery,
  onNotify,
}: SchemaSidebarProps) {
  const [kbNodes, setKbNodes] = useState<KbClassNode[]>([]);
  const [sources, setSources] = useState<SourceNode[]>([]);
  const [ontologyVersion, setOntologyVersion] = useState<
    string | number | undefined
  >(undefined);
  const [filter, setFilter] = useState("");
  const [loading, setLoading] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [expandedClasses, setExpandedClasses] = useState<Record<string, boolean>>(
    {}
  );
  const [expandedSources, setExpandedSources] = useState<Record<string, boolean>>(
    {}
  );
  const [openSections, setOpenSections] = useState({
    kb: true,
    sources: true,
    system: false,
  });
  const reqVerRef = useRef(0);

  const load = useCallback(async () => {
    const ver = ++reqVerRef.current;
    setLoading(true);
    setError(null);
    const qs = tenant ? `?tenant=${encodeURIComponent(tenant)}` : "";
    try {
      const [schemaRes, ontRes, srcRes] = await Promise.allSettled([
        apiGet<Record<string, unknown>>(`/api/schema${qs}`, {
          skipAuthRedirect: true,
        }),
        apiGet<unknown>(`/api/v1/ontology${qs}`, { skipAuthRedirect: true }),
        apiGet<Record<string, unknown>>(`/api/v1/sources${qs}`, {
          skipAuthRedirect: true,
        }),
      ]);
      if (reqVerRef.current !== ver) return;

      const merged = new Map<string, KbClassNode>();
      let ontVer: string | number | undefined;

      if (ontRes.status === "fulfilled") {
        const parsed = extractOntologyClasses(ontRes.value);
        ontVer = parsed.version;
        for (const [name, node] of parsed.classes) {
          merged.set(name, node);
        }
      }

      if (schemaRes.status === "fulfilled") {
        const schemaData = schemaRes.value;
        const details = asRecord(schemaData?.schema);
        const typeNames: string[] = Array.isArray(schemaData?.types)
          ? schemaData.types.map(String)
          : details
          ? Object.keys(details)
          : [];
        for (const name of typeNames) {
          const info = asRecord(details?.[name]);
          const tenants = Array.isArray(info?.tenants)
            ? info.tenants.map(String)
            : [];
          if (tenant && tenants.length > 0 && !tenants.includes(tenant)) {
            continue;
          }
          const count =
            typeof info?.count === "number" ? info.count : undefined;
          const liveProps = Array.isArray(info?.properties)
            ? info.properties.map(String)
            : [];
          const existing = merged.get(name);
          if (existing) {
            existing.count = count;
            const seen = new Set(existing.properties.map((p) => p.name));
            for (const p of liveProps) {
              if (!seen.has(p)) {
                existing.properties.push({ name: p });
              }
            }
          } else {
            merged.set(name, {
              name,
              count,
              properties: liveProps.map((p) => ({ name: p })),
              relationships: [],
              mappings: [],
              inOntology: false,
              isSystem: name.startsWith("aikoql:"),
            });
          }
        }
      }

      const nodes = Array.from(merged.values()).sort((a, b) => {
        if (a.inOntology !== b.inOntology) return a.inOntology ? -1 : 1;
        if ((b.count ?? -1) !== (a.count ?? -1)) {
          return (b.count ?? -1) - (a.count ?? -1);
        }
        return a.name.localeCompare(b.name);
      });

      const srcList: SourceNode[] = [];
      if (srcRes.status === "fulfilled") {
        const d = asRecord(srcRes.value?.data) ?? srcRes.value;
        const rawSources = Array.isArray(srcRes.value?.data)
          ? (srcRes.value.data as unknown[])
          : Array.isArray(d?.sources)
          ? d.sources
          : Array.isArray(srcRes.value)
          ? (srcRes.value as unknown[])
          : [];
        for (const item of rawSources) {
          const so = asRecord(item);
          const name = typeof so?.name === "string" ? so.name : "";
          if (!name) continue;
          const mappedClasses = nodes
            .filter((n) => n.mappings.some((m) => m.source === name))
            .map((n) => n.name);
          const last = asRecord(so?.last);
          const containerNames = Array.isArray(last?.container_names)
            ? last.container_names.map(String)
            : [];
          srcList.push({
            name,
            kind: typeof so?.kind === "string" ? so.kind : "source",
            status: typeof so?.status === "string" ? so.status : undefined,
            mappedClasses,
            containerNames,
          });
        }
      }

      setKbNodes(nodes);
      setSources(srcList);
      setOntologyVersion(ontVer);

      if (
        schemaRes.status === "rejected" &&
        ontRes.status === "rejected" &&
        srcRes.status === "rejected"
      ) {
        setError("Failed to load knowledge base schema.");
      }
    } catch (err) {
      if (reqVerRef.current !== ver) return;
      const msg = err instanceof Error ? err.message : "Schema load failed";
      setError(msg);
      onNotify?.("error", msg);
    } finally {
      if (reqVerRef.current === ver) setLoading(false);
    }
  }, [tenant, onNotify]);

  useEffect(() => {
    setKbNodes([]);
    setSources([]);
    setOntologyVersion(undefined);
    setExpandedClasses({});
    setExpandedSources({});
    void load();
    return () => {
      reqVerRef.current++;
    };
  }, [load]);

  const q = filter.trim().toLowerCase();
  const matchesNode = useCallback(
    (n: KbClassNode) => {
      if (!q) return true;
      return (
        n.name.toLowerCase().includes(q) ||
        n.properties.some((p) => p.name.toLowerCase().includes(q)) ||
        n.relationships.some((r) => r.name.toLowerCase().includes(q)) ||
        n.mappings.some(
          (m) =>
            m.source.toLowerCase().includes(q) ||
            m.container.toLowerCase().includes(q)
        )
      );
    },
    [q]
  );

  const userKb = useMemo(
    () => kbNodes.filter((n) => !n.isSystem && matchesNode(n)),
    [kbNodes, matchesNode]
  );
  const systemKb = useMemo(
    () => kbNodes.filter((n) => n.isSystem && matchesNode(n)),
    [kbNodes, matchesNode]
  );
  const filteredSources = useMemo(
    () =>
      !q
        ? sources
        : sources.filter(
            (s) =>
              s.name.toLowerCase().includes(q) ||
              s.kind.toLowerCase().includes(q) ||
              s.mappedClasses.some((c) => c.toLowerCase().includes(q))
          ),
    [sources, q]
  );

  const renderNode = (node: KbClassNode) => {
    const expanded = Boolean(expandedClasses[node.name]) || Boolean(q);
    return (
      <div key={node.name} className="rounded-md">
        <div className="group flex items-center gap-1 rounded-md px-1.5 py-1 hover:bg-[var(--surface-elevated)]">
          <button
            type="button"
            onClick={() =>
              setExpandedClasses((prev) => ({
                ...prev,
                [node.name]: !prev[node.name],
              }))
            }
            className="text-[var(--muted)] hover:text-[var(--text-strong)] cursor-pointer shrink-0"
            aria-label={`Toggle ${node.name}`}
          >
            {expanded ? (
              <ChevronDown className="h-3.5 w-3.5" />
            ) : (
              <ChevronRight className="h-3.5 w-3.5" />
            )}
          </button>
          <button
            type="button"
            onClick={() => onRunQuery(`MATCH ${node.name} LIMIT 25 RETURN *`)}
            title={`Query ${node.name} (LIMIT 25)`}
            className="flex min-w-0 flex-1 items-center gap-1.5 text-left text-xs cursor-pointer"
          >
            <Table2 className="h-3.5 w-3.5 shrink-0 text-[var(--accent)]" />
            <span className="truncate font-mono text-[var(--text-strong)]">
              {node.name}
            </span>
          </button>
          {node.count !== undefined && (
            <span className="shrink-0 rounded bg-[var(--bg)] px-1 font-mono text-[10px] text-[var(--muted)]">
              {node.count}
            </span>
          )}
          <div className="hidden group-hover:flex items-center gap-0.5 shrink-0">
            <button
              type="button"
              title={onExplainQuery ? `Run MATCH ${node.name} LIMIT 25 RETURN *` : `Open ${node.name} in Query Workbench`}
              onClick={() =>
                onRunQuery(`MATCH ${node.name} LIMIT 25 RETURN *`)
              }
              className="rounded p-0.5 text-[var(--accent)] hover:bg-[var(--accent-soft)] cursor-pointer"
            >
              <Play className="h-3 w-3" />
            </button>
            {onExplainQuery && <button
              type="button"
              title={`Explain MATCH ${node.name} LIMIT 25 RETURN EXPLAIN`}
              onClick={() =>
                onExplainQuery(`MATCH ${node.name} LIMIT 25 RETURN EXPLAIN`)
              }
              className="rounded p-0.5 text-[var(--muted)] hover:text-[var(--text-strong)] cursor-pointer"
            >
              <GitBranch className="h-3 w-3" />
            </button>}
            {onInsertText && <button
              type="button"
              title={`Insert ${node.name} into editor`}
              onClick={() => onInsertText(node.name)}
              className="rounded p-0.5 text-[var(--muted)] hover:text-[var(--text-strong)] cursor-pointer"
            >
              <Plus className="h-3 w-3" />
            </button>}
          </div>
        </div>

        {expanded && (
          <div className="ml-5 border-l border-[var(--border)] pl-2 py-0.5 space-y-0.5">
            {node.mappings.map((m, idx) => (
              <div
                key={`map-${idx}`}
                className="flex items-center gap-1 px-1 py-0.5 text-[10px] text-[var(--muted)] font-mono truncate"
                title={`Mapped from ${m.source}${m.container ? `.${m.container}` : ""}`}
              >
                <Database className="h-2.5 w-2.5 shrink-0 text-[var(--purple)]" />
                <span className="truncate">
                  {m.source}
                  {m.container ? `.${m.container}` : ""}
                </span>
              </div>
            ))}
            {node.properties.map((p) => (
              <button
                key={p.name}
                type="button"
                disabled={!onInsertText}
                onClick={() => onInsertText?.(p.name)}
                title={onInsertText ? `Click to insert "${p.name}"` : undefined}
                className="flex w-full items-center justify-between gap-1 rounded px-1 py-0.5 text-left text-[11px] enabled:hover:bg-[var(--surface-elevated)] enabled:cursor-pointer"
              >
                <span className="flex items-center gap-1 min-w-0 font-mono text-[var(--text)]">
                  {p.isKey && (
                    <KeyRound className="h-2.5 w-2.5 shrink-0 text-amber-400" />
                  )}
                  <span className="truncate">{p.name}</span>
                </span>
                {p.dataType && (
                  <span className="shrink-0 font-mono text-[10px] text-[var(--muted)]">
                    {p.dataType}
                  </span>
                )}
              </button>
            ))}
            {node.relationships.map((r) => (
              <button
                key={r.name}
                type="button"
                onClick={() =>
                  onRunQuery(
                    `MATCH ${node.name} TRAVERSE ${r.name} DEPTH 1 LIMIT 25 RETURN *`
                  )
                }
                title={`Traverse ${r.name}${r.target ? ` -> ${r.target}` : ""}`}
                className="flex w-full items-center gap-1 rounded px-1 py-0.5 text-left text-[11px] text-[var(--purple)] hover:bg-[var(--purple-soft)] cursor-pointer font-mono"
              >
                <GitFork className="h-2.5 w-2.5 shrink-0" />
                <span className="truncate">
                  {r.name}
                  {r.target ? ` → ${r.target}` : ""}
                </span>
              </button>
            ))}
            {node.properties.length === 0 &&
              node.relationships.length === 0 &&
              node.mappings.length === 0 && (
                <div className="px-1 py-0.5 text-[10px] text-[var(--muted)]">
                  No properties reported yet.
                </div>
              )}
          </div>
        )}
      </div>
    );
  };

  return (
    <aside className="flex flex-col overflow-hidden rounded-xl border border-[var(--border)] bg-[var(--surface)]">
      <div className="flex items-center justify-between gap-2 border-b border-[var(--border)] px-3 py-2">
        <div className="flex items-center gap-1.5 min-w-0">
          <FolderTree className="h-3.5 w-3.5 shrink-0 text-[var(--accent)]" />
          <span className="truncate text-xs font-semibold text-[var(--text-strong)]">
            Knowledge Bases
          </span>
          {ontologyVersion !== undefined && (
            <span className="shrink-0 rounded bg-[var(--accent-soft)] px-1 font-mono text-[10px] text-[var(--accent)]">
              v{String(ontologyVersion)}
            </span>
          )}
        </div>
        <button
          type="button"
          onClick={() => void load()}
          disabled={loading}
          title="Refresh knowledge bases and sources"
          className="rounded p-1 text-[var(--muted)] hover:bg-[var(--surface-elevated)] hover:text-[var(--text-strong)] cursor-pointer disabled:opacity-50"
        >
          <RefreshCw className={cn("h-3.5 w-3.5", loading && "animate-spin")} />
        </button>
      </div>

      <div className="border-b border-[var(--border)] p-2">
        <div className="relative">
          <Search className="pointer-events-none absolute left-2 top-1/2 h-3 w-3 -translate-y-1/2 text-[var(--muted)]" />
          <input
            type="search"
            value={filter}
            onChange={(e) => setFilter(e.target.value)}
            placeholder="Filter KB, columns, sources..."
            className="w-full rounded-md border border-[var(--border)] bg-[var(--bg)] py-1 pl-6 pr-2 text-xs text-[var(--text-strong)] placeholder:text-[var(--muted)] focus:border-[var(--accent)] focus:outline-none"
          />
        </div>
      </div>

      <div className="flex-1 overflow-y-auto p-1.5 space-y-2 max-h-[600px]">
        {error && (
          <div className="rounded border border-[var(--red)]/30 bg-[var(--red-soft)] px-2 py-1.5 text-[11px] text-[var(--red)]">
            {error}
          </div>
        )}

        {/* Section 1: User Knowledge Base Classes & Types */}
        <div>
          <button
            type="button"
            onClick={() =>
              setOpenSections((s) => ({ ...s, kb: !s.kb }))
            }
            className="flex w-full items-center justify-between px-1.5 py-1 text-[10px] font-semibold uppercase tracking-wider text-[var(--muted)] hover:text-[var(--text-strong)] cursor-pointer"
          >
            <span className="flex items-center gap-1">
              {openSections.kb ? (
                <ChevronDown className="h-3 w-3" />
              ) : (
                <ChevronRight className="h-3 w-3" />
              )}
              <Layers className="h-3 w-3" />
              KB Classes &amp; Types
            </span>
            <span className="font-mono">{userKb.length}</span>
          </button>
          {openSections.kb && (
            <div className="mt-0.5 space-y-0.5">
              {userKb.length === 0 ? (
                <div className="px-2 py-3 text-[11px] text-[var(--muted)]">
                  {loading
                    ? "Loading..."
                    : "No KB classes yet. Connect a DB in Sources or publish an ontology."}
                </div>
              ) : (
                userKb.map(renderNode)
              )}
            </div>
          )}
        </div>

        {/* Section 2: Connected Sources */}
        <div className="border-t border-[var(--border)] pt-1.5">
          <button
            type="button"
            onClick={() =>
              setOpenSections((s) => ({ ...s, sources: !s.sources }))
            }
            className="flex w-full items-center justify-between px-1.5 py-1 text-[10px] font-semibold uppercase tracking-wider text-[var(--muted)] hover:text-[var(--text-strong)] cursor-pointer"
          >
            <span className="flex items-center gap-1">
              {openSections.sources ? (
                <ChevronDown className="h-3 w-3" />
              ) : (
                <ChevronRight className="h-3 w-3" />
              )}
              <Database className="h-3 w-3" />
              Connected Sources
            </span>
            <span className="font-mono">{filteredSources.length}</span>
          </button>
          {openSections.sources && (
            <div className="mt-0.5 space-y-0.5">
              {filteredSources.length === 0 ? (
                <div className="px-2 py-2 text-[11px] text-[var(--muted)]">
                  No sources connected.
                </div>
              ) : (
                filteredSources.map((src) => {
                  const open = Boolean(expandedSources[src.name]) || Boolean(q);
                  return (
                    <div key={src.name}>
                      <button
                        type="button"
                        onClick={() =>
                          setExpandedSources((prev) => ({
                            ...prev,
                            [src.name]: !prev[src.name],
                          }))
                        }
                        className="flex w-full items-center justify-between gap-1 rounded-md px-1.5 py-1 text-left text-xs hover:bg-[var(--surface-elevated)] cursor-pointer"
                      >
                        <span className="flex items-center gap-1 min-w-0">
                          {open ? (
                            <ChevronDown className="h-3 w-3 shrink-0 text-[var(--muted)]" />
                          ) : (
                            <ChevronRight className="h-3 w-3 shrink-0 text-[var(--muted)]" />
                          )}
                          <Database className="h-3 w-3 shrink-0 text-[var(--purple)]" />
                          <span className="truncate font-mono text-[var(--text-strong)]">
                            {src.name}
                          </span>
                        </span>
                        <span className="shrink-0 rounded bg-[var(--bg)] px-1 font-mono text-[9px] uppercase text-[var(--muted)]">
                          {src.kind}
                        </span>
                      </button>
                      {open && (
                        <div className="ml-5 border-l border-[var(--border)] pl-2 py-0.5 space-y-0.5">
                          {src.mappedClasses.map((cls) => (
                            <button
                              key={`cls-${cls}`}
                              type="button"
                              onClick={() =>
                                onRunQuery(
                                  `MATCH ${cls} LIMIT 25 RETURN *`
                                )
                              }
                              className="flex w-full items-center gap-1 rounded px-1 py-0.5 text-left text-[11px] font-mono text-[var(--accent)] hover:bg-[var(--accent-soft)] cursor-pointer"
                            >
                              <Table2 className="h-2.5 w-2.5 shrink-0" />
                              <span className="truncate">{cls}</span>
                            </button>
                          ))}
                          {src.containerNames.length > 0 &&
                            src.containerNames.slice(0, 30).map((tbl) => (
                              <button
                                key={`tbl-${tbl}`}
                                type="button"
                                onClick={() =>
                                  onRunQuery(
                                    `MATCH ${src.name}:${tbl} LIMIT 25 RETURN *`
                                  )
                                }
                                title={`Query ${src.name}:${tbl}`}
                                className="flex w-full items-center gap-1 rounded px-1 py-0.5 text-left text-[11px] font-mono text-[var(--muted)] hover:bg-[var(--surface-elevated)] hover:text-[var(--text-strong)] cursor-pointer"
                              >
                                <Table2 className="h-2.5 w-2.5 shrink-0 opacity-70" />
                                <span className="truncate">{tbl}</span>
                              </button>
                            ))}
                          {src.mappedClasses.length === 0 &&
                            src.containerNames.length === 0 && (
                              <div className="px-1 py-0.5 text-[10px] text-[var(--muted)]">
                                No tables discovered yet.
                              </div>
                            )}
                        </div>
                      )}
                    </div>
                  );
                })
              )}
            </div>
          )}
        </div>

        {/* Section 3: System Catalog (collapsed by default) */}
        {systemKb.length > 0 && (
          <div className="border-t border-[var(--border)] pt-1.5">
            <button
              type="button"
              onClick={() =>
                setOpenSections((s) => ({ ...s, system: !s.system }))
              }
              className="flex w-full items-center justify-between px-1.5 py-1 text-[10px] font-semibold uppercase tracking-wider text-[var(--muted)] hover:text-[var(--text-strong)] cursor-pointer"
            >
              <span className="flex items-center gap-1">
                {openSections.system ? (
                  <ChevronDown className="h-3 w-3" />
                ) : (
                  <ChevronRight className="h-3 w-3" />
                )}
                System (aikoql:*)
              </span>
              <span className="font-mono">{systemKb.length}</span>
            </button>
            {openSections.system && (
              <div className="mt-0.5 space-y-0.5">
                {systemKb.map(renderNode)}
              </div>
            )}
          </div>
        )}
      </div>
    </aside>
  );
}
