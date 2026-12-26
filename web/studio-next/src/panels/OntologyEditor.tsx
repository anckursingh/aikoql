import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import {
  Plus,
  Trash2,
  CheckCircle2,
  AlertTriangle,
  AlertCircle,
  KeyRound,
  Link2,
  Table2,
  Boxes,
  ArrowRight,
  Eye,
  UploadCloud,
  X,
  Edit3,
  Undo2,
  Sparkles,
} from "lucide-react";
import { apiGet, apiPost } from "@/lib/api";

export type EditOp = Record<string, unknown> & { op: string };

interface ClassItem {
  name: string;
  parent?: string;
  description?: string;
  properties: string[];
  domain?: string;
  classification?: string;
  sensitivity?: string;
}

interface RelItem {
  name: string;
  domain?: string;
  range?: string;
  cardinality?: string;
  max_count?: number | null;
  dangling_policy?: string;
}

interface MappingItem {
  source: string;
  physical_type: string;
  class: string;
  identity: string[];
  property_map: Record<string, string>;
  storage?: string;
  domain?: string;
  classification?: string;
  sensitivity?: string;
  authority?: string;
}

interface Diagnostic {
  code?: string;
  severity?: string;
  section?: string;
  element?: string;
  message?: string;
}

interface PreviewResult {
  valid: boolean;
  base_version?: number | null;
  diff?: Record<string, unknown>;
  diagnostics: Diagnostic[];
  dependents: unknown[];
  dependents_truncated?: boolean;
  draftKey: string;
}

interface SourceSummary {
  name: string;
  kind?: string;
  tables: string[];
}

interface OntologyEditorProps {
  tenant: string;
  activeVersion?: number | null;
  activeKoid?: string | null;
  activeSource?: string | null;
  ontologyProps: Record<string, unknown>;
  onPublished: () => void;
  onNotify: (kind: "info" | "success" | "error", msg: string) => void;
}

interface TermItem {
  id: string;
  label: string;
  class: string;
  aliases: string[];
  description?: string;
  status: string;
}

type Selection =
  | { kind: "class"; name: string; isNew?: boolean }
  | { kind: "relationship"; name: string; domain?: string; isNew?: boolean }
  | { kind: "mapping"; source: string; physical_type: string; isNew?: boolean }
  | { kind: "term"; id: string; isNew?: boolean };

const SENSITIVITY_OPTIONS = ["", "public", "internal", "confidential", "restricted"];
const CARDINALITY_OPTIONS = ["", "1:1", "1:N", "N:1", "N:M"];
const DANGLING_OPTIONS = ["", "allow", "warn", "reject"];
const STORAGE_OPTIONS = ["", "materialized", "federated", "virtual"];
const TERM_STATUS_OPTIONS = ["published", "certified", "draft", "deprecated"];

function parseTerms(props: Record<string, unknown>): TermItem[] {
  const arr = Array.isArray(props.terms) ? props.terms : [];
  return arr
    .filter((x): x is Record<string, unknown> => Boolean(x && typeof x === "object"))
    .map((t) => {
      const ref = t.refers_to;
      let targetClass = "";
      if (ref && typeof ref === "object") {
        const refObj = ref as Record<string, unknown>;
        if (typeof refObj.class === "string") targetClass = refObj.class;
        else if (typeof refObj.Class === "string") targetClass = refObj.Class;
      } else if (typeof ref === "string") {
        targetClass = ref;
      }
      const rawAliases = Array.isArray(t.aliases) ? t.aliases : [];
      const aliases = rawAliases
        .map((a) => {
          if (typeof a === "string") return a;
          if (a && typeof a === "object" && typeof (a as Record<string, unknown>).text === "string") {
            return (a as Record<string, unknown>).text as string;
          }
          return "";
        })
        .filter(Boolean);
      return {
        id: String(t.id ?? ""),
        label: String(t.label ?? ""),
        class: targetClass,
        aliases,
        description: typeof t.description === "string" ? t.description : undefined,
        status: typeof t.status === "string" ? t.status.toLowerCase() : "published",
      };
    })
    .filter((t) => t.id.length > 0);
}

function parseClasses(props: Record<string, unknown>): ClassItem[] {
  const arr = Array.isArray(props.classes) ? props.classes : [];
  return arr
    .filter((x): x is Record<string, unknown> => Boolean(x && typeof x === "object"))
    .map((c) => ({
      name: String(c.name ?? ""),
      parent: typeof c.parent === "string" ? c.parent : undefined,
      description: typeof c.description === "string" ? c.description : undefined,
      properties: Array.isArray(c.properties)
        ? c.properties.filter((p): p is string => typeof p === "string")
        : [],
      domain: typeof c.domain === "string" ? c.domain : undefined,
      classification:
        typeof c.classification === "string" ? c.classification : undefined,
      sensitivity: typeof c.sensitivity === "string" ? c.sensitivity : undefined,
    }))
    .filter((c) => c.name.length > 0);
}

function parseRelationships(props: Record<string, unknown>): RelItem[] {
  const arr = Array.isArray(props.relationships) ? props.relationships : [];
  return arr
    .filter((x): x is Record<string, unknown> => Boolean(x && typeof x === "object"))
    .map((r) => ({
      name: String(r.name ?? ""),
      domain: typeof r.domain === "string" ? r.domain : undefined,
      range: typeof r.range === "string" ? r.range : undefined,
      cardinality: typeof r.cardinality === "string" ? r.cardinality : undefined,
      max_count: typeof r.max_count === "number" ? r.max_count : null,
      dangling_policy:
        typeof r.dangling_policy === "string" ? r.dangling_policy : undefined,
    }))
    .filter((r) => r.name.length > 0);
}

function parseMappings(props: Record<string, unknown>): MappingItem[] {
  const arr = Array.isArray(props.mappings) ? props.mappings : [];
  return arr
    .filter((x): x is Record<string, unknown> => Boolean(x && typeof x === "object"))
    .map((m) => {
      const pm: Record<string, string> = {};
      if (m.property_map && typeof m.property_map === "object" && !Array.isArray(m.property_map)) {
        for (const [k, v] of Object.entries(m.property_map as Record<string, unknown>)) {
          if (typeof v === "string") pm[k] = v;
        }
      }
      return {
        source: String(m.source ?? ""),
        physical_type: String(m.physical_type ?? ""),
        class: String(m.class ?? ""),
        identity: Array.isArray(m.identity)
          ? m.identity.filter((x): x is string => typeof x === "string")
          : [],
        property_map: pm,
        storage: typeof m.storage === "string" ? m.storage : undefined,
        domain: typeof m.domain === "string" ? m.domain : undefined,
        classification:
          typeof m.classification === "string" ? m.classification : undefined,
        sensitivity: typeof m.sensitivity === "string" ? m.sensitivity : undefined,
        authority: typeof m.authority === "string" ? m.authority : undefined,
      };
    })
    .filter((m) => m.source.length > 0 && m.physical_type.length > 0);
}

function applyOpsLocal(
  baseClasses: ClassItem[],
  baseRels: RelItem[],
  baseMappings: MappingItem[],
  ops: EditOp[]
) {
  let classes = baseClasses.map((c) => ({ ...c, properties: [...c.properties] }));
  let rels = baseRels.map((r) => ({ ...r }));
  let mappings = baseMappings.map((m) => ({
    ...m,
    identity: [...m.identity],
    property_map: { ...m.property_map },
  }));

  for (const op of ops) {
    switch (op.op) {
      case "upsert_class": {
        const name = String(op.name ?? "").trim();
        if (!name) break;
        const idx = classes.findIndex((c) => c.name === name);
        const existing = idx >= 0 ? classes[idx] : { name, properties: [] };
        const updated: ClassItem = {
          ...existing,
          name,
          ...("parent" in op ? { parent: op.parent ? String(op.parent) : undefined } : {}),
          ...("description" in op
            ? { description: op.description ? String(op.description) : undefined }
            : {}),
          ...("properties" in op && Array.isArray(op.properties)
            ? { properties: op.properties.map(String).filter(Boolean) }
            : {}),
          ...("domain" in op ? { domain: op.domain ? String(op.domain) : undefined } : {}),
          ...("classification" in op
            ? { classification: op.classification ? String(op.classification) : undefined }
            : {}),
          ...("sensitivity" in op
            ? { sensitivity: op.sensitivity ? String(op.sensitivity) : undefined }
            : {}),
        };
        if (idx >= 0) classes[idx] = updated;
        else classes.push(updated);
        break;
      }
      case "rename_class": {
        const from = String(op.from ?? "");
        const to = String(op.to ?? "");
        if (!from || !to) break;
        classes = classes.map((c) => ({
          ...c,
          name: c.name === from ? to : c.name,
          parent: c.parent === from ? to : c.parent,
        }));
        rels = rels.map((r) => ({
          ...r,
          domain: r.domain === from ? to : r.domain,
          range: r.range === from ? to : r.range,
        }));
        mappings = mappings.map((m) => ({
          ...m,
          class: m.class === from ? to : m.class,
        }));
        break;
      }
      case "remove_class": {
        const name = String(op.name ?? "");
        classes = classes.filter((c) => c.name !== name);
        break;
      }
      case "upsert_relationship": {
        const name = String(op.name ?? "").trim();
        const domain = op.domain ? String(op.domain) : undefined;
        if (!name) break;
        const idx = rels.findIndex((r) => r.name === name && r.domain === domain);
        const next: RelItem = {
          name,
          domain,
          range: op.range ? String(op.range) : undefined,
          cardinality: op.cardinality ? String(op.cardinality) : undefined,
          max_count: typeof op.max_count === "number" ? op.max_count : null,
          dangling_policy: op.dangling_policy ? String(op.dangling_policy) : undefined,
        };
        if (idx >= 0) rels[idx] = next;
        else rels.push(next);
        break;
      }
      case "remove_relationship": {
        const name = String(op.name ?? "");
        const domain = op.domain ? String(op.domain) : undefined;
        rels = rels.filter((r) => !(r.name === name && r.domain === domain));
        break;
      }
      case "upsert_mapping": {
        const source = String(op.source ?? "").trim();
        const physical_type = String(op.physical_type ?? "").trim();
        if (!source || !physical_type) break;
        const idx = mappings.findIndex(
          (m) => m.source === source && m.physical_type === physical_type
        );
        const existing =
          idx >= 0
            ? mappings[idx]
            : { source, physical_type, class: "", identity: [], property_map: {} };
        const pm: Record<string, string> =
          op.property_map && typeof op.property_map === "object"
            ? Object.fromEntries(
                Object.entries(op.property_map as Record<string, unknown>).filter(
                  (e): e is [string, string] => typeof e[1] === "string"
                )
              )
            : existing.property_map;
        const next: MappingItem = {
          ...existing,
          source,
          physical_type,
          class: String(op.class ?? existing.class),
          identity: Array.isArray(op.identity)
            ? op.identity.map(String).filter(Boolean)
            : existing.identity,
          property_map: pm,
          ...("storage" in op ? { storage: op.storage ? String(op.storage) : undefined } : {}),
          ...("domain" in op ? { domain: op.domain ? String(op.domain) : undefined } : {}),
          ...("classification" in op
            ? {
                classification: op.classification
                  ? String(op.classification)
                  : undefined,
              }
            : {}),
          ...("sensitivity" in op
            ? { sensitivity: op.sensitivity ? String(op.sensitivity) : undefined }
            : {}),
          ...("authority" in op
            ? { authority: op.authority ? String(op.authority) : undefined }
            : {}),
        };
        if (idx >= 0) mappings[idx] = next;
        else mappings.push(next);
        break;
      }
      case "remove_mapping": {
        const source = String(op.source ?? "");
        const physical_type = String(op.physical_type ?? "");
        mappings = mappings.filter(
          (m) => !(m.source === source && m.physical_type === physical_type)
        );
        break;
      }
      case "set_identity": {
        const source = String(op.source ?? "");
        const physical_type = String(op.physical_type ?? "");
        mappings = mappings.map((m) =>
          m.source === source && m.physical_type === physical_type
            ? {
                ...m,
                identity: Array.isArray(op.identity)
                  ? op.identity.map(String).filter(Boolean)
                  : m.identity,
              }
            : m
        );
        break;
      }
    }
  }
  return { classes, rels, mappings };
}

