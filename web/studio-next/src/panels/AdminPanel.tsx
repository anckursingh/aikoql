import { useCallback, useEffect, useRef, useState, type FormEvent } from "react";
import * as Tabs from "@radix-ui/react-tabs";
import {
  Users,
  Shield,
  ScrollText,
  RefreshCw,
  UserPlus,
  AlertCircle,
  Download,
} from "lucide-react";
import { apiGet, apiPost, apiPut, normalizeRows } from "@/lib/api";
import { downloadText } from "@/lib/utils";
import { DataTable } from "@/components/DataTable";

interface AdminPanelProps {
  onNotify: (kind: "info" | "success" | "error", msg: string) => void;
}

export function AdminPanel({ onNotify }: AdminPanelProps) {
  const [users, setUsers] = useState<Record<string, unknown>[]>([]);
  const [auditRows, setAuditRows] = useState<Record<string, unknown>[]>([]);
  const [license, setLicense] = useState<{ features?: string[] } | null>(null);
  const multiUser = license?.features?.includes("multi-user") ?? false;
  const [loading, setLoading] = useState(false);
  const [usersError, setUsersError] = useState<string | null>(null);
  const [exportingAudit, setExportingAudit] = useState(false);
  const reqVerRef = useRef(0);

  const [newUser, setNewUser] = useState("");
  const [newRoles, setNewRoles] = useState("viewer");
  const [newTenants, setNewTenants] = useState("");
  const [creating, setCreating] = useState(false);

  const load = useCallback(async () => {
    const ver = ++reqVerRef.current;
    setLoading(true);
    setUsersError(null);
    try {
      const [licenseResult, auditResult] = await Promise.allSettled([
        apiGet<{ features?: string[] }>("/api/license"),
        apiGet<unknown>("/api/v1/audit"),
      ]);
      if (ver !== reqVerRef.current) return;
      const details = licenseResult.status === "fulfilled" ? licenseResult.value : null;
      setLicense(details);
      setAuditRows(auditResult.status === "fulfilled" ? normalizeRows(auditResult.value).rows : []);
      if (!details?.features?.includes("multi-user")) {
        setUsers([]);
        setUsersError(details ? "User management requires the multi-user license feature." : "Could not load license status.");
        return;
      }
      try {
        const response = await apiGet<unknown>("/api/users");
        if (ver !== reqVerRef.current) return;
        setUsers(normalizeRows((response as Record<string, unknown>)?.users ?? response).rows);
      } catch (error) {
        if (ver !== reqVerRef.current) return;
        setUsers([]);
        setUsersError(error instanceof Error ? error.message : "Could not load users.");
      }
    } finally {
      if (ver === reqVerRef.current) setLoading(false);
    }
  }, []);

  useEffect(() => {
    load();
    return () => {
      reqVerRef.current++;
    };
  }, [load]);

  const exportAudit = async () => {
    setExportingAudit(true);
    const version = reqVerRef.current;
    try {
      const audit = await apiGet<string>("/api/audit-export");
      if (version === reqVerRef.current && typeof audit === "string") {
        downloadText("aikoql-audit.jsonl", audit, "application/x-ndjson");
      }
    } catch (error) {
      onNotify("error", error instanceof Error ? error.message : "Audit export failed");
    } finally {
      setExportingAudit(false);
    }
  };

  const createUser = async (e: FormEvent) => {
    e.preventDefault();
    if (!newUser.trim()) return;
    setCreating(true);
    try {
      const body: Record<string, unknown> = {
        sub: newUser.trim(),
        roles: newRoles
          .split(",")
          .map((s) => s.trim())
          .filter(Boolean),
      };
      const tenants = newTenants
        .split(",")
        .map((s) => s.trim())
        .filter(Boolean);
      if (tenants.length > 0) body.tenants = tenants;
      await apiPost("/api/users", body);
      setNewUser("");
      setNewTenants("");
      onNotify("success", `Added identity "${body.sub}"`);
      load();
    } catch (err) {
      onNotify(
        "error",
        err instanceof Error ? err.message : "Create user failed"
      );
    } finally {
      setCreating(false);
    }
  };

  return (
    <div className="space-y-4">
      <div className="flex flex-wrap items-center justify-between gap-3">
        <div>
          <h2 className="text-base font-semibold text-[var(--text-strong)]">
            Users, Access &amp; Audit
          </h2>
          <p className="text-xs text-[var(--muted)]">
            Manage RBAC users, tenant scopes, license state, and audit logs.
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

      <Tabs.Root defaultValue="users" className="space-y-4">
        <Tabs.List className="flex flex-wrap gap-1 border-b border-[var(--border)]">
          <Tabs.Trigger
            value="users"
            className="inline-flex items-center gap-1.5 border-b-2 border-transparent px-3 py-2 text-xs font-medium text-[var(--muted)] data-[state=active]:border-[var(--accent)] data-[state=active]:text-[var(--text-strong)] cursor-pointer"
          >
            <Users className="h-3.5 w-3.5" /> Users ({users.length})
          </Tabs.Trigger>
          <Tabs.Trigger
            value="audit"
            className="inline-flex items-center gap-1.5 border-b-2 border-transparent px-3 py-2 text-xs font-medium text-[var(--muted)] data-[state=active]:border-[var(--accent)] data-[state=active]:text-[var(--text-strong)] cursor-pointer"
          >
            <ScrollText className="h-3.5 w-3.5" /> Audit Log ({auditRows.length})
          </Tabs.Trigger>
          <Tabs.Trigger
            value="license"
            className="inline-flex items-center gap-1.5 border-b-2 border-transparent px-3 py-2 text-xs font-medium text-[var(--muted)] data-[state=active]:border-[var(--accent)] data-[state=active]:text-[var(--text-strong)] cursor-pointer"
          >
            <Shield className="h-3.5 w-3.5" /> License
          </Tabs.Trigger>
        </Tabs.List>

        <Tabs.Content value="users" className="space-y-4">
          {usersError && (
            <div
              role="alert"
              className="flex items-start gap-2 rounded-lg border border-[var(--amber)]/40 bg-[var(--amber-soft)] px-3.5 py-2.5 text-xs text-[var(--amber)]"
            >
              <AlertCircle className="mt-0.5 h-4 w-4 shrink-0" />
              <span>{usersError}</span>
            </div>
          )}

          {multiUser && <form
            onSubmit={createUser}
            className="grid grid-cols-1 gap-2 rounded-xl border border-[var(--border)] bg-[var(--surface)] p-4 sm:grid-cols-2 lg:grid-cols-5"
          >
            <input
              value={newUser}
              onChange={(e) => setNewUser(e.target.value)}
              placeholder="Identity provider subject"
              required
              className="rounded-md border border-[var(--border)] bg-[var(--bg)] px-2.5 py-1.5 text-xs text-[var(--text-strong)]"
            />
            <input
              value={newRoles}
              onChange={(e) => setNewRoles(e.target.value)}
              placeholder="Roles (comma-sep)"
              className="rounded-md border border-[var(--border)] bg-[var(--bg)] px-2.5 py-1.5 text-xs text-[var(--text-strong)]"
            />
            <input
              value={newTenants}
              onChange={(e) => setNewTenants(e.target.value)}
              placeholder="Tenants (optional)"
              className="rounded-md border border-[var(--border)] bg-[var(--bg)] px-2.5 py-1.5 text-xs text-[var(--text-strong)]"
            />
            <button
              type="submit"
              disabled={creating}
              className="inline-flex items-center justify-center gap-1.5 rounded-md bg-[var(--accent)] px-3 py-1.5 text-xs font-semibold text-[var(--on-accent)] hover:bg-[var(--accent-hover)] cursor-pointer disabled:opacity-50"
            >
              <UserPlus className="h-3.5 w-3.5" />
              {creating ? "Adding..." : "Add identity"}
            </button>
          </form>}

          <DataTable
            rows={users}
            exportName="aikoql-users"
            emptyMessage="No users returned."
            onNotify={onNotify}
          />
          <UserAccessEditor users={users} onSaved={() => void load()} onNotify={onNotify} />
        </Tabs.Content>

        <Tabs.Content value="audit" className="space-y-3">
          {license?.features?.includes("audit-export") && (
            <button type="button" disabled={exportingAudit} onClick={exportAudit}
              className="rounded-md border border-[var(--border)] bg-[var(--surface)] px-3 py-1.5 text-xs enabled:cursor-pointer disabled:opacity-50">
              {exportingAudit ? "Exporting…" : "Download server audit log (JSONL)"}
            </button>
          )}
          <AuditTabContent auditRows={auditRows} onNotify={onNotify} />
        </Tabs.Content>

        <Tabs.Content value="license">
          <div className="overflow-hidden rounded-xl border border-[var(--border)] bg-[var(--surface)]">
            <div className="border-b border-[var(--border)] px-3.5 py-2 text-xs font-semibold text-[var(--text-strong)]">
              License Status
            </div>
            <pre className="max-h-72 overflow-auto bg-[var(--bg)] p-4 font-mono text-xs text-[var(--text)]">
              {license !== null
                ? JSON.stringify(license, null, 2)
                : "No license info returned."}
            </pre>
          </div>
        </Tabs.Content>
      </Tabs.Root>
    </div>
  );
}

