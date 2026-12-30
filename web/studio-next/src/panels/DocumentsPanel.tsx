import { useCallback, useEffect, useRef, useState } from "react";
import { RefreshCw, FileText, Play, CheckCircle2, Undo2, UploadCloud } from "lucide-react";
import { apiGet, apiPost } from "@/lib/api";
import { DataTable } from "@/components/DataTable";

interface DocumentsPanelProps {
  tenant: string;
  onInspectKoid: (koid: string) => void;
  onNotify: (kind: "info" | "success" | "error", msg: string) => void;
}

export function DocumentsPanel({
  tenant,
  onInspectKoid,
  onNotify,
}: DocumentsPanelProps) {
  const [docs, setDocs] = useState<Record<string, unknown>[]>([]);
  const [loading, setLoading] = useState(false);
  const [busy, setBusy] = useState<string | null>(null);
  const [selected, setSelected] = useState<Record<string, unknown> | null>(null);
  const [statusData, setStatusData] = useState<unknown>(null);
  const [dragging, setDragging] = useState(false);
  const [uploading, setUploading] = useState(false);
  const fileInputRef = useRef<HTMLInputElement | null>(null);
  const scopeQuery = tenant ? `?tenant=${encodeURIComponent(tenant)}` : "";

  const load = useCallback(async () => {
    setLoading(true);
    try {
      const res = await apiGet<{ data?: { documents?: Record<string, unknown>[] } }>(
        `/api/v1/list-documents${scopeQuery}`
      );
      const list = res?.data?.documents;
      setDocs(Array.isArray(list) ? list : []);
    } catch (err) {
      onNotify(
        "error",
        err instanceof Error ? err.message : "Failed to list documents"
      );
      setDocs([]);
    } finally {
      setLoading(false);
    }
  }, [onNotify, scopeQuery]);

  useEffect(() => {
    load();
  }, [load]);

  const uploadFile = async (file: File) => {
    setUploading(true);
    try {
      const buf = await file.arrayBuffer();
      const bytes = new Uint8Array(buf);
      let binary = "";
      for (let i = 0; i < bytes.length; i++) binary += String.fromCharCode(bytes[i]);
      const content_base64 = btoa(binary);
      const res = await apiPost<unknown>("/api/v1/documents", {
        filename: file.name,
        mime_type: file.type || "application/octet-stream",
        content_base64,
        tenant: tenant || undefined,
      });
      setStatusData(res);
      onNotify("success", `Uploaded ${file.name}`);
      await load();
    } catch (err) {
      onNotify("error", err instanceof Error ? err.message : `Failed to upload ${file.name}`);
    } finally {
      setUploading(false);
    }
  };

  const checkStatus = async (doc: Record<string, unknown>) => {
    const koid = String(doc.koid ?? "");
    if (!koid) return;
    setSelected(doc);
    setBusy(`status:${koid}`);
    try {
      const res = await apiGet<unknown>(
        `/api/v1/documents/${encodeURIComponent(koid)}/status${scopeQuery}`
      );
      setStatusData(res);
    } catch (err) {
      onNotify("error", err instanceof Error ? err.message : "Status failed");
    } finally {
      setBusy(null);
    }
  };

  const docAction = async (
    koid: string,
    action: "compile" | "commit" | "uncommit"
  ) => {
    setBusy(`${action}:${koid}`);
    try {
      const endpoint =
        action === "compile"
          ? "/api/v1/documents/compile"
          : action === "commit"
            ? "/api/v1/documents/commit"
            : "/api/v1/documents/uncommit";
      const scope = { koid, tenant: tenant || undefined };
      const body = action === "compile" ? { ...scope, limit: 100, max_text: 1000 } : scope;
      const res = await apiPost<unknown>(endpoint, body);
      setStatusData(res);
      onNotify("success", `Document ${action} finished`);
      load();
    } catch (err) {
      onNotify(
        "error",
        err instanceof Error ? err.message : `Document ${action} failed`
      );
    } finally {
      setBusy(null);
    }
  };

  return (
    <div className="space-y-4">
      <div className="flex flex-wrap items-center justify-between gap-3">
        <div>
          <h2 className="text-base font-semibold text-[var(--text-strong)]">
            Documents
          </h2>
          <p className="text-xs text-[var(--muted)]">
            Ingested documents, compilation status, commit/uncommit controls,
            and Inspector links.
          </p>
        </div>
        <button
          type="button"
          onClick={load}
          disabled={loading}
          className="inline-flex items-center gap-1.5 rounded-md border border-[var(--border)] bg-[var(--surface-elevated)] px-3 py-1.5 text-xs font-medium text-[var(--text)] hover:border-[var(--border-strong)] cursor-pointer"
        >
          <RefreshCw className={`h-3.5 w-3.5 ${loading ? "animate-spin" : ""}`} />
          Refresh
        </button>
      </div>

      {/* Drag-and-drop upload zone */}
      <div
        onDragOver={(e) => {
          e.preventDefault();
          setDragging(true);
        }}
        onDragLeave={() => setDragging(false)}
        onDrop={(e) => {
          e.preventDefault();
          setDragging(false);
          const f = e.dataTransfer.files?.[0];
          if (f) void uploadFile(f);
        }}
        onClick={() => fileInputRef.current?.click()}
        className={`flex flex-col items-center justify-center gap-1.5 rounded-xl border-2 border-dashed px-4 py-5 text-center transition cursor-pointer ${
          dragging
            ? "border-[var(--accent)] bg-[var(--accent)]/10"
            : "border-[var(--border-strong)] bg-[var(--surface)] hover:border-[var(--accent)]/60"
        }`}
      >
        <input
          ref={fileInputRef}
          type="file"
          accept=".pdf,.md,.markdown,.txt,.png,.jpg,.jpeg,.json,.csv"
          className="hidden"
          onChange={(e) => {
            const f = e.target.files?.[0];
            if (f) void uploadFile(f);
            e.target.value = "";
          }}
        />
        <UploadCloud className="h-5 w-5 text-[var(--accent)]" />
        <div className="text-xs font-medium text-[var(--text-strong)]">
          {uploading ? "Uploading document..." : "Drop a file here or click to upload"}
        </div>
        <div className="text-[11px] text-[var(--muted)]">
          Supports PDF, Markdown, TXT, CSV, JSON, PNG, JPG — automatically indexed for Ask &amp; OCR
        </div>
      </div>

      {docs.length > 0 && (
        <div className="grid grid-cols-1 gap-3 md:grid-cols-2 xl:grid-cols-3">
          {docs.map((doc, idx) => {
            const koid = String(doc.koid ?? "");
            return (
              <div
                key={koid || idx}
                className="flex flex-col justify-between gap-3 rounded-xl border border-[var(--border)] bg-[var(--surface)] p-4"
              >
                <div>
                  <div className="flex items-start justify-between gap-2">
                    <div className="flex items-center gap-2 min-w-0">
                      <FileText className="h-4 w-4 text-[var(--accent)] shrink-0" />
                      <span className="truncate text-sm font-semibold text-[var(--text-strong)]">
                        {String(doc.filename ?? koid.slice(0, 12))}
                      </span>
                    </div>
                    <span className="rounded-full bg-[var(--surface-elevated)] px-2 py-0.5 text-[10px] font-medium text-[var(--muted)]">
                      {String(doc.status ?? doc.lifecycle ?? "unknown")}
                    </span>
                  </div>
                  <div className="mt-2 space-y-0.5 font-mono text-[11px] text-[var(--muted)]">
                    <div>{String(doc.mime_type ?? "—")}</div>
                    <div>
                      {typeof doc.size_bytes === "number"
                        ? `${(doc.size_bytes / 1024).toFixed(1)} KB`
                        : "—"}
                    </div>
                  </div>
                </div>
                <div className="flex flex-wrap gap-1.5 border-t border-[var(--border)] pt-2.5">
                  <button
                    type="button"
                    disabled={busy !== null}
                    onClick={() => checkStatus(doc)}
                    className="rounded bg-[var(--surface-elevated)] px-2 py-1 text-[11px] font-medium text-[var(--accent)] hover:bg-[var(--accent-soft)] cursor-pointer"
                  >
                    Status
                  </button>
                  <button
                    type="button"
                    disabled={busy !== null}
                    onClick={() => docAction(koid, "compile")}
                    className="inline-flex items-center gap-1 rounded bg-[var(--surface-elevated)] px-2 py-1 text-[11px] font-medium text-[var(--text)] cursor-pointer"
                  >
                    <Play className="h-3 w-3" /> Compile
                  </button>
                  <button
                    type="button"
                    disabled={busy !== null}
                    onClick={() => docAction(koid, "commit")}
                    className="inline-flex items-center gap-1 rounded bg-[var(--surface-elevated)] px-2 py-1 text-[11px] font-medium text-[var(--green)] cursor-pointer"
                  >
                    <CheckCircle2 className="h-3 w-3" /> Commit
                  </button>
                  <button
                    type="button"
                    disabled={busy !== null}
                    onClick={() => docAction(koid, "uncommit")}
                    className="inline-flex items-center gap-1 rounded bg-[var(--surface-elevated)] px-2 py-1 text-[11px] font-medium text-[var(--amber)] cursor-pointer"
                  >
                    <Undo2 className="h-3 w-3" /> Uncommit
                  </button>
                </div>
              </div>
            );
          })}
        </div>
      )}

      {statusData !== null && (
        <div className="overflow-hidden rounded-xl border border-[var(--border-strong)] bg-[var(--surface)]">
          <div className="flex items-center justify-between border-b border-[var(--border)] px-3.5 py-2">
            <span className="text-xs font-semibold text-[var(--text-strong)]">
              Document result{" "}
              {selected?.filename ? `— ${String(selected.filename)}` : ""}
            </span>
            <button
              type="button"
              onClick={() => setStatusData(null)}
              className="text-xs text-[var(--muted)] hover:text-[var(--text-strong)] cursor-pointer"
            >
              Close
            </button>
          </div>
          <pre className="max-h-72 overflow-auto bg-[var(--bg)] p-3.5 font-mono text-xs text-[var(--text)]">
            {JSON.stringify(statusData, null, 2)}
          </pre>
        </div>
      )}

      <DataTable
        rows={docs}
        exportName="aikoql-documents"
        emptyMessage="No documents ingested yet."
        onInspectKoid={onInspectKoid}
        onNotify={onNotify}
      />
    </div>
  );
}