function summarizeOp(op: EditOp): string {
  switch (op.op) {
    case "upsert_class":
      return `Class: ${String(op.name ?? "")}`;
    case "rename_class":
      return `Rename: ${String(op.from ?? "")} → ${String(op.to ?? "")}`;
    case "remove_class":
      return `Remove class: ${String(op.name ?? "")}`;
    case "upsert_relationship":
      return `Link: ${String(op.domain ?? "*")} —[${String(op.name ?? "")}]→ ${String(op.range ?? "*")}`;
    case "remove_relationship":
      return `Remove link: ${String(op.name ?? "")}`;
    case "upsert_mapping":
      return `Map: ${String(op.source ?? "")}.${String(op.physical_type ?? "")} → ${String(op.class ?? "")}`;
    case "remove_mapping":
      return `Remove map: ${String(op.source ?? "")}.${String(op.physical_type ?? "")}`;
    case "set_identity":
      return `PK: ${String(op.source ?? "")}.${String(op.physical_type ?? "")} [${Array.isArray(op.identity) ? op.identity.join(", ") : ""}]`;
    case "upsert_property":
      return `Property: ${String(op.name ?? "")} (${String(op.value_type ?? "Text")})`;
    case "upsert_term":
      return `Alias: ${String(op.label ?? op.id ?? "")} → ${String(op.class ?? "")}`;
    case "remove_term":
      return `Remove term: ${String(op.id ?? "")}`;
    default:
      return op.op;
  }
}

function countDiffChanges(diff?: Record<string, unknown>): number {
  if (!diff) return 0;
  let total = 0;
  for (const v of Object.values(diff)) {
    if (Array.isArray(v)) total += v.length;
    else if (v && typeof v === "object") {
      for (const inner of Object.values(v as Record<string, unknown>)) {
        if (Array.isArray(inner)) total += inner.length;
      }
    }
  }
  return total;
}