function AuditTabContent({
  auditRows,
  onNotify,
}: {
  auditRows: Record<string, unknown>[];
  onNotify: (kind: "info" | "success" | "error", msg: string) => void;
}) {
  const [search, setSearch] = useState("");
  const [decision, setDecision] = useState<"all" | "allowed" | "denied">("all");

  const filtered = auditRows.filter((row) => {
    const raw = JSON.stringify(row).toLowerCase();
    if (decision === "allowed" && !raw.includes('"allowed":true') && !raw.includes('"allow"')) {
      return false;
    }
    if (decision === "denied" && !raw.includes('"allowed":false') && !raw.includes('"deny"')) {
      return false;
    }
    if (search.trim() && !raw.includes(search.trim().toLowerCase())) return false;
    return true;
  });

  return (
    <div className="space-y-3">
      <div className="flex flex-wrap items-center justify-between gap-2">
        <div className="flex flex-wrap items-center gap-2">
          <input
            type="search"
            value={search}
            onChange={(e) => setSearch(e.target.value)}
            placeholder="Filter by actor, action, resource..."
            className="w-64 rounded-md border border-[var(--border)] bg-[var(--bg)] px-2.5 py-1.5 text-xs text-[var(--text-strong)]"
          />
          <select
            aria-label="Filter audit decision"
            value={decision}
            onChange={(e) => setDecision(e.target.value as "all" | "allowed" | "denied")}
            className="rounded-md border border-[var(--border)] bg-[var(--bg)] px-2.5 py-1.5 text-xs text-[var(--text-strong)]"
          >
            <option value="all">All decisions</option>
            <option value="allowed">Allowed</option>
            <option value="denied">Denied</option>
          </select>
          <span className="text-[11px] text-[var(--muted)]">
            {filtered.length} / {auditRows.length} entries
          </span>
        </div>
        <button
          type="button"
          onClick={() =>
            downloadText(
              "aikoql-audit.json",
              JSON.stringify(filtered, null, 2),
              "application/json"
            )
          }
          className="inline-flex items-center gap-1.5 rounded-md border border-[var(--border)] bg-[var(--surface-elevated)] px-3 py-1.5 text-xs font-medium text-[var(--text)] cursor-pointer"
        >
          <Download className="h-3.5 w-3.5" /> Download Audit JSON
        </button>
      </div>
      <DataTable
        rows={filtered}
        exportName="aikoql-audit"
        emptyMessage="No audit entries match this filter."
        onNotify={onNotify}
      />
    </div>
  );
}

