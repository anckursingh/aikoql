export class ApiError extends Error {
  status: number;
  body: unknown;

  constructor(status: number, message: string, body?: unknown) {
    super(message);
    this.name = "ApiError";
    this.status = status;
    this.body = body;
  }
}

let onUnauthorized: (() => void) | null = null;
let sessionGeneration = 0;
let bearerToken: string | null = null;

export function setUnauthorizedHandler(fn: (() => void) | null) {
  onUnauthorized = fn;
}

export function invalidateApiSession() {
  sessionGeneration++;
}

export function setBearerToken(token: string | null) {
  bearerToken = token;
}

function buildHeaders(extra?: HeadersInit, hasBody = false): Headers {
  const headers = new Headers(extra);
  headers.set("X-Aikoql-Csrf", "1");
  if (hasBody && !headers.has("Content-Type")) {
    headers.set("Content-Type", "application/json");
  }
  if (bearerToken) {
    headers.set("Authorization", `Bearer ${bearerToken}`);
  }
  return headers;
}

export type ApiRequestOptions = {
  skipAuthRedirect?: boolean;
  headers?: HeadersInit;
  signal?: AbortSignal;
};

export async function apiRequest<T = unknown>(
  method: "GET" | "POST" | "PUT" | "DELETE",
  url: string,
  body?: unknown,
  options?: ApiRequestOptions
): Promise<T> {
  const generation = sessionGeneration;
  const hasBody = body !== undefined;
  const res = await fetch(url, {
    method,
    credentials: "same-origin",
    signal: options?.signal,
    headers: buildHeaders(options?.headers, hasBody),
    body: hasBody ? JSON.stringify(body) : undefined,
  });

  if (res.status === 401 && !options?.skipAuthRedirect) {
    if (generation === sessionGeneration) onUnauthorized?.();
    throw new ApiError(401, "Session expired — sign in again");
  }

  const contentType = res.headers.get("content-type") ?? "";
  let parsed: unknown = null;
  if (contentType.includes("application/json")) {
    try {
      parsed = await res.json();
    } catch {
      parsed = null;
    }
  } else {
    try {
      parsed = await res.text();
    } catch {
      parsed = null;
    }
  }

  if (!res.ok) {
    const errObj =
      parsed && typeof parsed === "object"
        ? (parsed as Record<string, unknown>)
        : null;
    const nestedErr =
      errObj?.error && typeof errObj.error === "object"
        ? (errObj.error as Record<string, unknown>)
        : null;
    const message =
      (typeof errObj?.error === "string" && errObj.error) ||
      (typeof nestedErr?.message === "string" && nestedErr.message) ||
      (typeof nestedErr?.code === "string" && nestedErr.code) ||
      (typeof errObj?.message === "string" && errObj.message) ||
      (typeof parsed === "string" && parsed.trim()) ||
      `HTTP ${res.status}`;
    throw new ApiError(res.status, message, parsed);
  }

  return parsed as T;
}

export function apiGet<T = unknown>(
  url: string,
  options?: ApiRequestOptions
) {
  return apiRequest<T>("GET", url, undefined, options);
}

export function apiPost<T = unknown>(
  url: string,
  body?: unknown,
  options?: ApiRequestOptions
) {
  return apiRequest<T>("POST", url, body ?? {}, options);
}

export function apiPut<T = unknown>(
  url: string,
  body?: unknown,
  options?: ApiRequestOptions
) {
  return apiRequest<T>("PUT", url, body ?? {}, options);
}

/** Extract array rows from common AIKOQL REST response shapes. */
export function normalizeRows(payload: unknown): {
  rows: Record<string, unknown>[];
  columns: string[];
} {
  const unwrap = (v: unknown): unknown => {
    if (v && typeof v === "object" && !Array.isArray(v)) {
      const obj = v as Record<string, unknown>;
      if (Array.isArray(obj.rows)) return obj.rows;
      if (Array.isArray(obj.results)) return obj.results;
      if (Array.isArray(obj.data)) return obj.data;
      if (obj.data && typeof obj.data === "object") return unwrap(obj.data);
      if (Array.isArray(obj.objects)) return obj.objects;
      if (Array.isArray(obj.items)) return obj.items;
    }
    return v;
  };

  const arr = unwrap(payload);
  if (!Array.isArray(arr)) {
    if (payload && typeof payload === "object") {
      const single = payload as Record<string, unknown>;
      return { rows: [single], columns: Object.keys(single) };
    }
    return { rows: [], columns: [] };
  }

  const rows: Record<string, unknown>[] = arr.map((item) => {
    if (item && typeof item === "object" && !Array.isArray(item)) {
      return item as Record<string, unknown>;
    }
    return { value: item };
  });

  const colSet = new Set<string>();
  for (const r of rows) {
    for (const k of Object.keys(r)) colSet.add(k);
  }
  return { rows, columns: Array.from(colSet) };
}