export function OntologyEditor({
  tenant,
  activeVersion,
  activeKoid,
  activeSource,
  ontologyProps,
  onPublished,
  onNotify,
}: OntologyEditorProps) {
  const baseClasses = useMemo(() => parseClasses(ontologyProps), [ontologyProps]);
  const baseRels = useMemo(() => parseRelationships(ontologyProps), [ontologyProps]);
  const baseMappings = useMemo(() => parseMappings(ontologyProps), [ontologyProps]);
  const baseTerms = useMemo(() => parseTerms(ontologyProps), [ontologyProps]);
  const basePropertyNames = useMemo(() => {
    const set = new Set<string>();
    const rawDefs = ontologyProps.property_defs;
    if (Array.isArray(rawDefs)) {
      for (const p of rawDefs) {
        if (p && typeof p === "object" && typeof (p as Record<string, unknown>).name === "string") {
          set.add((p as Record<string, unknown>).name as string);
        }
      }
    }
    return set;
  }, [ontologyProps]);

  const [ops, setOps] = useState<EditOp[]>([]);
  const [filter, setFilter] = useState("");
  const [selection, setSelection] = useState<Selection | null>(null);
  const [rationale, setRationale] = useState("");
  const [sources, setSources] = useState<SourceSummary[]>([]);
  const [preview, setPreview] = useState<PreviewResult | null>(null);
  const [previewing, setPreviewing] = useState(false);
  const [publishing, setPublishing] = useState(false);
  const [actionError, setActionError] = useState<string | null>(null);

  // Versioned guard per AGENTS.md §16: invalidate stale async responses on any edit/tenant/version change.
  const reqVerRef = useRef(0);
  const tenantRef = useRef(tenant);
  tenantRef.current = tenant;
  const versionRef = useRef(activeVersion);
  versionRef.current = activeVersion;

  const draftKey = useMemo(
    () =>
      JSON.stringify({
        tenant,
        activeVersion: activeVersion ?? null,
        activeKoid: activeKoid ?? null,
        ops,
      }),
    [tenant, activeVersion, activeKoid, ops]
  );

  // Clear preview on tenant/version change; keep dirty draft visible but unpublishable.
  useEffect(() => {
    reqVerRef.current++;
    setPreview(null);
    setActionError(null);
  }, [tenant, activeVersion, activeKoid]);

  // Fetch registered sources for table/column picker dropdowns (best-effort; read-only).
  useEffect(() => {
    let alive = true;
    apiGet<{
      data?: Record<string, unknown>[] | { sources?: Record<string, unknown>[] };
      sources?: Record<string, unknown>[];
    }>("/api/v1/sources", { skipAuthRedirect: true })
      .then((res) => {
        if (!alive) return;
        const list = Array.isArray(res?.data)
          ? res.data
          : Array.isArray(res?.data?.sources)
            ? res.data.sources
            : Array.isArray(res?.sources)
              ? res.sources
              : [];
        const parsed: SourceSummary[] = list
          .filter((s): s is Record<string, unknown> => Boolean(s && typeof s === "object"))
          .map((s) => {
            const name = String(s.name ?? "");
            const last =
              s.last && typeof s.last === "object"
                ? (s.last as Record<string, unknown>)
                : {};
            const rawNames = Array.isArray(last.container_names)
              ? last.container_names
              : Array.isArray(s.tables)
                ? s.tables
                : [];
            const tables = rawNames
              .filter((t): t is string => typeof t === "string")
              .map((t) => (t.includes(":") ? t : name ? `${name}:${t}` : t));
            return {
              name,
              kind: typeof s.kind === "string" ? s.kind : undefined,
              tables,
            };
          })
          .filter((s) => s.name.length > 0);
        setSources(parsed);
      })
      .catch(() => {
        if (alive) setSources([]);
      });
    return () => {
      alive = false;
    };
  }, [tenant]);

  const working = useMemo(
    () => applyOpsLocal(baseClasses, baseRels, baseMappings, ops),
    [baseClasses, baseRels, baseMappings, ops]
  );

  const workingTerms = useMemo(() => {
    let list = baseTerms.map((t) => ({ ...t, aliases: [...t.aliases] }));
    for (const op of ops) {
      if (op.op === "upsert_term") {
        const id = String(op.id ?? "").trim();
        if (!id) continue;
        const next: TermItem = {
          id,
          label: String(op.label ?? ""),
          class: String(op.class ?? ""),
          aliases: Array.isArray(op.aliases) ? op.aliases.map(String).filter(Boolean) : [],
          description: op.description ? String(op.description) : undefined,
          status: op.status ? String(op.status).toLowerCase() : "published",
        };
        const idx = list.findIndex((t) => t.id === id);
        if (idx >= 0) list[idx] = next;
        else list.push(next);
      } else if (op.op === "remove_term") {
        const id = String(op.id ?? "");
        list = list.filter((t) => t.id !== id);
      }
    }
    return list;
  }, [baseTerms, ops]);

  const aiAliasCount = useMemo(
    () =>
      workingTerms
        .filter((t) => t.status === "published" || t.status === "certified")
        .reduce((acc, t) => acc + t.aliases.length, 0),
    [workingTerms]
  );

  const describedClassCount = useMemo(
    () => working.classes.filter((c) => (c.description ?? "").trim().length > 0).length,
    [working.classes]
  );

  const sensitiveCount = useMemo(
    () =>
      working.classes.filter(
        (c) =>
          c.sensitivity === "confidential" ||
          c.sensitivity === "restricted" ||
          (c.classification ?? "").toLowerCase().includes("pii")
      ).length,
    [working.classes]
  );

  const mappedClassNames = useMemo(
    () => new Set(working.mappings.map((m) => m.class)),
    [working.mappings]
  );

  const classesWithoutPK = useMemo(() => {
    const s = new Set<string>();
    for (const m of working.mappings) {
      if (m.identity.length === 0) s.add(m.class);
    }
    return s;
  }, [working.mappings]);

  const queueOp = useCallback((op: EditOp) => {
    reqVerRef.current++;
    setOps((prev) => [...prev, op]);
    setPreview(null);
    setActionError(null);
  }, []);

  const removeQueuedOp = useCallback((idx: number) => {
    reqVerRef.current++;
    setOps((prev) => prev.filter((_, i) => i !== idx));
    setPreview(null);
    setActionError(null);
  }, []);

  const clearDraft = useCallback(() => {
    reqVerRef.current++;
    setOps([]);
    setPreview(null);
    setActionError(null);
  }, []);

  const runPreview = async () => {
    if (ops.length === 0) return;
    const ver = ++reqVerRef.current;
    const curTenant = tenant;
    const curDraftKey = draftKey;
    setPreviewing(true);
    setActionError(null);
    try {
      const body: Record<string, unknown> = {
        operations: ops,
        preview: true,
      };
      if (curTenant) body.tenant = curTenant;
      const res = await apiPost<{ data?: Record<string, unknown> }>(
        "/api/v1/ontology/edit",
        body
      );
      if (reqVerRef.current !== ver || tenantRef.current !== curTenant) return;
      const data = (res?.data ?? res) as Record<string, unknown>;
      const diagnostics = Array.isArray(data.diagnostics)
        ? (data.diagnostics as Diagnostic[])
        : [];
      const dependents = Array.isArray(data.dependents) ? data.dependents : [];
      setPreview({
        valid: Boolean(data.valid),
        base_version:
          typeof data.base_version === "number" ? data.base_version : null,
        diff:
          data.diff && typeof data.diff === "object"
            ? (data.diff as Record<string, unknown>)
            : undefined,
        diagnostics,
        dependents,
        dependents_truncated: Boolean(data.dependents_truncated),
        draftKey: curDraftKey,
      });
      if (data.valid) {
        onNotify("success", "Draft validated — ready to publish");
      } else {
        onNotify("error", "Draft has validation errors — review diagnostics below");
      }
    } catch (err) {
      if (reqVerRef.current !== ver || tenantRef.current !== curTenant) return;
      setPreview(null);
      setActionError(err instanceof Error ? err.message : "Preview failed");
    } finally {
      if (reqVerRef.current === ver && tenantRef.current === curTenant) {
        setPreviewing(false);
      }
    }
  };

  const canPublish =
    ops.length > 0 &&
    preview !== null &&
    preview.valid &&
    preview.draftKey === draftKey &&
    !publishing &&
    !previewing;

  const runPublish = async () => {
    if (!canPublish) return;
    const ver = ++reqVerRef.current;
    const curTenant = tenant;
    const curVersion = activeVersion;
    setPublishing(true);
    setActionError(null);
    try {
      const body: Record<string, unknown> = {
        operations: ops,
        preview: false,
      };
      if (curTenant) body.tenant = curTenant;
      if (rationale.trim()) body.rationale = rationale.trim();
      if (typeof curVersion === "number" && curVersion > 0) {
        body.expected_version = curVersion;
        body.expected_active_version = curVersion;
      }
      if (activeKoid) body.expected_active_koid = activeKoid;
      const res = await apiPost<{ data?: { version?: number } }>(
        "/api/v1/ontology/edit",
        body
      );
      if (reqVerRef.current !== ver || tenantRef.current !== curTenant) return;
      const nextVer = res?.data?.version;
      setOps([]);
      setPreview(null);
      setRationale("");
      onNotify(
        "success",
        nextVer !== undefined
          ? `Published ontology v${nextVer}`
          : "Published new ontology revision"
      );
      onPublished();
    } catch (err) {
      if (reqVerRef.current !== ver || tenantRef.current !== curTenant) return;
      setActionError(
        err instanceof Error
          ? `${err.message} — reload if the active ontology changed.`
          : "Publish failed"
      );
    } finally {
      if (
        reqVerRef.current === ver &&
        tenantRef.current === curTenant &&
        versionRef.current === curVersion
      ) {
        setPublishing(false);
      }
    }
  };

  const lowerFilter = filter.trim().toLowerCase();
  const visibleClasses = working.classes.filter(
    (c) => !lowerFilter || c.name.toLowerCase().includes(lowerFilter)
  );
  const visibleRels = working.rels.filter(
    (r) =>
      !lowerFilter ||
      r.name.toLowerCase().includes(lowerFilter) ||
      (r.domain ?? "").toLowerCase().includes(lowerFilter) ||
      (r.range ?? "").toLowerCase().includes(lowerFilter)
  );
  const visibleMappings = working.mappings.filter(
    (m) =>
      !lowerFilter ||
      m.physical_type.toLowerCase().includes(lowerFilter) ||
      m.class.toLowerCase().includes(lowerFilter) ||
      m.source.toLowerCase().includes(lowerFilter)
  );

  // Deterministic circular SVG layout for the visual schema map (capped at 14 nodes for clarity).
  const diagramNodes = working.classes.slice(0, 14);
  const cx = 250;
  const cy = 125;
  const rx = 185;
  const ry = 88;
  const nodePos = useMemo(() => {
    const map = new Map<string, { x: number; y: number }>();
    diagramNodes.forEach((c, i) => {
      const angle = (2 * Math.PI * i) / Math.max(diagramNodes.length, 1) - Math.PI / 2;
      map.set(c.name, {
        x: cx + rx * Math.cos(angle),
        y: cy + ry * Math.sin(angle),
      });
    });
    return map;
  }, [diagramNodes]);

  const knownSourceNames = useMemo(() => {
    const s = new Set<string>();
    for (const src of sources) s.add(src.name);
    for (const m of working.mappings) s.add(m.source);
    return Array.from(s).sort();
  }, [sources, working.mappings]);

  return (
    <div className="space-y-4">
      {/* Top lifecycle bar */}
      <div className="flex flex-wrap items-center justify-between gap-2 rounded-xl border border-[var(--border)] bg-[var(--surface)] px-3.5 py-2.5">
        <div className="flex flex-wrap items-center gap-2 text-xs">
          <span className="font-semibold text-[var(--text-strong)]">
            Guided Ontology Editor
          </span>
          <span className="rounded-full border border-[var(--border)] bg-[var(--bg)] px-2 py-0.5 font-mono text-[10px] text-[var(--muted)]">
            Base: {activeVersion ? `v${activeVersion}` : "none"}
            {activeSource ? ` · ${activeSource}` : ""}
          </span>
          <span
            className="rounded-full border border-[var(--border)] bg-[var(--bg)] px-2 py-0.5 text-[10px] text-[var(--muted)]"
            title="Classes with business definitions (used by Ask)"
          >
            {describedClassCount}/{working.classes.length} described
          </span>
          <span
            className="inline-flex items-center gap-1 rounded-full border border-[var(--accent)]/30 bg-[var(--accent)]/10 px-2 py-0.5 text-[10px] text-[var(--accent)]"
            title="Published/certified synonyms feeding Ask (GET /api/v1/ontology/context)"
          >
            <Sparkles className="h-2.5 w-2.5" />
            {aiAliasCount} AI synonym{aiAliasCount === 1 ? "" : "s"}
          </span>
          {sensitiveCount > 0 && (
            <span
              className="rounded-full border border-amber-500/35 bg-amber-500/10 px-2 py-0.5 text-[10px] text-amber-500"
              title="Classes tagged confidential, restricted, or PII"
            >
              {sensitiveCount} sensitive
            </span>
          )}
          {ops.length > 0 && (
            <span className="rounded-full border border-amber-500/40 bg-amber-500/10 px-2 py-0.5 text-[10px] font-semibold text-amber-500">
              {ops.length} pending edit{ops.length === 1 ? "" : "s"}
            </span>
          )}
        </div>
        <div className="flex flex-wrap items-center gap-2">
          <a
            href="#/ask"
            className="inline-flex items-center gap-1 rounded-md border border-[var(--border)] bg-[var(--bg)] px-2.5 py-1 text-xs text-[var(--text)] hover:border-[var(--accent)] hover:text-[var(--accent)]"
          >
            <Sparkles className="h-3 w-3" />
            Try in Ask
          </a>
          <input
            type="text"
            value={rationale}
            onChange={(e) => setRationale(e.target.value)}
            placeholder="Change rationale (for audit log)"
            className="w-52 rounded-md border border-[var(--border)] bg-[var(--bg)] px-2.5 py-1 text-xs text-[var(--text-strong)] placeholder:text-[var(--muted)]"
          />
          {ops.length > 0 && (
            <button
              type="button"
              onClick={clearDraft}
              className="inline-flex items-center gap-1 rounded-md border border-[var(--border)] bg-[var(--bg)] px-2.5 py-1 text-xs text-[var(--muted)] hover:text-[var(--text-strong)] cursor-pointer"
            >
              <Undo2 className="h-3.5 w-3.5" />
              Discard
            </button>
          )}
          <button
            type="button"
            disabled={ops.length === 0 || previewing}
            onClick={runPreview}
            className="inline-flex items-center gap-1.5 rounded-md border border-[var(--accent)]/40 bg-[var(--accent)]/10 px-3 py-1 text-xs font-semibold text-[var(--accent)] hover:bg-[var(--accent)]/20 disabled:opacity-45 cursor-pointer"
          >
            <Eye className="h-3.5 w-3.5" />
            {previewing ? "Validating..." : "Preview & Validate"}
          </button>
          <button
            type="button"
            disabled={!canPublish}
            onClick={runPublish}
            title={
              canPublish
                ? "Publish validated revision"
                : "Run Preview & Validate with zero errors before publishing"
            }
            className="inline-flex items-center gap-1.5 rounded-md bg-[var(--accent)] px-3 py-1 text-xs font-semibold text-[var(--on-accent)] hover:bg-[var(--accent-hover)] disabled:opacity-45 cursor-pointer"
          >
            <UploadCloud className="h-3.5 w-3.5" />
            {publishing ? "Publishing..." : "Publish Revision"}
          </button>
        </div>
      </div>

      {/* 3-Pane Workbench */}
      <div className="grid grid-cols-1 gap-4 lg:grid-cols-12">
        {/* Left pane: Tree */}
        <div className="rounded-xl border border-[var(--border)] bg-[var(--surface)] p-3 space-y-3 lg:col-span-3">
          <input
            type="search"
            value={filter}
            onChange={(e) => setFilter(e.target.value)}
            placeholder="Filter classes, links, maps..."
            className="w-full rounded-md border border-[var(--border)] bg-[var(--bg)] px-2.5 py-1.5 text-xs text-[var(--text-strong)] placeholder:text-[var(--muted)]"
          />

          {/* Classes */}
          <div className="space-y-1">
            <div className="flex items-center justify-between px-1">
              <span className="inline-flex items-center gap-1 text-[10px] font-semibold uppercase tracking-wider text-[var(--muted)]">
                <Boxes className="h-3 w-3" /> Classes ({working.classes.length})
              </span>
              <button
                type="button"
                onClick={() => setSelection({ kind: "class", name: "", isNew: true })}
                className="inline-flex items-center gap-0.5 text-[10px] font-semibold text-[var(--accent)] hover:underline cursor-pointer"
              >
                <Plus className="h-3 w-3" /> New
              </button>
            </div>
            <div className="max-h-44 overflow-auto space-y-0.5">
              {visibleClasses.map((c) => {
                const active =
                  selection?.kind === "class" && !selection.isNew && selection.name === c.name;
                const mapped = mappedClassNames.has(c.name);
                const missingPk = classesWithoutPK.has(c.name);
                return (
                  <button
                    key={c.name}
                    type="button"
                    onClick={() => setSelection({ kind: "class", name: c.name })}
                    className={`flex w-full items-center justify-between rounded-md px-2 py-1 text-left text-xs cursor-pointer ${
                      active
                        ? "bg-[var(--accent)]/15 text-[var(--text-strong)] font-semibold"
                        : "text-[var(--text)] hover:bg-[var(--surface-elevated)]"
                    }`}
                  >
                    <span className="truncate flex items-center gap-1.5">
                      <span
                        className={`h-1.5 w-1.5 shrink-0 rounded-full ${
                          missingPk
                            ? "bg-amber-500"
                            : mapped
                              ? "bg-emerald-500"
                              : "bg-[var(--muted)]/50"
                        }`}
                        title={
                          missingPk
                            ? "Mapped without primary key"
                            : mapped
                              ? "Mapped to source table"
                              : "Unmapped class"
                        }
                      />
                      {c.name}
                    </span>
                    <span className="text-[10px] text-[var(--muted)] font-mono">
                      {c.properties.length}p
                    </span>
                  </button>
                );
              })}
              {visibleClasses.length === 0 && (
                <div className="px-2 py-2 text-[11px] text-[var(--muted)]">
                  No classes yet.
                </div>
              )}
            </div>
          </div>

          {/* Relationships */}
          <div className="space-y-1 border-t border-[var(--border)]/70 pt-2">
            <div className="flex items-center justify-between px-1">
              <span className="inline-flex items-center gap-1 text-[10px] font-semibold uppercase tracking-wider text-[var(--muted)]">
                <Link2 className="h-3 w-3" /> Links ({working.rels.length})
              </span>
              <button
                type="button"
                onClick={() => setSelection({ kind: "relationship", name: "", isNew: true })}
                className="inline-flex items-center gap-0.5 text-[10px] font-semibold text-[var(--accent)] hover:underline cursor-pointer"
              >
                <Plus className="h-3 w-3" /> New
              </button>
            </div>
            <div className="max-h-36 overflow-auto space-y-0.5">
              {visibleRels.map((r) => {
                const key = `${r.domain ?? "*"}:${r.name}`;
                const active =
                  selection?.kind === "relationship" &&
                  !selection.isNew &&
                  selection.name === r.name &&
                  selection.domain === r.domain;
                return (
                  <button
                    key={key}
                    type="button"
                    onClick={() =>
                      setSelection({
                        kind: "relationship",
                        name: r.name,
                        domain: r.domain,
                      })
                    }
                    className={`flex w-full items-center justify-between rounded-md px-2 py-1 text-left text-xs cursor-pointer ${
                      active
                        ? "bg-[var(--accent)]/15 text-[var(--text-strong)] font-semibold"
                        : "text-[var(--text)] hover:bg-[var(--surface-elevated)]"
                    }`}
                  >
                    <span className="truncate">{r.name}</span>
                    <span className="text-[10px] text-[var(--muted)] font-mono">
                      {r.cardinality || "—"}
                    </span>
                  </button>
                );
              })}
              {visibleRels.length === 0 && (
                <div className="px-2 py-2 text-[11px] text-[var(--muted)]">
                  No links yet.
                </div>
              )}
            </div>
          </div>

          {/* Table Mappings */}
          <div className="space-y-1 border-t border-[var(--border)]/70 pt-2">
            <div className="flex items-center justify-between px-1">
              <span className="inline-flex items-center gap-1 text-[10px] font-semibold uppercase tracking-wider text-[var(--muted)]">
                <Table2 className="h-3 w-3" /> Table Maps ({working.mappings.length})
              </span>
              <button
                type="button"
                onClick={() =>
                  setSelection({
                    kind: "mapping",
                    source: knownSourceNames[0] ?? "",
                    physical_type: "",
                    isNew: true,
                  })
                }
                className="inline-flex items-center gap-0.5 text-[10px] font-semibold text-[var(--accent)] hover:underline cursor-pointer"
              >
                <Plus className="h-3 w-3" /> Map
              </button>
            </div>
            <div className="max-h-40 overflow-auto space-y-0.5">
              {visibleMappings.map((m) => {
                const active =
                  selection?.kind === "mapping" &&
                  !selection.isNew &&
                  selection.source === m.source &&
                  selection.physical_type === m.physical_type;
                return (
                  <button
                    key={`${m.source}.${m.physical_type}`}
                    type="button"
                    onClick={() =>
                      setSelection({
                        kind: "mapping",
                        source: m.source,
                        physical_type: m.physical_type,
                      })
                    }
                    className={`flex w-full items-center justify-between rounded-md px-2 py-1 text-left text-xs cursor-pointer ${
                      active
                        ? "bg-[var(--accent)]/15 text-[var(--text-strong)] font-semibold"
                        : "text-[var(--text)] hover:bg-[var(--surface-elevated)]"
                    }`}
                  >
                    <span className="truncate font-mono text-[11px]">
                      {m.physical_type}
                    </span>
                    {m.identity.length > 0 ? (
                      <KeyRound className="h-3 w-3 shrink-0 text-emerald-500" />
                    ) : (
                      <AlertTriangle className="h-3 w-3 shrink-0 text-amber-500" />
                    )}
                  </button>
                );
              })}
              {visibleMappings.length === 0 && (
                <div className="px-2 py-2 text-[11px] text-[var(--muted)]">
                  No table mappings yet.
                </div>
              )}
            </div>
          </div>

          {/* AI Terms & Aliases (feeds Ask / intelligence/context.rs) */}
          <div className="space-y-1 border-t border-[var(--border)]/70 pt-2">
            <div className="flex items-center justify-between px-1">
              <span className="inline-flex items-center gap-1 text-[10px] font-semibold uppercase tracking-wider text-[var(--muted)]">
                <Sparkles className="h-3 w-3 text-[var(--accent)]" /> AI Aliases ({workingTerms.length})
              </span>
              <button
                type="button"
                onClick={() => setSelection({ kind: "term", id: "", isNew: true })}
                className="inline-flex items-center gap-0.5 text-[10px] font-semibold text-[var(--accent)] hover:underline cursor-pointer"
              >
                <Plus className="h-3 w-3" /> New
              </button>
            </div>
            <div className="max-h-36 overflow-auto space-y-0.5">
              {workingTerms
                .filter(
                  (t) =>
                    !lowerFilter ||
                    t.label.toLowerCase().includes(lowerFilter) ||
                    t.class.toLowerCase().includes(lowerFilter) ||
                    t.aliases.some((a) => a.toLowerCase().includes(lowerFilter))
                )
                .map((t) => {
                  const active =
                    selection?.kind === "term" && !selection.isNew && selection.id === t.id;
                  const live = t.status === "published" || t.status === "certified";
                  return (
                    <button
                      key={t.id}
                      type="button"
                      onClick={() => setSelection({ kind: "term", id: t.id })}
                      className={`flex w-full items-center justify-between rounded-md px-2 py-1 text-left text-xs cursor-pointer ${
                        active
                          ? "bg-[var(--accent)]/15 text-[var(--text-strong)] font-semibold"
                          : "text-[var(--text)] hover:bg-[var(--surface-elevated)]"
                      }`}
                    >
                      <span className="truncate flex items-center gap-1.5">
                        <span
                          className={`h-1.5 w-1.5 shrink-0 rounded-full ${
                            live ? "bg-[var(--accent)]" : "bg-[var(--muted)]/50"
                          }`}
                          title={live ? "Active in Ask context" : `Status: ${t.status}`}
                        />
                        {t.label || t.id}
                      </span>
                      <span className="text-[10px] text-[var(--muted)] font-mono">
                        {t.aliases.length}a
                      </span>
                    </button>
                  );
                })}
              {workingTerms.length === 0 && (
                <div className="px-2 py-2 text-[11px] text-[var(--muted)]">
                  No AI synonyms yet.
                </div>
              )}
            </div>
          </div>
        </div>

        {/* Center + Right: Visual Schema Map + Inspector */}
        <div className="space-y-4 lg:col-span-9">
          {/* Interactive Visual Schema Map */}
          <div className="rounded-xl border border-[var(--border)] bg-[var(--surface)] p-3">
            <div className="mb-2 flex flex-wrap items-center justify-between gap-2">
              <span className="text-[11px] font-semibold uppercase tracking-wider text-[var(--muted)]">
                Visual Schema Map{" "}
                {working.classes.length > 14 && `(showing 14 of ${working.classes.length})`}
              </span>
              <div className="flex items-center gap-3 text-[10px] text-[var(--muted)]">
                <span className="inline-flex items-center gap-1">
                  <span className="h-2 w-2 rounded-full bg-emerald-500" /> Mapped + PK
                </span>
                <span className="inline-flex items-center gap-1">
                  <span className="h-2 w-2 rounded-full bg-amber-500" /> Missing PK
                </span>
                <span className="inline-flex items-center gap-1">
                  <span className="h-2 w-2 rounded-full bg-[var(--muted)]/50" /> Unmapped
                </span>
              </div>
            </div>
            {diagramNodes.length === 0 ? (
              <div className="flex h-32 items-center justify-center rounded-lg border border-dashed border-[var(--border)] text-xs text-[var(--muted)]">
                Click <strong className="mx-1 text-[var(--text)]">+ New</strong> class or{" "}
                <strong className="mx-1 text-[var(--text)]">+ Map</strong> table on the left to start modeling.
              </div>
            ) : (
              <svg
                viewBox="0 0 500 250"
                className="h-56 w-full rounded-lg border border-[var(--border)]/60 bg-[var(--bg)]"
              >
                <defs>
                  <marker
                    id="onto-arrow"
                    viewBox="0 0 10 10"
                    refX="8"
                    refY="5"
                    markerWidth="6"
                    markerHeight="6"
                    orient="auto-start-reverse"
                  >
                    <path d="M 0 0 L 10 5 L 0 10 z" fill="currentColor" className="text-[var(--muted)]" />
                  </marker>
                </defs>
                {/* Edges */}
                {working.rels.map((r, i) => {
                  const p1 = r.domain ? nodePos.get(r.domain) : undefined;
                  const p2 = r.range ? nodePos.get(r.range) : undefined;
                  if (!p1 || !p2) return null;
                  const mx = (p1.x + p2.x) / 2;
                  const my = (p1.y + p2.y) / 2;
                  return (
                    <g
                      key={`${r.domain}-${r.name}-${r.range}-${i}`}
                      onClick={() =>
                        setSelection({
                          kind: "relationship",
                          name: r.name,
                          domain: r.domain,
                        })
                      }
                      className="cursor-pointer"
                    >
                      <line
                        x1={p1.x}
                        y1={p1.y}
                        x2={p2.x}
                        y2={p2.y}
                        stroke="currentColor"
                        strokeWidth={1.3}
                        markerEnd="url(#onto-arrow)"
                        className="text-[var(--muted)]/70 hover:text-[var(--accent)]"
                      />
                      <text
                        x={mx}
                        y={my - 3}
                        textAnchor="middle"
                        fontSize={8.5}
                        fill="currentColor"
                        className="fill-[var(--muted)]"
                      >
                        {r.name}
                      </text>
                    </g>
                  );
                })}
                {/* Nodes */}
                {diagramNodes.map((c) => {
                  const pos = nodePos.get(c.name);
                  if (!pos) return null;
                  const active =
                    selection?.kind === "class" && !selection.isNew && selection.name === c.name;
                  const mapped = mappedClassNames.has(c.name);
                  const missingPk = classesWithoutPK.has(c.name);
                  const strokeClass = active
                    ? "stroke-[var(--accent)]"
                    : missingPk
                      ? "stroke-amber-500"
                      : mapped
                        ? "stroke-emerald-500"
                        : "stroke-[var(--border)]";
                  return (
                    <g
                      key={c.name}
                      onClick={() => setSelection({ kind: "class", name: c.name })}
                      className="cursor-pointer"
                    >
                      <rect
                        x={pos.x - 46}
                        y={pos.y - 14}
                        width={92}
                        height={28}
                        rx={7}
                        strokeWidth={active ? 2 : 1.3}
                        className={`fill-[var(--surface)] ${strokeClass}`}
                      />
                      <text
                        x={pos.x}
                        y={pos.y + 3.5}
                        textAnchor="middle"
                        fontSize={10}
                        fontWeight={600}
                        className="fill-[var(--text-strong)]"
                      >
                        {c.name.length > 13 ? `${c.name.slice(0, 12)}…` : c.name}
                      </text>
                    </g>
                  );
                })}
              </svg>
            )}
          </div>

          {/* Context Inspector Form */}
          <div className="rounded-xl border border-[var(--border)] bg-[var(--surface)] p-4">
            {!selection && (
              <div className="flex flex-wrap items-center justify-between gap-2 text-xs text-[var(--muted)]">
                <span>
                  Select a class, link, or table mapping from the left tree or visual map to edit its schema, primary keys, and column mappings.
                </span>
                <div className="flex gap-2">
                  <button
                    type="button"
                    onClick={() => setSelection({ kind: "class", name: "", isNew: true })}
                    className="inline-flex items-center gap-1 rounded-md border border-[var(--border)] bg-[var(--bg)] px-2.5 py-1 text-xs font-medium text-[var(--text-strong)] hover:border-[var(--accent)] cursor-pointer"
                  >
                    <Plus className="h-3.5 w-3.5" /> New Class
                  </button>
                  <button
                    type="button"
                    onClick={() =>
                      setSelection({
                        kind: "mapping",
                        source: knownSourceNames[0] ?? "",
                        physical_type: "",
                        isNew: true,
                      })
                    }
                    className="inline-flex items-center gap-1 rounded-md border border-[var(--border)] bg-[var(--bg)] px-2.5 py-1 text-xs font-medium text-[var(--text-strong)] hover:border-[var(--accent)] cursor-pointer"
                  >
                    <Table2 className="h-3.5 w-3.5" /> Map Table
                  </button>
                </div>
              </div>
            )}

            {selection?.kind === "class" && (
              <ClassInspector
                key={`cls-${selection.isNew ? "new" : selection.name}`}
                isNew={Boolean(selection.isNew)}
                initial={
                  selection.isNew
                    ? { name: "", properties: [] }
                    : working.classes.find((c) => c.name === selection.name) ?? {
                        name: selection.name,
                        properties: [],
                      }
                }
                allClassNames={working.classes.map((c) => c.name)}
                onStage={(op, selectName, propertyTypes) => {
                  if (op.op === "upsert_class" && Array.isArray(op.properties)) {
                    const known = new Set(basePropertyNames);
                    for (const queued of ops) {
                      if (queued.op === "upsert_property" && typeof queued.name === "string") {
                        known.add(queued.name);
                      }
                    }
                    for (const propName of op.properties) {
                      if (typeof propName === "string" && propName && !known.has(propName)) {
                        known.add(propName);
                        const vt = propertyTypes?.[propName] ?? "Text";
                        queueOp({ op: "upsert_property", name: propName, value_type: vt });
                      }
                    }
                  }
                  queueOp(op);
                  if (selectName) setSelection({ kind: "class", name: selectName });
                }}
                onRemove={(name) => {
                  queueOp({ op: "remove_class", name });
                  setSelection(null);
                }}
              />
            )}

            {selection?.kind === "relationship" && (
              <RelationshipInspector
                key={`rel-${selection.isNew ? "new" : `${selection.domain ?? ""}:${selection.name}`}`}
                isNew={Boolean(selection.isNew)}
                initial={
                  selection.isNew
                    ? { name: "" }
                    : working.rels.find(
                        (r) =>
                          r.name === selection.name && r.domain === selection.domain
                      ) ?? { name: selection.name, domain: selection.domain }
                }
                allClassNames={working.classes.map((c) => c.name)}
                onStage={(op, nextSel) => {
                  queueOp(op);
                  setSelection(nextSel);
                }}
                onRemove={(name, domain) => {
                  const op: EditOp = { op: "remove_relationship", name };
                  if (domain) op.domain = domain;
                  queueOp(op);
                  setSelection(null);
                }}
              />
            )}

            {selection?.kind === "mapping" && (
              <MappingInspector
                key={`map-${selection.isNew ? "new" : `${selection.source}:${selection.physical_type}`}`}
                isNew={Boolean(selection.isNew)}
                initial={
                  selection.isNew
                    ? {
                        source: selection.source,
                        physical_type: "",
                        class: working.classes[0]?.name ?? "",
                        identity: [],
                        property_map: {},
                      }
                    : working.mappings.find(
                        (m) =>
                          m.source === selection.source &&
                          m.physical_type === selection.physical_type
                      ) ?? {
                        source: selection.source,
                        physical_type: selection.physical_type,
                        class: "",
                        identity: [],
                        property_map: {},
                      }
                }
                sourceNames={knownSourceNames}
                sources={sources}
                allClassNames={working.classes.map((c) => c.name)}
                allClasses={working.classes}
                onStage={(op, nextSel) => {
                  queueOp(op);
                  setSelection(nextSel);
                }}
                onRemove={(source, physical_type) => {
                  queueOp({ op: "remove_mapping", source, physical_type });
                  setSelection(null);
                }}
              />
            )}
            {selection?.kind === "term" && (
              <TermInspector
                key={`term-${selection.isNew ? "new" : selection.id}`}
                isNew={Boolean(selection.isNew)}
                initial={
                  selection.isNew
                    ? {
                        id: "",
                        label: "",
                        class: working.classes[0]?.name ?? "",
                        aliases: [],
                        status: "published",
                      }
                    : workingTerms.find((t) => t.id === selection.id) ?? {
                        id: selection.id,
                        label: "",
                        class: working.classes[0]?.name ?? "",
                        aliases: [],
                        status: "published",
                      }
                }
                allClassNames={working.classes.map((c) => c.name)}
                onStage={(op, nextId) => {
                  queueOp(op);
                  setSelection({ kind: "term", id: nextId });
                }}
                onRemove={(id) => {
                  queueOp({ op: "remove_term", id });
                  setSelection(null);
                }}
              />
            )}
          </div>

          {/* Pending Draft Queue + Preview Diagnostics */}
          {(ops.length > 0 || actionError || preview) && (
            <div className="rounded-xl border border-[var(--border)] bg-[var(--surface)] p-4 space-y-3">
              {ops.length > 0 && (
                <div className="space-y-1.5">
                  <div className="text-[11px] font-semibold uppercase tracking-wider text-[var(--muted)]">
                    Queued Draft Operations ({ops.length})
                  </div>
                  <div className="flex flex-wrap gap-1.5">
                    {ops.map((op, i) => (
                      <span
                        key={`${op.op}-${i}`}
                        className="inline-flex items-center gap-1 rounded-full border border-[var(--border)] bg-[var(--bg)] px-2.5 py-0.5 font-mono text-[11px] text-[var(--text-strong)]"
                      >
                        {summarizeOp(op)}
                        <button
                          type="button"
                          onClick={() => removeQueuedOp(i)}
                          aria-label={`Remove queued operation ${i + 1}`}
                          className="text-[var(--muted)] hover:text-red-500 cursor-pointer"
                        >
                          <X className="h-3 w-3" />
                        </button>
                      </span>
                    ))}
                  </div>
                </div>
              )}

              {actionError && (
                <div className="flex items-start gap-2 rounded-lg border border-red-500/30 bg-red-500/10 p-3 text-xs text-red-500">
                  <AlertCircle className="mt-0.5 h-4 w-4 shrink-0" />
                  <span>{actionError}</span>
                </div>
              )}

              {preview && (
                <div
                  className={`rounded-lg border p-3 text-xs space-y-2 ${
                    preview.valid
                      ? "border-emerald-500/35 bg-emerald-500/10"
                      : "border-red-500/35 bg-red-500/10"
                  }`}
                >
                  <div className="flex flex-wrap items-center justify-between gap-2">
                    <span className="inline-flex items-center gap-1.5 font-semibold text-[var(--text-strong)]">
                      {preview.valid ? (
                        <CheckCircle2 className="h-4 w-4 text-emerald-500" />
                      ) : (
                        <AlertCircle className="h-4 w-4 text-red-500" />
                      )}
                      {preview.valid
                        ? "Validation passed — ready to publish"
                        : "Validation failed — fix errors before publishing"}
                    </span>
                    <span className="font-mono text-[10px] text-[var(--muted)]">
                      {countDiffChanges(preview.diff)} diff item(s) ·{" "}
                      {preview.dependents.length} dependent(s)
                      {preview.dependents_truncated ? "+" : ""}
                    </span>
                  </div>
                  {(() => {
                    const changes = Array.isArray(preview.diff?.changes)
                      ? (preview.diff?.changes as Record<string, unknown>[])
                      : [];
                    if (changes.length === 0) return null;
                    return (
                      <div className="rounded-md border border-[var(--border)]/70 bg-[var(--bg)]/80 p-2 space-y-1 max-h-48 overflow-auto">
                        <div className="text-[10px] font-semibold uppercase tracking-wider text-[var(--muted)]">
                          Structural Diff ({changes.length})
                          {typeof preview.diff?.level === "string" && (
                            <span className="ml-2 rounded bg-[var(--surface)] px-1.5 py-0.5 font-mono text-[9px] text-[var(--text-strong)]">
                              impact: {preview.diff.level}
                            </span>
                          )}
                        </div>
                        <ul className="space-y-0.5">
                          {changes.slice(0, 40).map((ch, i) => {
                            const kind = String(ch.kind ?? "changed");
                            const badgeCls =
                              kind === "added"
                                ? "bg-emerald-500/20 text-emerald-600 dark:text-emerald-400"
                                : kind === "removed"
                                  ? "bg-red-500/20 text-red-500"
                                  : "bg-amber-500/20 text-amber-600 dark:text-amber-400";
                            const sym = kind === "added" ? "+" : kind === "removed" ? "−" : "~";
                            const fields = Array.isArray(ch.fields)
                              ? (ch.fields as string[]).join(", ")
                              : "";
                            return (
                              <li
                                key={i}
                                className="flex flex-wrap items-center gap-1.5 font-mono text-[10px]"
                              >
                                <span className={`rounded px-1 font-bold ${badgeCls}`}>
                                  {sym} {kind}
                                </span>
                                <span className="text-[var(--muted)]">
                                  {String(ch.section ?? "")}:
                                </span>
                                <span className="text-[var(--text-strong)] font-semibold">
                                  {String(ch.element ?? "")}
                                </span>
                                {fields && (
                                  <span className="text-[var(--muted)]">[{fields}]</span>
                                )}
                              </li>
                            );
                          })}
                          {changes.length > 40 && (
                            <li className="text-[10px] text-[var(--muted)]">
                              … and {changes.length - 40} more change(s)
                            </li>
                          )}
                        </ul>
                      </div>
                    );
                  })()}
                  {preview.diagnostics.length > 0 && (
                    <ul className="space-y-1">
                      {preview.diagnostics.map((d, i) => (
                        <li
                          key={i}
                          className="flex items-start gap-1.5 text-[11px] text-[var(--text)]"
                        >
                          <span
                            className={`rounded px-1 font-mono text-[9px] uppercase ${
                              d.severity === "error"
                                ? "bg-red-500/20 text-red-500"
                                : "bg-amber-500/20 text-amber-500"
                            }`}
                          >
                            {d.severity || "info"}
                          </span>
                          <span className="font-mono text-[var(--muted)]">
                            {d.element || d.section || d.code}:
                          </span>
                          <span>{d.message}</span>
                        </li>
                      ))}
                    </ul>
                  )}
                </div>
              )}
            </div>
          )}
        </div>
      </div>
    </div>
  );
}