function UserAccessEditor({
  users,
  onSaved,
  onNotify,
}: {
  users: Record<string, unknown>[];
  onSaved: () => void;
  onNotify: (kind: "info" | "success" | "error", msg: string) => void;
}) {
  const names = users
    .map((u) => String(u.sub ?? u.username ?? u.user ?? ""))
    .filter(Boolean);
  const [target, setTarget] = useState(names[0] ?? "");
  const [roles, setRoles] = useState("viewer");
  const [tenants, setTenants] = useState("");
  const [busy, setBusy] = useState(false);

  const selected = target || names[0] || "";
  if (names.length === 0) return null;

  const saveRoles = async () => {
    if (!selected) return;
    setBusy(true);
    try {
      const list = roles
        .split(",")
        .map((r) => r.trim())
        .filter(Boolean);
      await apiPut(`/api/users/${encodeURIComponent(selected)}/roles`, {
        roles: list,
      });
      onNotify("success", `Updated roles for ${selected}`);
      onSaved();
    } catch (err) {
      onNotify("error", err instanceof Error ? err.message : "Failed to update roles");
    } finally {
      setBusy(false);
    }
  };

  const saveTenants = async () => {
    if (!selected) return;
    setBusy(true);
    try {
      const list = tenants
        .split(",")
        .map((t) => t.trim())
        .filter(Boolean);
      await apiPut(`/api/users/${encodeURIComponent(selected)}/tenants`, {
        tenants: list,
      });
      onNotify("success", `Updated tenants for ${selected}`);
      onSaved();
    } catch (err) {
      onNotify("error", err instanceof Error ? err.message : "Failed to update tenants");
    } finally {
      setBusy(false);
    }
  };

  return (
    <div className="rounded-xl border border-[var(--border)] bg-[var(--surface)] p-4 space-y-2.5 text-xs">
      <div className="font-semibold text-[var(--text-strong)]">
        Update User Roles &amp; Tenant Access
      </div>
      <div className="flex flex-wrap items-center gap-2">
        <select
          aria-label="Select user"
          value={selected}
          onChange={(e) => setTarget(e.target.value)}
          className="rounded-md border border-[var(--border)] bg-[var(--bg)] px-2.5 py-1.5 font-mono text-xs text-[var(--text-strong)]"
        >
          {names.map((n) => (
            <option key={n} value={n}>
              {n}
            </option>
          ))}
        </select>
        <input
          type="text"
          value={roles}
          onChange={(e) => setRoles(e.target.value)}
          placeholder="admin or viewer"
          className="w-40 rounded-md border border-[var(--border)] bg-[var(--bg)] px-2.5 py-1.5 font-mono text-xs text-[var(--text-strong)]"
        />
        <button
          type="button"
          disabled={busy}
          onClick={() => void saveRoles()}
          className="rounded-md border border-[var(--border)] bg-[var(--bg)] px-2.5 py-1.5 text-xs font-medium text-[var(--text-strong)] hover:border-[var(--accent)] disabled:opacity-45 cursor-pointer"
        >
          Save Roles
        </button>
        <input
          type="text"
          value={tenants}
          onChange={(e) => setTenants(e.target.value)}
          placeholder="Tenants (comma-sep)"
          className="w-48 rounded-md border border-[var(--border)] bg-[var(--bg)] px-2.5 py-1.5 font-mono text-xs text-[var(--text-strong)]"
        />
        <button
          type="button"
          disabled={busy}
          onClick={() => void saveTenants()}
          className="rounded-md border border-[var(--border)] bg-[var(--bg)] px-2.5 py-1.5 text-xs font-medium text-[var(--text-strong)] hover:border-[var(--accent)] disabled:opacity-45 cursor-pointer"
        >
          Save Tenants
        </button>
      </div>
    </div>
  );
}
