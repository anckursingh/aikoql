// SDK-05/06: the canonical typed query API. QueryParams carries query
// (required), params, subject, mode (semantic|raw) and explain; invalid
// values throw INVALID_ARGUMENT client-side (no wire call); a server whose
// aikoql schema lacks mode/explain is VERSION_MISMATCH (no query sent);
// plain queries never probe tools/list. Subject is the ACL calling
// principal only — tenant/roles/agent_id are not exposed.

import { McpError } from "./error.ts";

/** The query projection: semantic (canonical names) or raw (physical
 * names). */
export const QueryMode = {
  Semantic: "semantic",
  Raw: "raw",
} as const;
export type QueryMode = (typeof QueryMode)[keyof typeof QueryMode];

/** One typed query. Absent/empty values are omitted on the wire. */
export interface QueryParams {
  query: string;
  params?: Record<string, unknown>;
  subject?: string;
  mode?: QueryMode;
  explain?: boolean;
}

function badQueryArgs(reason: string): McpError {
  return new McpError("INVALID_ARGUMENT", `aikoql: ${reason}`);
}

/** Renders the wire arguments for one query; an invalid value throws
 * INVALID_ARGUMENT before any wire call. */
export function buildQueryArgs(p: QueryParams): Record<string, unknown> {
  if (typeof p.query !== "string" || p.query === "") {
    throw badQueryArgs("query must be a non-empty string");
  }
  if (p.params !== undefined && (p.params === null || typeof p.params !== "object" ||
      Array.isArray(p.params))) {
    throw badQueryArgs("params must be an object");
  }
  if (p.subject !== undefined && p.subject !== null && typeof p.subject !== "string") {
    throw badQueryArgs("subject must be a string");
  }
  if (p.mode !== undefined && p.mode !== null &&
      p.mode !== QueryMode.Semantic && p.mode !== QueryMode.Raw) {
    throw badQueryArgs("mode must be QueryMode.Semantic or QueryMode.Raw");
  }
  if (p.explain !== undefined && typeof p.explain !== "boolean") {
    throw badQueryArgs("explain must be a boolean");
  }
  const args: Record<string, unknown> = { query: p.query };
  if (p.params !== undefined && p.params !== null) args.params = p.params;
  if (p.subject !== undefined && p.subject !== null && p.subject !== "") {
    args.subject = p.subject;
  }
  if (p.mode !== undefined && p.mode !== null) args.mode = p.mode;
  if (p.explain === true) args.explain = true;
  return args;
}