function ClassInspector({
  isNew,
  initial,
  allClassNames,
  onStage,
  onRemove,
}: {
  isNew: boolean;
  initial: ClassItem;
  allClassNames: string[];
  onStage: (op: EditOp, selectName?: string, propertyTypes?: Record<string, string>) => void;
  onRemove: (name: string) => void;
}) {
  const [name, setName] = useState(initial.name);
  const [parent, setParent] = useState(initial.parent ?? "");
  const [description, setDescription] = useState(initial.description ?? "");
  const [domain, setDomain] = useState(initial.domain ?? "");
  const [classification, setClassification] = useState(initial.classification ?? "");
  const [sensitivity, setSensitivity] = useState(initial.sensitivity ?? "");
  const [props, setProps] = useState<string[]>(initial.properties);
  const [propTypes, setPropTypes] = useState<Record<string, string>>({});
  const [newProp, setNewProp] = useState("");
  const [newPropType, setNewPropType] = useState("Text");
  const [renameTo, setRenameTo] = useState("");

  const addProp = () => {
    const trimmed = newProp.trim();
    if (!trimmed || props.includes(trimmed)) return;
    setProps([...props, trimmed]);
    setPropTypes((prev) => ({ ...prev, [trimmed]: newPropType }));
    setNewProp("");
  };

  const stageSave = () => {
    const trimmed = name.trim();
    if (!trimmed) return;
    const op: EditOp = {
      op: "upsert_class",
      name: trimmed,
      properties: props,
      parent: parent || null,
      description: description.trim() || null,
      domain: domain.trim() || null,
      classification: classification.trim() || null,
      sensitivity: sensitivity || null,
    };
    onStage(op, trimmed, propTypes);
  };

  return (
    <div className="space-y-3">
      <div className="flex flex-wrap items-center justify-between gap-2">
        <h4 className="inline-flex items-center gap-1.5 text-sm font-semibold text-[var(--text-strong)]">
          <Boxes className="h-4 w-4 text-[var(--accent)]" />
          {isNew ? "New Class" : `Class: ${initial.name}`}
        </h4>
        <div className="flex gap-2">
          {!isNew && (
            <button
              type="button"
              onClick={() => onRemove(initial.name)}
              className="inline-flex items-center gap-1 rounded-md border border-red-500/30 px-2.5 py-1 text-xs text-red-500 hover:bg-red-500/10 cursor-pointer"
            >
              <Trash2 className="h-3.5 w-3.5" /> Remove
            </button>
          )}
          <button
            type="button"
            disabled={!name.trim()}
            onClick={stageSave}
            className="inline-flex items-center gap-1 rounded-md bg-[var(--accent)] px-3 py-1 text-xs font-semibold text-[var(--on-accent)] hover:bg-[var(--accent-hover)] disabled:opacity-45 cursor-pointer"
          >
            <Plus className="h-3.5 w-3.5" /> Stage Class Edit
          </button>
        </div>
      </div>

      <div className="grid grid-cols-1 gap-3 sm:grid-cols-3 text-xs">
        <label className="space-y-1">
          <span className="font-medium text-[var(--text)]">Class Name</span>
          <input
            type="text"
            value={name}
            disabled={!isNew}
            onChange={(e) => setName(e.target.value)}
            placeholder="e.g. Customer"
            className="block w-full rounded-md border border-[var(--border)] bg-[var(--bg)] px-2.5 py-1.5 font-mono text-xs text-[var(--text-strong)] disabled:opacity-60"
          />
        </label>
        <label className="space-y-1">
          <span className="font-medium text-[var(--text)]">Parent Class</span>
          <select
            value={parent}
            onChange={(e) => setParent(e.target.value)}
            className="block w-full rounded-md border border-[var(--border)] bg-[var(--bg)] px-2.5 py-1.5 text-xs text-[var(--text-strong)]"
          >
            <option value="">None (top-level)</option>
            {allClassNames
              .filter((c) => c !== initial.name)
              .map((c) => (
                <option key={c} value={c}>
                  {c}
                </option>
              ))}
          </select>
        </label>
        <label className="space-y-1">
          <span className="font-medium text-[var(--text)]">Sensitivity</span>
          <select
            value={sensitivity}
            onChange={(e) => setSensitivity(e.target.value)}
            className="block w-full rounded-md border border-[var(--border)] bg-[var(--bg)] px-2.5 py-1.5 text-xs text-[var(--text-strong)]"
          >
            {SENSITIVITY_OPTIONS.map((s) => (
              <option key={s} value={s}>
                {s || "Unspecified"}
              </option>
            ))}
          </select>
        </label>
        <label className="space-y-1 sm:col-span-2">
          <span className="font-medium text-[var(--text)]">Description</span>
          <input
            type="text"
            value={description}
            onChange={(e) => setDescription(e.target.value)}
            placeholder="Business meaning of this entity..."
            className="block w-full rounded-md border border-[var(--border)] bg-[var(--bg)] px-2.5 py-1.5 text-xs text-[var(--text-strong)]"
          />
        </label>
        <label className="space-y-1">
          <span className="font-medium text-[var(--text)]">Domain</span>
          <input
            type="text"
            value={domain}
            onChange={(e) => setDomain(e.target.value)}
            placeholder="e.g. billing"
            className="block w-full rounded-md border border-[var(--border)] bg-[var(--bg)] px-2.5 py-1.5 text-xs text-[var(--text-strong)]"
          />
        </label>
      </div>

      {/* Properties chip editor */}
      <div className="space-y-1.5 text-xs">
        <span className="font-medium text-[var(--text)]">Declared Properties</span>
        <div className="flex flex-wrap gap-1.5">
          {props.map((p) => (
            <span
              key={p}
              className="inline-flex items-center gap-1 rounded-full border border-[var(--border)] bg-[var(--bg)] px-2.5 py-0.5 font-mono text-[11px] text-[var(--text-strong)]"
            >
              {p}
              <button
                type="button"
                onClick={() => setProps(props.filter((x) => x !== p))}
                className="text-[var(--muted)] hover:text-red-500 cursor-pointer"
              >
                <X className="h-3 w-3" />
              </button>
            </span>
          ))}
          <div className="inline-flex items-center gap-1">
            <input
              type="text"
              value={newProp}
              onChange={(e) => setNewProp(e.target.value)}
              onKeyDown={(e) => {
                if (e.key === "Enter") {
                  e.preventDefault();
                  addProp();
                }
              }}
              placeholder="Add property..."
              className="w-32 rounded-md border border-[var(--border)] bg-[var(--bg)] px-2 py-0.5 font-mono text-[11px] text-[var(--text-strong)]"
            />
            <select
              aria-label="Property type"
              value={newPropType}
              onChange={(e) => setNewPropType(e.target.value)}
              className="rounded-md border border-[var(--border)] bg-[var(--bg)] px-1.5 py-0.5 text-[11px] text-[var(--text-strong)]"
            >
              <option value="Text">Text</option>
              <option value="Int">Int</option>
              <option value="Float">Float</option>
              <option value="Bool">Bool</option>
            </select>
            <button
              type="button"
              onClick={addProp}
              className="rounded-md border border-[var(--border)] px-2 py-0.5 text-[11px] text-[var(--accent)] hover:bg-[var(--accent)]/10 cursor-pointer"
            >
              Add
            </button>
          </div>
        </div>
      </div>

      {/* Rename shortcut */}
      {!isNew && (
        <div className="flex flex-wrap items-center gap-2 border-t border-[var(--border)]/70 pt-2.5 text-xs">
          <Edit3 className="h-3.5 w-3.5 text-[var(--muted)]" />
          <span className="text-[var(--muted)]">Rename (updates mappings &amp; links):</span>
          <input
            type="text"
            value={renameTo}
            onChange={(e) => setRenameTo(e.target.value)}
            placeholder="New class name"
            className="w-40 rounded-md border border-[var(--border)] bg-[var(--bg)] px-2 py-1 font-mono text-[11px] text-[var(--text-strong)]"
          />
          <button
            type="button"
            disabled={!renameTo.trim() || renameTo.trim() === initial.name}
            onClick={() => {
              const target = renameTo.trim();
              if (!target) return;
              onStage({ op: "rename_class", from: initial.name, to: target }, target);
              setRenameTo("");
            }}
            className="rounded-md border border-[var(--border)] px-2.5 py-1 text-[11px] font-medium text-[var(--text-strong)] hover:border-[var(--accent)] disabled:opacity-45 cursor-pointer"
          >
            Stage Rename
          </button>
        </div>
      )}

      {/* Optional classification */}
      <div className="text-xs">
        <label className="inline-flex items-center gap-2 text-[var(--muted)]">
          Classification:
          <input
            type="text"
            value={classification}
            onChange={(e) => setClassification(e.target.value)}
            placeholder="e.g. pii, financial"
            className="w-44 rounded-md border border-[var(--border)] bg-[var(--bg)] px-2 py-0.5 text-[11px] text-[var(--text-strong)]"
          />
        </label>
      </div>
    </div>
  );
}

