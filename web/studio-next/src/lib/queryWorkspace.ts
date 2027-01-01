import { storageGet, storageSet } from "@/lib/utils";
import type { QueryHistoryItem, SavedQuery } from "@/types";

export function queryWorkspaceKey(username: string, tenant: string, projectOrg?: string | null) {
  return `aikoql.studio-next.workspace.${JSON.stringify([username, tenant, projectOrg ?? ""])}`;
}

export function migrateClassicWorkspace(prefix: string, username: string) {
  const marker = `${prefix}.classicImported`;
  if (storageGet(marker, false)) return;

  const old = `aikoql.studio.${username}`;
  const draft = storageGet<unknown>(`${old}.draft`, null);
  const saved = storageGet<unknown>(`${old}.saved`, null);
  const history = storageGet<unknown>(`${old}.history`, null);
  if (typeof draft === "string" && storageGet(`${prefix}.draft`, null) === null) {
    storageSet(`${prefix}.draft`, draft);
  }
  if (Array.isArray(saved) && storageGet(`${prefix}.saved`, null) === null) {
    storageSet(`${prefix}.saved`, saved.slice(0, 100).flatMap((item, index): SavedQuery[] =>
      typeof item?.name === "string" && typeof item?.q === "string" && Number.isFinite(item.at)
        ? [{ id: `classic-${index}`, name: item.name, query: item.q, savedAt: item.at }]
        : []
    ));
  }
  if (Array.isArray(history) && storageGet(`${prefix}.history`, null) === null) {
    storageSet(`${prefix}.history`, history.slice(0, 50).flatMap((item, index): QueryHistoryItem[] =>
      typeof item?.q === "string" && typeof item.ok === "boolean" && Number.isFinite(item.at)
        ? [{
          id: `classic-${index}`, query: item.q, ok: item.ok, timestamp: item.at,
          tenant: "", elapsedMs: 0, rowCount: 0,
        }]
        : []
    ));
  }
  storageSet(marker, true);
}
