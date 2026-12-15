// SDK-04: the typed discoverSchema answer. The server shape is
// {types: string[], type_info?: {type: {count: number}}, total_types?:
// number}; absent type_info means empty, absent total_types means
// types.length, and unknown fields stay reachable only through raw.
// There is no version field server-side.

import { McpError } from "./error.ts";

/** One type_info entry: the stored row count. */
export interface SchemaTypeInfo {
  count: number;
}

/** One decoded discoverSchema answer. */
export class SchemaProfile {
  types: string[];
  typeInfo: Record<string, SchemaTypeInfo>;
  totalTypes: number;
  raw: unknown;

  constructor(
    types: string[],
    typeInfo: Record<string, SchemaTypeInfo>,
    totalTypes: number,
    raw: unknown,
  ) {
    this.types = types;
    this.typeInfo = typeInfo;
    this.totalTypes = totalTypes;
    this.raw = raw;
  }
}

function malformed(field: string): McpError {
  return new McpError(
    "INTERNAL",
    `discover_schema answered a malformed payload: ${field}`,
  );
}

/** Decodes the server shape strictly: a malformed payload throws, never a
 * partial or empty success. */
export function decodeSchemaProfile(payload: unknown): SchemaProfile {
  if (payload === null || typeof payload !== "object" || Array.isArray(payload)) {
    throw malformed("the payload is not an object");
  }
  const doc = payload as Record<string, unknown>;
  if (!("types" in doc)) throw malformed("types is missing");
  if (!Array.isArray(doc.types) || doc.types.some((t) => typeof t !== "string")) {
    throw malformed("types is not an array of strings");
  }
  const typeInfo: Record<string, SchemaTypeInfo> = {};
  if ("type_info" in doc && doc.type_info !== undefined) {
    if (doc.type_info === null || typeof doc.type_info !== "object" ||
        Array.isArray(doc.type_info)) {
      throw malformed("type_info is not an object");
    }
    for (const [name, entry] of Object.entries(doc.type_info as Record<string, unknown>)) {
      if (entry === null || typeof entry !== "object" || Array.isArray(entry)) {
        throw malformed("a type_info entry is not an object");
      }
      const count = (entry as Record<string, unknown>).count;
      // JSON.parse cannot tell 1.0/1e3 from 1 (a JS platform property,
      // documented); values beyond the safe-integer range are rejected
      if (typeof count !== "number" || !Number.isInteger(count) ||
          !Number.isSafeInteger(count) || count < 0) {
        throw malformed("a type_info count is not a non-negative integer");
      }
      typeInfo[name] = { count };
    }
  }
  let totalTypes: number;
  if ("total_types" in doc && doc.total_types !== undefined) {
    const tt = doc.total_types;
    if (typeof tt !== "number" || !Number.isInteger(tt) ||
        !Number.isSafeInteger(tt) || tt < 0) {
      throw malformed("total_types is not a non-negative integer");
    }
    totalTypes = tt;
  } else {
    totalTypes = doc.types.length;
  }
  return new SchemaProfile(doc.types as string[], typeInfo, totalTypes, payload);
}