function RelationshipInspector({
  isNew,
  initial,
  allClassNames,
  onStage,
  onRemove,
}: {
  isNew: boolean;
  initial: RelItem;
  allClassNames: string[];
  onStage: (op: EditOp, nextSel: Selection) => void;
  onRemove: (name: string, domain?: string) => void;
}) {
  const [name, setName] = useState(initial.name);
  const [domain, setDomain] = useState(initial.domain ?? allClassNames[0] ?? "");
  const [range, setRange] = useState(initial.range ?? allClassNames[0] ?? "");
  const [cardinality, setCardinality] = useState(initial.cardinality ?? "1:N");
  const [maxCount, setMaxCount] = useState(
    initial.max_count != null ? String(initial.max_count) : ""
  );
  const [dangling, setDangling] = useState(initial.dangling_policy ?? "");

  const stage = () => {
    const trimmed = name.trim();
    if (!trimmed) return;
    const op: EditOp = {
      op: "upsert_relationship",
      name: trimmed,
      domain: domain || null,
      range: range || null,
      cardinality: cardinality || null,
      dangling_policy: dangling || null,
    };
    if (maxCount.trim() !== "") {
      const n = Number(maxCount);
      if (Number.isInteger(n) && n >= 0) op.max_count = n;
    }
    onStage(op, {
      kind: "relationship",
      name: trimmed,
      domain: domain || undefined,
    });
  };

  return (
    <div className="space-y-3">
      <div className="flex flex-wrap items-center justify-between gap-2">
        <h4 className="inline-flex items-center gap-1.5 text-sm font-semibold text-[var(--text-strong)]">
          <Link2 className="h-4 w-4 text-[var(--accent)]" />
          {isNew ? "New Relationship Link" : `Link: ${initial.name}`}
        </h4>
        <div className="flex gap-2">
          {!isNew && (
            <button
              type="button"
              onClick={() => onRemove(initial.name, initial.domain)}
              className="inline-flex items-center gap-1 rounded-md border border-red-500/30 px-2.5 py-1 text-xs text-red-500 hover:bg-red-500/10 cursor-pointer"
            >
              <Trash2 className="h-3.5 w-3.5" /> Remove
            </button>
          )}
          <button
            type="button"
            disabled={!name.trim()}
            onClick={stage}
            className="inline-flex items-center gap-1 rounded-md bg-[var(--accent)] px-3 py-1 text-xs font-semibold text-[var(--on-accent)] hover:bg-[var(--accent-hover)] disabled:opacity-45 cursor-pointer"
          >
            <Plus className="h-3.5 w-3.5" /> Stage Link Edit
          </button>
        </div>
      </div>

      <div className="grid grid-cols-1 gap-3 sm:grid-cols-3 text-xs">
        <label className="space-y-1">
          <span className="font-medium text-[var(--text)]">Link Name</span>
          <input
            type="text"
            value={name}
            onChange={(e) => setName(e.target.value)}
            placeholder="e.g. placed_by"
            className="block w-full rounded-md border border-[var(--border)] bg-[var(--bg)] px-2.5 py-1.5 font-mono text-xs text-[var(--text-strong)]"
          />
        </label>
        <label className="space-y-1">
          <span className="font-medium text-[var(--text)]">From Class (Domain)</span>
          <select
            value={domain}
            onChange={(e) => setDomain(e.target.value)}
            className="block w-full rounded-md border border-[var(--border)] bg-[var(--bg)] px-2.5 py-1.5 text-xs text-[var(--text-strong)]"
          >
            <option value="">Any class</option>
            {allClassNames.map((c) => (
              <option key={c} value={c}>
                {c}
              </option>
            ))}
          </select>
        </label>
        <label className="space-y-1">
          <span className="font-medium text-[var(--text)]">To Class (Range)</span>
          <select
            value={range}
            onChange={(e) => setRange(e.target.value)}
            className="block w-full rounded-md border border-[var(--border)] bg-[var(--bg)] px-2.5 py-1.5 text-xs text-[var(--text-strong)]"
          >
            <option value="">Any class</option>
            {allClassNames.map((c) => (
              <option key={c} value={c}>
                {c}
              </option>
            ))}
          </select>
        </label>
        <label className="space-y-1">
          <span className="font-medium text-[var(--text)]">Cardinality</span>
          <select
            value={cardinality}
            onChange={(e) => setCardinality(e.target.value)}
            className="block w-full rounded-md border border-[var(--border)] bg-[var(--bg)] px-2.5 py-1.5 text-xs text-[var(--text-strong)]"
          >
            {CARDINALITY_OPTIONS.map((c) => (
              <option key={c} value={c}>
                {c || "Unspecified"}
              </option>
            ))}
          </select>
        </label>
        <label className="space-y-1">
          <span className="font-medium text-[var(--text)]">Max Count (opt.)</span>
          <input
            type="number"
            min={0}
            value={maxCount}
            onChange={(e) => setMaxCount(e.target.value)}
            placeholder="unlimited"
            className="block w-full rounded-md border border-[var(--border)] bg-[var(--bg)] px-2.5 py-1.5 font-mono text-xs text-[var(--text-strong)]"
          />
        </label>
        <label className="space-y-1">
          <span className="font-medium text-[var(--text)]">Dangling Policy</span>
          <select
            value={dangling}
            onChange={(e) => setDangling(e.target.value)}
            className="block w-full rounded-md border border-[var(--border)] bg-[var(--bg)] px-2.5 py-1.5 text-xs text-[var(--text-strong)]"
          >
            {DANGLING_OPTIONS.map((d) => (
              <option key={d} value={d}>
                {d || "Default"}
              </option>
            ))}
          </select>
        </label>
      </div>
    </div>
  );
}

