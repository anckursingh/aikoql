export type ThemeMode = "auto" | "light" | "dark";

export type PanelId =
  | "query"
  | "memory"
  | "solutions"
  | "guide"
  | "graph"
  | "explorer"
  | "documents"
  | "inspector"
  | "ontology"
  | "sources"
  | "fabric"
  | "ask"
  | "admin"
  | "health"
  | "schema"
  | "timeline"
  | "provenance"
  | "debugger"
  | "benchmarks"
  | "profiler"
  | "providers";

export interface SessionInfo {
  username: string;
  roles?: string[];
  tenants?: string[];
  project_org?: string | null;
  cloud_account_url?: string | null;
}

export interface TenantOption {
  value: string;
  label: string;
}

export interface QueryHistoryItem {
  id: string;
  query: string;
  tenant: string;
  elapsedMs: number;
  rowCount: number;
  ok: boolean;
  error?: string;
  timestamp: number;
}

export interface SavedQuery {
  id: string;
  name: string;
  query: string;
  savedAt: number;
}

export interface ToastItem {
  id: string;
  kind: "info" | "success" | "error";
  message: string;
}

export interface SourceSummary {
  name: string;
  kind?: string;
  tenant?: string;
  status?: string;
  description?: string;
  containers?: number;
  [key: string]: unknown;
}

export interface P2ConnectorInfo {
  id?: string;
  kind?: string;
  name?: string;
  display_name?: string;
  category?: string;
  status?: string;
  capabilities?: string[];
  description?: string;
  [key: string]: unknown;
}