function MappingInspector({
  isNew,
  initial,
  sourceNames,
  sources,
  allClassNames,
  allClasses,
  onStage,
  onRemove,
}: {
  isNew: boolean;
  initial: MappingItem;
  sourceNames: string[];
  sources: SourceSummary[];
  allClassNames: string[];
  allClasses: ClassItem[];
  onStage: (op: EditOp, nextSel: Selection) => void;
  onRemove: (source: string, physical_type: string) => void;
}) {
  const [source, setSource] = useState(initial.source);
  const [physicalType, setPhysicalType] = useState(initial.physical_type);
  const [targetClass, setTargetClass] = useState(initial.class);
  const [identity, setIdentity] = useState<string[]>(initial.identity);
  const [newKey, setNewKey] = useState("");
  const [propRows, setPropRows] = useState<{ col: string; prop: string }[]>(() =>
    Object.entries(initial.property_map).map(([col, prop]) => ({ col, prop }))
  );
  const [storage, setStorage] = useState(initial.storage ?? "");
  const [sensitivity, setSensitivity] = useState(initial.sensitivity ?? "");
  const [authority, setAuthority] = useState(initial.authority ?? "");

  const sourceTables = useMemo(() => {
    const match = sources.find((s) => s.name === source);
    return match?.tables ?? [];
  }, [sources, source]);

  const targetClassProps = useMemo(
    () => allClasses.find((c) => c.name === targetClass)?.properties ?? [],
    [allClasses, targetClass]
  );

  const toggleIdentity = (col: string) => {
    setIdentity((prev) =>
      prev.includes(col) ? prev.filter((x) => x !== col) : [...prev, col]
    );
  };

  const addIdentityKey = () => {
    const k = newKey.trim();
    if (!k || identity.includes(k)) return;
    setIdentity([...identity, k]);
    setNewKey("");
  };

  const stage = () => {
    const s = source.trim();
    const p = physicalType.trim();
    const cls = targetClass.trim();
    if (!s || !p || !cls) return;
    const property_map: Record<string, string> = {};
    for (const r of propRows) {
      const col = r.col.trim();
      const prop = r.prop.trim();
      if (col && prop) property_map[col] = prop;
    }
    const op: EditOp = {
      op: "upsert_mapping",
      source: s,
      physical_type: p,
      class: cls,
      identity,
      property_map,
    };
    if (storage) op.storage = storage;
    if (sensitivity) op.sensitivity = sensitivity;
    if (authority.trim()) op.authority = authority.trim();
    onStage(op, { kind: "mapping", source: s, physical_type: p });
  };

  // Candidate columns to toggle as Primary Key: existing identity + mapped physical columns + class props
  const pkCandidates = useMemo(() => {
    const set = new Set<string>([...identity]);
    for (const r of propRows) if (r.col.trim()) set.add(r.col.trim());
    for (const p of targetClassProps) set.add(p);
    return Array.from(set);
  }, [identity, propRows, targetClassProps]);

  return (
    <div className="space-y-3">
      <div className="flex flex-wrap items-center justify-between gap-2">
        <h4 className="inline-flex items-center gap-1.5 text-sm font-semibold text-[var(--text-strong)]">
          <Table2 className="h-4 w-4 text-[var(--accent)]" />
          {isNew
            ? "Map Source Table → Ontology Class"
            : `Mapping: ${initial.source}.${initial.physical_type}`}
        </h4>
        <div className="flex gap-2">
          {!isNew && (
            <button
              type="button"
              onClick={() => onRemove(initial.source, initial.physical_type)}
              className="inline-flex items-center gap-1 rounded-md border border-red-500/30 px-2.5 py-1 text-xs text-red-500 hover:bg-red-500/10 cursor-pointer"
            >
              <Trash2 className="h-3.5 w-3.5" /> Remove
            </button>
          )}
          <button
            type="button"
            disabled={!source.trim() || !physicalType.trim() || !targetClass.trim()}
            onClick={stage}
            className="inline-flex items-center gap-1 rounded-md bg-[var(--accent)] px-3 py-1 text-xs font-semibold text-[var(--on-accent)] hover:bg-[var(--accent-hover)] disabled:opacity-45 cursor-pointer"
          >
            <Plus className="h-3.5 w-3.5" /> Stage Mapping
          </button>
        </div>
      </div>

      <div className="grid grid-cols-1 gap-3 sm:grid-cols-3 text-xs">
        <label className="space-y-1">
          <span className="font-medium text-[var(--text)]">Source</span>
          <input
            type="text"
            list="onto-editor-sources"
            value={source}
            onChange={(e) => setSource(e.target.value)}
            placeholder="e.g. split_orders"
            className="block w-full rounded-md border border-[var(--border)] bg-[var(--bg)] px-2.5 py-1.5 font-mono text-xs text-[var(--text-strong)]"
          />
          <datalist id="onto-editor-sources">
            {sourceNames.map((s) => (
              <option key={s} value={s} />
            ))}
          </datalist>
        </label>
        <label className="space-y-1">
          <span className="font-medium text-[var(--text)]">Physical Table / Type</span>
          <input
            type="text"
            list="onto-editor-tables"
            value={physicalType}
            onChange={(e) => setPhysicalType(e.target.value)}
            placeholder="e.g. Invoice"
            className="block w-full rounded-md border border-[var(--border)] bg-[var(--bg)] px-2.5 py-1.5 font-mono text-xs text-[var(--text-strong)]"
          />
          <datalist id="onto-editor-tables">
            {sourceTables.map((t) => (
              <option key={t} value={t} />
            ))}
          </datalist>
        </label>
        <label className="space-y-1">
          <span className="font-medium text-[var(--text)]">Canonical Class</span>
          <select
            value={targetClass}
            onChange={(e) => setTargetClass(e.target.value)}
            className="block w-full rounded-md border border-[var(--border)] bg-[var(--bg)] px-2.5 py-1.5 text-xs text-[var(--text-strong)]"
          >
            <option value="">Select class...</option>
            {allClassNames.map((c) => (
              <option key={c} value={c}>
                {c}
              </option>
            ))}
          </select>
        </label>
      </div>

      {/* Primary Key / Identity Column Picker */}
      <div className="rounded-lg border border-[var(--border)] bg-[var(--bg)] p-3 space-y-2 text-xs">
        <div className="flex items-center gap-1.5 font-medium text-[var(--text-strong)]">
          <KeyRound className="h-3.5 w-3.5 text-emerald-500" />
          Primary Key / Identity Columns
          {identity.length === 0 && (
            <span className="ml-1 rounded bg-amber-500/15 px-1.5 py-0.5 text-[10px] text-amber-500">
              Select at least 1 key
            </span>
          )}
        </div>
        <div className="flex flex-wrap gap-1.5">
          {pkCandidates.map((col) => {
            const selected = identity.includes(col);
            return (
              <button
                key={col}
                type="button"
                onClick={() => toggleIdentity(col)}
                className={`rounded-full border px-2.5 py-0.5 font-mono text-[11px] cursor-pointer ${
                  selected
                    ? "border-emerald-500/60 bg-emerald-500/15 text-emerald-600 dark:text-emerald-400 font-semibold"
                    : "border-[var(--border)] bg-[var(--surface)] text-[var(--muted)] hover:text-[var(--text-strong)]"
                }`}
              >
                {selected ? "✓ " : ""}
                {col}
              </button>
            );
          })}
          <div className="inline-flex items-center gap-1">
            <input
              type="text"
              value={newKey}
              onChange={(e) => setNewKey(e.target.value)}
              onKeyDown={(e) => {
                if (e.key === "Enter") {
                  e.preventDefault();
                  addIdentityKey();
                }
              }}
              placeholder="Add PK col..."
              className="w-28 rounded-md border border-[var(--border)] bg-[var(--surface)] px-2 py-0.5 font-mono text-[11px] text-[var(--text-strong)]"
            />
            <button
              type="button"
              onClick={addIdentityKey}
              className="rounded-md border border-[var(--border)] px-2 py-0.5 text-[11px] text-[var(--accent)] hover:bg-[var(--accent)]/10 cursor-pointer"
            >
              Add
            </button>
          </div>
        </div>
      </div>

      {/* Column -> Canonical Property Mapper (Zero Raw JSON!) */}
      <div className="space-y-1.5 text-xs">
        <div className="flex items-center justify-between">
          <span className="font-medium text-[var(--text)]">
            Column → Canonical Property Mapping
          </span>
          <button
            type="button"
            onClick={() => setPropRows([...propRows, { col: "", prop: "" }])}
            className="inline-flex items-center gap-0.5 text-[11px] font-semibold text-[var(--accent)] hover:underline cursor-pointer"
          >
            <Plus className="h-3 w-3" /> Add Column Map
          </button>
        </div>
        {propRows.length === 0 ? (
          <div className="rounded-md border border-dashed border-[var(--border)] px-3 py-2 text-[11px] text-[var(--muted)]">
            Unmapped columns pass through by name. Add rows only to rename or bind specific columns.
          </div>
        ) : (
          <div className="space-y-1.5">
            {propRows.map((row, idx) => (
              <div key={idx} className="flex items-center gap-2">
                <input
                  type="text"
                  value={row.col}
                  onChange={(e) => {
                    const next = [...propRows];
                    next[idx] = { ...next[idx], col: e.target.value };
                    setPropRows(next);
                  }}
                  placeholder="physical_column"
                  className="flex-1 rounded-md border border-[var(--border)] bg-[var(--bg)] px-2 py-1 font-mono text-[11px] text-[var(--text-strong)]"
                />
                <ArrowRight className="h-3.5 w-3.5 shrink-0 text-[var(--muted)]" />
                <input
                  type="text"
                  list="onto-editor-class-props"
                  value={row.prop}
                  onChange={(e) => {
                    const next = [...propRows];
                    next[idx] = { ...next[idx], prop: e.target.value };
                    setPropRows(next);
                  }}
                  placeholder="canonical_property"
                  className="flex-1 rounded-md border border-[var(--border)] bg-[var(--bg)] px-2 py-1 font-mono text-[11px] text-[var(--text-strong)]"
                />
                <button
                  type="button"
                  onClick={() => setPropRows(propRows.filter((_, i) => i !== idx))}
                  className="text-[var(--muted)] hover:text-red-500 cursor-pointer"
                >
                  <X className="h-3.5 w-3.5" />
                </button>
              </div>
            ))}
            <datalist id="onto-editor-class-props">
              {targetClassProps.map((p) => (
                <option key={p} value={p} />
              ))}
            </datalist>
          </div>
        )}
      </div>

      {/* Optional governance metadata */}
      <div className="grid grid-cols-1 gap-3 sm:grid-cols-3 text-xs pt-1">
        <label className="space-y-1">
          <span className="text-[var(--muted)]">Storage Mode</span>
          <select
            value={storage}
            onChange={(e) => setStorage(e.target.value)}
            className="block w-full rounded-md border border-[var(--border)] bg-[var(--bg)] px-2 py-1 text-xs text-[var(--text-strong)]"
          >
            {STORAGE_OPTIONS.map((s) => (
              <option key={s} value={s}>
                {s || "Default"}
              </option>
            ))}
          </select>
        </label>
        <label className="space-y-1">
          <span className="text-[var(--muted)]">Sensitivity</span>
          <select
            value={sensitivity}
            onChange={(e) => setSensitivity(e.target.value)}
            className="block w-full rounded-md border border-[var(--border)] bg-[var(--bg)] px-2 py-1 text-xs text-[var(--text-strong)]"
          >
            {SENSITIVITY_OPTIONS.map((s) => (
              <option key={s} value={s}>
                {s || "Unspecified"}
              </option>
            ))}
          </select>
        </label>
        <label className="space-y-1">
          <span className="text-[var(--muted)]">Authority</span>
          <input
            type="text"
            value={authority}
            onChange={(e) => setAuthority(e.target.value)}
            placeholder="e.g. authoritative"
            className="block w-full rounded-md border border-[var(--border)] bg-[var(--bg)] px-2 py-1 text-xs text-[var(--text-strong)]"
          />
        </label>
      </div>

      {targetClass && <MappingSamplePreview targetClass={targetClass} />}
    </div>
  );
}

function MappingSamplePreview({ targetClass }: { targetClass: string }) {
  const [busy, setBusy] = useState(false);
  const [rows, setRows] = useState<Record<string, unknown>[] | null>(null);
  const [err, setErr] = useState<string | null>(null);

  const loadSample = async () => {
    setBusy(true);
    setErr(null);
    setRows(null);
    try {
      const q = `MATCH ${targetClass} LIMIT 3 RETURN *`;
      const res = await apiGet<unknown>(
        `/api/aikoql?query=${encodeURIComponent(q)}`,
        { skipAuthRedirect: true }
      );
      const data =
        res && typeof res === "object"
          ? ((res as Record<string, unknown>).data ?? res)
          : res;
      const arr = Array.isArray(data)
        ? data
        : Array.isArray((data as Record<string, unknown>)?.results)
          ? ((data as Record<string, unknown>).results as unknown[])
          : Array.isArray((data as Record<string, unknown>)?.rows)
            ? ((data as Record<string, unknown>).rows as unknown[])
            : [];
      setRows(
        arr
          .filter((x): x is Record<string, unknown> => Boolean(x && typeof x === "object"))
          .map((item) => {
            const p = item.properties;
            return p && typeof p === "object" && !Array.isArray(p)
              ? (p as Record<string, unknown>)
              : item;
          })
      );
    } catch (e) {
      setErr(e instanceof Error ? e.message : "Sample preview failed");
    } finally {
      setBusy(false);
    }
  };

  const cols =
    rows && rows.length > 0
      ? Array.from(new Set(rows.flatMap((r) => Object.keys(r)))).slice(0, 6)
      : [];

  return (
    <div className="rounded-lg border border-[var(--border)] bg-[var(--bg)] p-3 space-y-2 text-xs">
      <div className="flex flex-wrap items-center justify-between gap-2">
        <span className="font-medium text-[var(--text-strong)]">
          Live Sample Preview ({targetClass})
        </span>
        <button
          type="button"
          disabled={busy}
          onClick={() => void loadSample()}
          className="inline-flex items-center gap-1 rounded-md border border-[var(--border)] bg-[var(--surface)] px-2.5 py-1 text-[11px] font-medium text-[var(--accent)] hover:border-[var(--accent)] disabled:opacity-45 cursor-pointer"
        >
          <Eye className="h-3 w-3" />
          {busy ? "Loading..." : "Preview 3 Sample Rows"}
        </button>
      </div>
      {err && <div className="text-[11px] text-red-500">{err}</div>}
      {rows !== null && rows.length === 0 && (
        <div className="text-[11px] text-[var(--muted)]">
          No imported rows found for <code className="font-mono">{targetClass}</code> yet. Import the source to see live data here.
        </div>
      )}
      {rows && rows.length > 0 && (
        <div className="overflow-x-auto rounded border border-[var(--border)]">
          <table className="w-full text-left font-mono text-[10px]">
            <thead className="border-b border-[var(--border)] bg-[var(--surface)] text-[var(--muted)]">
              <tr>
                {cols.map((c) => (
                  <th key={c} className="px-2 py-1 font-semibold">
                    {c}
                  </th>
                ))}
              </tr>
            </thead>
            <tbody className="divide-y divide-[var(--border)]/60">
              {rows.map((r, i) => (
                <tr key={i}>
                  {cols.map((c) => (
                    <td key={c} className="px-2 py-1 text-[var(--text-strong)] truncate max-w-[160px]">
                      {r[c] == null ? "—" : String(r[c])}
                    </td>
                  ))}
                </tr>
              ))}
            </tbody>
          </table>
        </div>
      )}
    </div>
  );
}

function TermInspector({
  isNew,
  initial,
  allClassNames,
  onStage,
  onRemove,
}: {
  isNew: boolean;
  initial: TermItem;
  allClassNames: string[];
  onStage: (op: EditOp, nextId: string) => void;
  onRemove: (id: string) => void;
}) {
  const [id, setId] = useState(initial.id);
  const [label, setLabel] = useState(initial.label);
  const [targetClass, setTargetClass] = useState(initial.class);
  const [description, setDescription] = useState(initial.description ?? "");
  const [status, setStatus] = useState(initial.status || "published");
  const [aliases, setAliases] = useState<string[]>(initial.aliases);
  const [newAlias, setNewAlias] = useState("");

  const addAlias = () => {
    const a = newAlias.trim();
    if (!a || aliases.includes(a)) return;
    setAliases([...aliases, a]);
    setNewAlias("");
  };

  const stage = () => {
    const cleanId = id.trim() || label.trim().toLowerCase().replace(/[^a-z0-9]+/g, "_");
    const cleanLabel = label.trim();
    if (!cleanId || !cleanLabel || !targetClass) return;
    onStage(
      {
        op: "upsert_term",
        id: cleanId,
        label: cleanLabel,
        class: targetClass,
        aliases,
        description: description.trim() || null,
        status,
      },
      cleanId
    );
  };

  return (
    <div className="space-y-3">
      <div className="flex flex-wrap items-center justify-between gap-2">
        <h4 className="inline-flex items-center gap-1.5 text-sm font-semibold text-[var(--text-strong)]">
          <Sparkles className="h-4 w-4 text-[var(--accent)]" />
          {isNew ? "New AI Term / Synonym" : `AI Term: ${initial.label || initial.id}`}
        </h4>
        <div className="flex gap-2">
          {!isNew && (
            <button
              type="button"
              onClick={() => onRemove(initial.id)}
              className="inline-flex items-center gap-1 rounded-md border border-red-500/30 px-2.5 py-1 text-xs text-red-500 hover:bg-red-500/10 cursor-pointer"
            >
              <Trash2 className="h-3.5 w-3.5" /> Remove
            </button>
          )}
          <button
            type="button"
            disabled={!label.trim() || !targetClass}
            onClick={stage}
            className="inline-flex items-center gap-1 rounded-md bg-[var(--accent)] px-3 py-1 text-xs font-semibold text-[var(--on-accent)] hover:bg-[var(--accent-hover)] disabled:opacity-45 cursor-pointer"
          >
            <Plus className="h-3.5 w-3.5" /> Stage AI Term
          </button>
        </div>
      </div>

      <p className="text-[11px] text-[var(--muted)]">
        Published and certified terms + synonyms are fed directly into{" "}
        <strong className="text-[var(--text)]">Ask</strong> (
        <code className="font-mono">GET /api/v1/ontology/context</code>) so users can query by business language instead of physical table names.
      </p>

      <div className="grid grid-cols-1 gap-3 sm:grid-cols-4 text-xs">
        <label className="space-y-1">
          <span className="font-medium text-[var(--text)]">Term ID</span>
          <input
            type="text"
            value={id}
            disabled={!isNew}
            onChange={(e) => setId(e.target.value)}
            placeholder="auto from label"
            className="block w-full rounded-md border border-[var(--border)] bg-[var(--bg)] px-2.5 py-1.5 font-mono text-xs text-[var(--text-strong)] disabled:opacity-60"
          />
        </label>
        <label className="space-y-1">
          <span className="font-medium text-[var(--text)]">Preferred Label</span>
          <input
            type="text"
            value={label}
            onChange={(e) => setLabel(e.target.value)}
            placeholder="e.g. Bill"
            className="block w-full rounded-md border border-[var(--border)] bg-[var(--bg)] px-2.5 py-1.5 text-xs text-[var(--text-strong)]"
          />
        </label>
        <label className="space-y-1">
          <span className="font-medium text-[var(--text)]">Refers to Class</span>
          <select
            value={targetClass}
            onChange={(e) => setTargetClass(e.target.value)}
            className="block w-full rounded-md border border-[var(--border)] bg-[var(--bg)] px-2.5 py-1.5 text-xs text-[var(--text-strong)]"
          >
            <option value="">Select class...</option>
            {allClassNames.map((c) => (
              <option key={c} value={c}>
                {c}
              </option>
            ))}
          </select>
        </label>
        <label className="space-y-1">
          <span className="font-medium text-[var(--text)]">Status</span>
          <select
            value={status}
            onChange={(e) => setStatus(e.target.value)}
            className="block w-full rounded-md border border-[var(--border)] bg-[var(--bg)] px-2.5 py-1.5 text-xs text-[var(--text-strong)]"
          >
            {TERM_STATUS_OPTIONS.map((s) => (
              <option key={s} value={s}>
                {s}
              </option>
            ))}
          </select>
        </label>
      </div>

      <label className="block space-y-1 text-xs">
        <span className="font-medium text-[var(--text)]">Business Definition</span>
        <input
          type="text"
          value={description}
          onChange={(e) => setDescription(e.target.value)}
          placeholder="Plain-English meaning for Ask and data stewards..."
          className="block w-full rounded-md border border-[var(--border)] bg-[var(--bg)] px-2.5 py-1.5 text-xs text-[var(--text-strong)]"
        />
      </label>

      <div className="space-y-1.5 text-xs">
        <span className="font-medium text-[var(--text)]">Synonyms / Aliases</span>
        <div className="flex flex-wrap gap-1.5">
          {aliases.map((a) => (
            <span
              key={a}
              className="inline-flex items-center gap-1 rounded-full border border-[var(--accent)]/40 bg-[var(--accent)]/10 px-2.5 py-0.5 text-[11px] text-[var(--accent)]"
            >
              {a}
              <button
                type="button"
                onClick={() => setAliases(aliases.filter((x) => x !== a))}
                className="text-[var(--muted)] hover:text-red-500 cursor-pointer"
              >
                <X className="h-3 w-3" />
              </button>
            </span>
          ))}
          <div className="inline-flex items-center gap-1">
            <input
              type="text"
              value={newAlias}
              onChange={(e) => setNewAlias(e.target.value)}
              onKeyDown={(e) => {
                if (e.key === "Enter") {
                  e.preventDefault();
                  addAlias();
                }
              }}
              placeholder="Add synonym (e.g. receipt)..."
              className="w-44 rounded-md border border-[var(--border)] bg-[var(--bg)] px-2 py-0.5 text-[11px] text-[var(--text-strong)]"
            />
            <button
              type="button"
              onClick={addAlias}
              className="rounded-md border border-[var(--border)] px-2 py-0.5 text-[11px] text-[var(--accent)] hover:bg-[var(--accent)]/10 cursor-pointer"
            >
              Add
            </button>
          </div>
        </div>
      </div>
    </div>
  );
}
