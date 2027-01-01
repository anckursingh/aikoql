//! Per-connection MCP session identity (MRFC-0040, R9 tenant scoping).
//! Extracted from main.rs (R7 modularization). PRR-2 added the TCP trust
//! mode + token table.

use crate::{json, HashMap, Subject, J};
/// Where a session's identity comes from (PRR-2).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TrustMode {
    /// stdio: the OS process boundary is the trust boundary — caller-supplied
    /// identity is accepted (single-user local mode, unchanged behavior).
    Stdio,
    /// TCP: identity is server-assigned from a verified `--tcp-token`.
    Tcp,
}

/// One token → identity mapping.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct TcpIdentity {
    pub(crate) tenant: Option<String>,
    pub(crate) roles: Vec<String>,
    /// MEM-AGENT: the agent this token is (`agent=NAME` in the role list);
    /// `tcp-agent` when the token names none.
    pub(crate) agent: String,
}

/// What one poll of the token file did. It never carries the file's text: a malformed spec's error message quotes the token.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Reload {
    Unchanged,
    /// the table now holds this many tokens
    Reloaded(usize),
    /// the file changed but is empty or has a malformed line: the previous table stays
    Refused,
}

/// One poll of a token file (AK-5): read it, and when its text differs from the last good text replace the table. An unreadable file, an empty one and a
/// malformed one change nothing, and their text is not remembered, so the next good file is picked up.
pub(crate) fn reload_token_file_once(
    path: &str,
    table: &TcpAuthTable,
    last_good: &mut String,
    last_refused: &mut String,
) -> Reload {
    let Ok(text) = std::fs::read_to_string(path) else {
        return Reload::Unchanged; // e.g. mid-rotation: keep serving the old table
    };
    if text == *last_good || text == *last_refused {
        return Reload::Unchanged; // nothing new (a refused file is reported once, not every poll)
    }
    let specs = TcpAuthTable::specs_from_file_text(&text);
    if specs.is_empty() || table.replace_from_specs(&specs).is_err() {
        *last_refused = text;
        return Reload::Refused;
    }
    *last_good = text;
    last_refused.clear();
    Reload::Reloaded(specs.len())
}

/// Poll the token file every two seconds for the life of the server and apply changes to the shared table, so a tenant's token can be added or revoked
/// without a restart. (Polling works the same on every platform and across the symlink swap a Kubernetes Secret update performs.)
/// `parsed_text` is the file's text as the configuration parsed it, so a change between that read and this thread's start is not missed.
pub(crate) fn watch_token_file(
    path: String,
    parsed_text: String,
    table: std::sync::Arc<TcpAuthTable>,
) {
    let mut last_good = parsed_text;
    let mut last_refused = String::new();
    let spawned = std::thread::Builder::new().name("token-file-watch".into()).spawn(move || loop {
        std::thread::sleep(std::time::Duration::from_secs(2));
        match reload_token_file_once(&path, &table, &mut last_good, &mut last_refused) {
            Reload::Unchanged => {}
            Reload::Reloaded(n) => tracing::info!(tokens = n, "token file reloaded"),
            Reload::Refused => tracing::warn!("token file changed but was not applied (empty or a malformed line); the previous tokens stay in force"),
        }
    });
    if spawned.is_err() {
        tracing::warn!("could not start the token file watcher; tokens change only on restart");
    }
}

/// The agent a TCP token is when it names none.
pub(crate) const DEFAULT_TCP_AGENT: &str = "tcp-agent";

/// Token table from repeated `--tcp-token TOKEN[:TENANT[:ROLE1,ROLE2[,agent=NAME]]]`
/// flags. Every token must carry at least one role (fail-closed). An
/// `agent=NAME` entry names the token's agent and is not a role; it rides
/// the role list because roles may contain `:` (`scope:read`).
pub(crate) struct TcpAuthTable {
    /// Replaced whole, never edited: a token file reload swaps the map under the write lock (AK-5), so a reader sees the old table or the new one.
    by_token: std::sync::RwLock<HashMap<String, TcpIdentity>>,
}

impl TcpAuthTable {
    pub(crate) fn parse(specs: &[String]) -> Result<Self, String> {
        Ok(Self {
            by_token: std::sync::RwLock::new(Self::build(specs)?),
        })
    }

    /// Replace every token with those of `specs` (a token file reload). All or nothing: a malformed spec leaves the table as it was.
    pub(crate) fn replace_from_specs(&self, specs: &[String]) -> Result<(), String> {
        let next = Self::build(specs)?;
        *self.by_token.write().unwrap_or_else(|e| e.into_inner()) = next;
        Ok(())
    }

    fn build(specs: &[String]) -> Result<HashMap<String, TcpIdentity>, String> {
        let mut by_token = HashMap::new();
        for spec in specs {
            let mut parts = spec.splitn(3, ':');
            let token = parts.next().unwrap_or_default().to_string();
            if token.is_empty() {
                return Err(format!(
                    "'{spec}' has an empty token (expected TOKEN[:TENANT[:ROLE1,ROLE2]])"
                ));
            }
            let tenant = parts
                .next()
                .map(|t| {
                    if t.is_empty() {
                        None
                    } else {
                        Some(t.to_string())
                    }
                })
                .unwrap_or(None);
            let entries: Vec<&str> = parts
                .next()
                .map(|r| r.split(',').filter(|s| !s.is_empty()).collect())
                // justified: absence of a roles section → empty list
                .unwrap_or_default();
            let (agents, roles): (Vec<&str>, Vec<&str>) =
                entries.into_iter().partition(|e| e.starts_with("agent="));
            let roles: Vec<String> = roles.into_iter().map(String::from).collect();
            let agent = match agents.as_slice() {
                [] => DEFAULT_TCP_AGENT.to_string(),
                [one] => {
                    let name = &one["agent=".len()..];
                    let valid = !name.is_empty()
                        && name.len() <= 64
                        && name
                            .chars()
                            .all(|ch| ch.is_ascii_alphanumeric() || "._-".contains(ch));
                    if !valid {
                        return Err(format!(
                            "'{spec}' has a bad agent name (agent=NAME: 1-64 of A-Z a-z 0-9 . _ -)"
                        ));
                    }
                    name.to_string()
                }
                _ => return Err(format!("'{spec}' names more than one agent")),
            };
            if roles.is_empty() {
                return Err(format!(
                    "'{spec}' assigns no roles — at least one is required (TOKEN[:TENANT[:ROLE1,ROLE2]])"
                ));
            }
            if by_token
                .insert(
                    token,
                    TcpIdentity {
                        tenant,
                        roles,
                        agent,
                    },
                )
                .is_some()
            {
                return Err(format!("'{spec}' repeats a token already defined"));
            }
        }
        Ok(by_token)
    }

    pub(crate) fn lookup(&self, token: &str) -> Option<TcpIdentity> {
        self.by_token
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(token)
            .cloned()
    }

    /// Token specs from the text of a token file: one `TOKEN[:TENANT[:ROLES]]` per line; blank lines and lines starting with `#` are skipped. (A file of one
    /// spec is the form this variable always had.)
    pub(crate) fn specs_from_file_text(text: &str) -> Vec<String> {
        text.lines()
            .map(str::trim)
            .filter(|l| !l.is_empty() && !l.starts_with('#'))
            .map(String::from)
            .collect()
    }

    /// Is `token` still the identity a connection was admitted as? False once it is revoked or re-issued with other roles, tenant or agent: an open
    /// connection checks this before each request, so revoking a token ends the sessions it opened, not only new ones.
    pub(crate) fn still_holds(&self, token: &str, admitted_as: &TcpIdentity) -> bool {
        self.lookup(token).as_ref() == Some(admitted_as)
    }
}

/// Per-connection MCP session identity (MRFC-0040).
#[derive(Clone, Debug)]
pub(crate) struct McpSession {
    pub(crate) agent_id: String,
    pub(crate) run_id: Option<String>,
    pub(crate) tenant: Option<String>,
    pub(crate) roles: Vec<String>,
    /// PRR-2: identity source — stdio trusts the caller, TCP trusts the token.
    pub(crate) trust_mode: TrustMode,
    /// AG-01: tool groups this session enabled through tools_more (core profile)
    pub(crate) tool_groups: std::collections::BTreeSet<&'static str>,
}

impl Default for McpSession {
    fn default() -> Self {
        McpSession {
            agent_id: "mcp-agent".into(),
            run_id: None,
            tenant: None,
            roles: vec![],
            trust_mode: TrustMode::Stdio,
            tool_groups: Default::default(),
        }
    }
}
/// SDK-07: the identity a session runs as, and where it came from — "token" when the server
/// assigned it from --tcp-token (a client cannot change it), "client" when it is the stdio
/// caller's own. initialize (`_meta.session`) and session/init (`session`) both report it.
pub(crate) fn identity_json(session: &McpSession) -> J {
    json!({
        "agent_id": session.agent_id,
        "run_id": session.run_id,
        "tenant": session.tenant,
        "roles": session.roles,
        "identity_source": match session.trust_mode {
            TrustMode::Tcp => "token",
            TrustMode::Stdio => "client",
        },
    })
}

pub(crate) fn tool_session_init(args: &J, session: &mut McpSession) -> Result<J, String> {
    reject_empty_run_id(args)?;
    reject_empty_tenant(args)?;
    if session.trust_mode == TrustMode::Tcp {
        // PRR-2: TCP identity is server-assigned from --tcp-token. On the
        // tools/call path tenant/roles arrive already forced to the session's
        // own values (harmless no-op); agent_id is never neutralized, so
        // reject it. Only run_id is per-session client input.
        if args.get("agent_id").is_some() {
            return Err(
                "TCP identity is server-assigned by --tcp-token; agent_id cannot be set per session"
                    .into(),
            );
        }
        session.run_id = args
            .get("run_id")
            .and_then(|v| v.as_str())
            .map(String::from);
        return Ok(json!({
            "session": identity_json(session),
            "established": true,
            "note": "TCP identity is server-assigned by --tcp-token; only run_id is per-session."
        }));
    }
    // Store session identity for subsequent tool calls (MRFC-0040).
    session.agent_id = args
        .get("agent_id")
        .and_then(|v| v.as_str())
        .unwrap_or("mcp-agent")
        .into();
    session.run_id = args
        .get("run_id")
        .and_then(|v| v.as_str())
        .map(String::from);
    session.tenant = args
        .get("tenant")
        .and_then(|v| v.as_str())
        .map(String::from);
    session.roles = args
        .get("roles")
        .and_then(|v| v.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|x| x.as_str().map(String::from))
                .collect()
        })
        // justified: absent roles param → empty role list
        .unwrap_or_default();
    Ok(json!({
        "session": identity_json(session),
        "established": true,
        "note": "Session identity established. Subsequent tool calls in this connection inherit this context."
    }))
}

/// An empty run_id is refused, as an empty tenant is: it would scope nothing.
pub(crate) fn reject_empty_run_id(args: &J) -> Result<(), String> {
    if args.get("run_id").and_then(J::as_str) == Some("") {
        return Err("invalid run_id: must be a non-empty string when provided".into());
    }
    Ok(())
}

/// P2c (P3-009 LOW): a tenant that is present but empty is an invisible
/// namespace — rows land where no scoped reader can ever reach them.
/// Reject at the boundary: session init and the write entry points
/// (remember covers tool_batch ops, which resolve through tool_remember).
pub(crate) fn reject_empty_tenant(args: &J) -> Result<(), String> {
    if let Some(t) = args.get("tenant") {
        match t.as_str() {
            Some(s) if !s.is_empty() => {}
            _ => return Err("invalid tenant: must be a non-empty string when provided".into()),
        }
    }
    Ok(())
}

/// Fill identity into one args object and recurse into the `operations`
/// array of tool_batch, so every batch op carries the session identity
/// (F2: ops without a subject landed as mcp-agent and the submitting
/// session then hit ACCESS_DENIED on its own KOs).
fn fill_identity(a: &mut J, session: &McpSession, forced: bool) {
    if forced {
        // a network caller never names a server path outside the server's own
        // directories (see confine.rs); the client cannot switch this off
        a["confine_paths"] = json!(true);
        a["subject"] = json!(session.agent_id);
        // MEM-AGENT: an agent-scoped call (agent_memory) acts as the token's
        // agent; naming another agent cannot reach that agent's memory
        if a.get("agent_id").is_some() {
            a["agent_id"] = json!(session.agent_id);
        }
        a["roles"] = json!(session.roles);
        if let Some(t) = &session.tenant {
            a["tenant"] = json!(t);
        } else {
            // Token without tenant: strip any client-supplied tenant entirely.
            a.as_object_mut().map(|o| o.remove("tenant"));
        }
    } else {
        if a.get("subject").is_none() {
            a["subject"] = json!(session.agent_id);
        }
        if a.get("roles").is_none() && !session.roles.is_empty() {
            a["roles"] = json!(session.roles);
        }
        // R9: session tenant scope → every kernel call built from these args.
        if a.get("tenant").is_none() && session.tenant.is_some() {
            a["tenant"] = json!(session.tenant);
        }
    }
    // Network operations use the active run selected by session_init.
    match &session.run_id {
        Some(run) if forced || a.get("run_id").is_none() => a["run_id"] = json!(run),
        None if forced => {
            if let Some(fields) = a.as_object_mut() {
                fields.remove("run_id");
            }
        }
        _ => {}
    }
    if let Some(ops) = a.get_mut("operations").and_then(|o| o.as_array_mut()) {
        for op in ops {
            fill_identity(op, session, forced);
        }
    }
}

/// Inject session identity into args if not overridden per-call (MRFC-0040).
pub(crate) fn inject_session(args: &J, session: &McpSession) -> J {
    let mut a = args.clone();
    fill_identity(&mut a, session, false);
    a
}

/// PRR-2: TCP variant — session identity OVERRIDES per-call args, so a client
/// cannot smuggle roles:["admin"] or another tenant through tools/call.
pub(crate) fn inject_session_forced(args: &J, session: &McpSession) -> J {
    let mut a = args.clone();
    fill_identity(&mut a, session, true);
    a
}

/// Dispatch on trust mode: stdio fills-if-absent, TCP forces. A network call that names a tenant
/// other than its token's (in its arguments or any batch operation) is refused, never silently
/// answered in the token's tenant: the Err is the named tenant as an audit line may show it (see
/// [`refuse_foreign_tenant`]); the reply is [`FOREIGN_TENANT`] (ACCESS_DENIED, as REST's 403).
pub(crate) fn inject_for_session(args: &J, session: &McpSession) -> Result<J, String> {
    match session.trust_mode {
        TrustMode::Stdio => Ok(inject_session(args, session)),
        TrustMode::Tcp => {
            refuse_foreign_tenant(args, session)?;
            Ok(inject_session_forced(args, session))
        }
    }
}

/// The reply to a refused foreign tenant: generic, it repeats nothing the caller sent.
pub(crate) const FOREIGN_TENANT: &str =
    "a network session runs in its token's tenant; name no tenant, or the token's own";

/// The refusal for a network call naming another tenant than its token's (in its arguments, a
/// batch operation or a txn_stage op); stdio is never refused. Callers that do not inject
/// identity (resources/read, prompts/get, native PREPARE) and tools/call, before it validates
/// arguments, check this first.
/// The Err is the named tenant as an audit line may show it (plain, else `<not plain>`): the
/// refusal helpers audit it and reply [`FOREIGN_TENANT`], which names no tenant.
pub(crate) fn refuse_foreign_tenant(args: &J, session: &McpSession) -> Result<(), String> {
    if session.trust_mode != TrustMode::Tcp {
        return Ok(());
    }
    match foreign_tenant(args, session) {
        Some(named) => Err(named),
        None => Ok(()),
    }
}

/// The tenant a network call names that is not its token's (any non-null `tenant` other than the
/// session's, in the arguments, a batch operation or a txn_stage `op`): the name when it is
/// plain (see [`crate::audit::plain`]), else `<not plain>` — a refusal and its audit line never
/// repeat the caller's raw text. Depth is bounded by serde_json's nesting limit (128).
pub(crate) fn foreign_tenant(args: &J, session: &McpSession) -> Option<String> {
    if let Some(t) = args.get("tenant").filter(|t| !t.is_null()) {
        if t.as_str().is_none() || t.as_str() != session.tenant.as_deref() {
            return Some(shown_tenant(t.as_str()));
        }
    }
    if let Some(op) = args.get("op").filter(|op| op.is_object()) {
        if let Some(named) = foreign_tenant(op, session) {
            return Some(named);
        }
    }
    args.get("operations")
        .and_then(J::as_array)
        .and_then(|ops| ops.iter().find_map(|op| foreign_tenant(op, session)))
}

/// A tenant as a refusal or an audit line may show it: the name when plain, else `<not plain>`.
pub(crate) fn shown_tenant(t: Option<&str>) -> String {
    t.filter(|t| crate::audit::plain(t))
        .unwrap_or("<not plain>")
        .to_string()
}

/// Is the caller the platform's own view: an admin, or the local operator (no roles, and not a
/// network call: the server marks every one of those, and a user left with no roles is no one)?
pub(crate) fn platform_caller(args: &J) -> bool {
    let roles = subject_of(args).roles;
    roles.iter().any(|r| r == "admin") || (roles.is_empty() && !crate::confine::is_confined(args))
}

pub(crate) fn subject_of(args: &J) -> Subject {
    let name = args
        .get("subject")
        .and_then(|s| s.as_str())
        .unwrap_or("mcp-agent");
    let roles: Vec<String> = args
        .get("roles")
        .and_then(|r| r.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|x| x.as_str().map(String::from))
                .collect()
        })
        // justified: absent roles param → empty role list
        .unwrap_or_default();
    // R9: tenant scope from the session-injected args (None = unscoped).
    let tenant = args
        .get("tenant")
        .and_then(|t| t.as_str())
        .map(String::from);
    Subject::scoped(name.into(), roles, tenant)
}

// ---------------------------------------------------------------------------
// Enterprise OIDC (Task 5): the login-flow registry + the shared user store.
// ---------------------------------------------------------------------------

use crate::users::UserStore;
use base64::Engine as _;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

/// What the IdP callback must resume: the MCP client's authorize request
/// the redirect interrupted (the password form's POST equivalent).
pub(crate) struct PendingAuthorize {
    pub(crate) client_id: String,
    pub(crate) redirect_uri: String,
    pub(crate) code_challenge: String,
    /// the MCP client's state, echoed back with the code
    pub(crate) state: Option<String>,
    pub(crate) resource: String,
    pub(crate) scope: String,
}

/// One in-flight SSO login: the PKCE verifier, plus what to resume.
pub(crate) struct OidcFlow {
    pub(crate) verifier: String,
    pub(crate) resume: Option<PendingAuthorize>,
    created: Instant,
}

/// Flow states by state token — in memory, like the OAuth codes.
pub(crate) struct OidcFlows {
    flows: Mutex<HashMap<String, OidcFlow>>,
}

/// A flow state is good for ten minutes (the OAuth codes' TTL).
const FLOW_TTL: Duration = Duration::from_secs(600);

impl OidcFlows {
    /// Register a flow → its state token (fresh 256-bit randomness).
    pub(crate) fn begin(&self, verifier: String, resume: Option<PendingAuthorize>) -> String {
        let mut raw = [0u8; 32];
        // getrandom fails only without an OS entropy source — unrecoverable
        getrandom::getrandom(&mut raw).expect("OS randomness");
        let state = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(raw);
        // justified: Mutex poison is unrecoverable
        let mut flows = self.flows.lock().unwrap();
        flows.retain(|_, f| f.created.elapsed() < FLOW_TTL);
        flows.insert(
            state.clone(),
            OidcFlow {
                verifier,
                resume,
                created: Instant::now(),
            },
        );
        state
    }

    /// Take (and invalidate) a flow by state — single use.
    pub(crate) fn take(&self, state: &str) -> Option<OidcFlow> {
        // justified: Mutex poison is unrecoverable
        self.flows
            .lock()
            .unwrap()
            .remove(state)
            .filter(|f| f.created.elapsed() < FLOW_TTL)
    }
}

/// The process-wide flow registry (one serve per process).
pub(crate) fn oidc_flows() -> &'static OidcFlows {
    static FLOWS: OnceLock<OidcFlows> = OnceLock::new();
    FLOWS.get_or_init(|| OidcFlows {
        flows: Mutex::new(HashMap::new()),
    })
}

/// The process-wide user store: the serve path opens it once (main.rs owns
/// the startup open/seed/refuse); None in community mode.
static USERS: OnceLock<Option<Arc<Mutex<UserStore>>>> = OnceLock::new();

/// Publish the store handle main.rs opened and seeded at startup (final
/// review I-1): the process-wide handle every gate reads. main.rs exits on
/// a startup open/seed failure, so a published handle is always a working
/// store — and the gates hold on every serve surface, MCP over TCP with or
/// without a metrics listener.
pub(crate) fn set_users(store: Arc<Mutex<UserStore>>) {
    USERS.get_or_init(|| Some(store));
}

/// The shared store, once the serve path has opened it.
pub(crate) fn users() -> Option<Arc<Mutex<UserStore>>> {
    USERS.get().cloned().flatten()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn specs(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    /// AK-5: a tenant's token can be added and revoked on a running server. The table is replaced as a whole from new specs; a malformed replacement
    /// changes nothing; `still_holds` is how an open connection learns its token was revoked or re-issued with other roles.
    #[test]
    fn network_call_uses_the_session_run() {
        let mut session = McpSession::default();
        let request = json!({"run_id": "another-run"});
        let mut args = request.clone();
        fill_identity(&mut args, &session, true);
        assert!(args.get("run_id").is_none());
        session.run_id = Some("active-run".into());
        let mut args = request.clone();
        fill_identity(&mut args, &session, true);
        assert_eq!(args["run_id"], "active-run");
        let mut args = request;
        fill_identity(&mut args, &session, false);
        assert_eq!(args["run_id"], "another-run");
    }

    #[test]
    fn the_token_table_is_replaced_whole_and_a_bad_replacement_changes_nothing() {
        let t = TcpAuthTable::parse(&specs(&["tok-a:acme:agent", "tok-b:globex:agent"])).unwrap();
        let a = t.lookup("tok-a").unwrap();
        assert!(t.still_holds("tok-a", &a));
        // add a tenant, revoke another, change a third's roles in one replacement
        t.replace_from_specs(&specs(&["tok-a:acme:agent,extra", "tok-c:initech:agent"]))
            .unwrap();
        assert!(
            t.lookup("tok-b").is_none(),
            "a revoked token must stop resolving"
        );
        assert!(t.lookup("tok-c").is_some(), "a new token must resolve");
        assert!(
            !t.still_holds("tok-a", &a),
            "a token re-issued with other roles is not the identity the connection was admitted as"
        );
        assert!(!t.still_holds("tok-b", &t.lookup("tok-c").unwrap()));
        // a malformed replacement is refused and the table is untouched
        let before = t.lookup("tok-c").unwrap();
        assert!(t.replace_from_specs(&specs(&["tok-d:acme:"])).is_err());
        assert!(t
            .replace_from_specs(&specs(&["same:a:agent", "same:b:agent"]))
            .is_err());
        assert_eq!(t.lookup("tok-c").unwrap(), before);
        assert!(t.lookup("tok-d").is_none() && t.lookup("same").is_none());
        // an empty replacement is allowed (every token revoked)
        t.replace_from_specs(&[]).unwrap();
        assert!(t.lookup("tok-c").is_none());
    }

    /// AK-5: the token file is read again while the server runs. One poll: unchanged text does nothing, a good change replaces the table, a malformed,
    /// empty or unreadable file changes nothing (a half-written file must never revoke every tenant).
    #[test]
    fn the_token_file_is_reloaded_and_a_bad_file_is_ignored() {
        let dir = std::env::temp_dir().join(format!("aikoql-tokfile-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("tokens");
        let path = f.to_str().unwrap();
        std::fs::write(&f, "# tenants\ntok-a:acme:agent\n\ntok-b:globex:agent\n").unwrap();
        let text = std::fs::read_to_string(&f).unwrap();
        let table = TcpAuthTable::parse(&TcpAuthTable::specs_from_file_text(&text)).unwrap();
        let mut last = text;
        let mut refused = String::new();
        assert!(table.lookup("tok-a").is_some() && table.lookup("tok-b").is_some());
        assert_eq!(
            reload_token_file_once(path, &table, &mut last, &mut refused),
            Reload::Unchanged
        );
        // add one tenant, revoke another
        std::fs::write(&f, "tok-a:acme:agent\ntok-c:initech:agent\n").unwrap();
        assert_eq!(
            reload_token_file_once(path, &table, &mut last, &mut refused),
            Reload::Reloaded(2)
        );
        assert!(table.lookup("tok-b").is_none() && table.lookup("tok-c").is_some());
        // a malformed line, an empty file and a missing file leave the table as it was; the text of the file is not in the outcome
        for bad in [
            "tok-d:acme:\n",
            "",
            "# only a comment\n",
            "dup:a:agent\ndup:b:agent\n",
        ] {
            std::fs::write(&f, bad).unwrap();
            let out = reload_token_file_once(path, &table, &mut last, &mut refused);
            assert!(
                matches!(out, Reload::Refused | Reload::Unchanged),
                "{bad:?}: {out:?}"
            );
            assert!(!format!("{out:?}").contains("dup") && !format!("{out:?}").contains("tok-d"));
            assert!(
                table.lookup("tok-a").is_some() && table.lookup("tok-c").is_some(),
                "{bad:?} changed the table"
            );
        }
        // the same bad file is reported once, not on every poll
        std::fs::write(&f, "tok-d:acme:\n").unwrap();
        assert_eq!(
            reload_token_file_once(path, &table, &mut last, &mut refused),
            Reload::Refused
        );
        assert_eq!(
            reload_token_file_once(path, &table, &mut last, &mut refused),
            Reload::Unchanged
        );
        std::fs::remove_file(&f).unwrap();
        assert_eq!(
            reload_token_file_once(path, &table, &mut last, &mut refused),
            Reload::Unchanged
        );
        assert!(table.lookup("tok-a").is_some());
        // a good file again is picked up after the bad ones (the bad text was not remembered as the last good one)
        std::fs::write(&f, "tok-z:zeta:agent\n").unwrap();
        assert_eq!(
            reload_token_file_once(path, &table, &mut last, &mut refused),
            Reload::Reloaded(1)
        );
        assert!(table.lookup("tok-z").is_some() && table.lookup("tok-a").is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn token_file_text_is_one_spec_per_line() {
        let t = TcpAuthTable::specs_from_file_text("  tok:acme:agent  \n# c\n\n\tother::admin\n");
        assert_eq!(t, ["tok:acme:agent", "other::admin"]);
        assert_eq!(
            TcpAuthTable::specs_from_file_text("tok::admin"),
            ["tok::admin"],
            "the one-spec file this variable always took"
        );
    }

    #[test]
    fn tcp_token_parse_valid_specs() {
        let t =
            TcpAuthTable::parse(&specs(&["s3cret:acme:admin,viewer", "tok2::operator"])).unwrap();
        let a = t.lookup("s3cret").unwrap();
        assert_eq!(a.tenant.as_deref(), Some("acme"));
        assert_eq!(a.roles, vec!["admin".to_string(), "viewer".to_string()]);
        let b = t.lookup("tok2").unwrap();
        assert_eq!(b.tenant, None);
        assert_eq!(b.roles, vec!["operator".to_string()]);
        assert!(t.lookup("nope").is_none());
        // Empty role segments are filtered, not an error.
        assert!(TcpAuthTable::parse(&specs(&["tok:a:admin,,"])).is_ok());
    }

    #[test]
    fn tcp_token_parse_rejects_bad_specs() {
        // No roles section → fail-closed.
        assert!(TcpAuthTable::parse(&specs(&["tok:acme"])).is_err());
        // Empty roles section → fail-closed.
        assert!(TcpAuthTable::parse(&specs(&["tok:acme:"])).is_err());
        // Empty token.
        assert!(TcpAuthTable::parse(&specs(&[":acme:admin"])).is_err());
        // Duplicate token.
        assert!(TcpAuthTable::parse(&specs(&["tok:a:admin", "tok:b:viewer"])).is_err());
    }

    #[test]
    fn tcp_token_agent_entry_is_not_a_role() {
        // MEM-AGENT: `agent=NAME` names the agent; it is never a role
        let t = TcpAuthTable::parse(&specs(&["tok:acme:editor,agent=alice"])).unwrap();
        assert_eq!(t.lookup("tok").unwrap().roles, vec!["editor".to_string()]);
        assert_eq!(t.lookup("tok").unwrap().agent, "alice");
        // a role with a colon is still one role
        let t = TcpAuthTable::parse(&specs(&["r:acme:scope:read"])).unwrap();
        assert_eq!(t.lookup("r").unwrap().roles, vec!["scope:read".to_string()]);
        assert_eq!(t.lookup("r").unwrap().agent, DEFAULT_TCP_AGENT);
        // fail-closed: an agent but no role, an empty or repeated agent, a bad name
        for bad in [
            "tok:acme:agent=alice",
            "tok:acme:editor,agent=",
            "tok:acme:editor,agent=a,agent=b",
            "tok:acme:editor,agent=a b",
        ] {
            assert!(TcpAuthTable::parse(&specs(&[bad])).is_err(), "{bad}");
        }
    }

    #[test]
    fn forced_injection_overrides_identity() {
        let mut s = McpSession {
            trust_mode: TrustMode::Tcp,
            tool_groups: Default::default(),
            agent_id: "tcp-agent".into(),
            tenant: Some("acme".into()),
            roles: vec!["viewer".into()],
            ..Default::default()
        };
        let args = json!({"subject": "mallory", "roles": ["admin"], "tenant": "other", "x": 1,
                          "agent_id": "mallory"});
        let f = inject_session_forced(&args, &s);
        assert_eq!(f["subject"], "tcp-agent");
        // MEM-AGENT: an agent-scoped call cannot name another agent
        assert_eq!(f["agent_id"], "tcp-agent");
        assert!(inject_session_forced(&json!({}), &s)
            .get("agent_id")
            .is_none());
        assert_eq!(f["roles"], json!(["viewer"]));
        assert_eq!(f["tenant"], "acme");
        assert_eq!(f["x"], 1);
        // Tenant-less token strips client tenant.
        s.tenant = None;
        let f = inject_session_forced(&args, &s);
        assert!(f.get("tenant").is_none());
        // Stdio keeps fill-if-absent behavior.
        s.trust_mode = TrustMode::Stdio;
        let f = inject_for_session(&args, &s).unwrap();
        assert_eq!(f["subject"], "mallory");
    }

    /// An empty run_id is refused on every transport, as an empty tenant is; none, or a
    /// non-empty one, is set.
    #[test]
    fn an_empty_run_id_is_refused_on_every_transport() {
        for mode in [TrustMode::Stdio, TrustMode::Tcp] {
            let mut s = McpSession {
                trust_mode: mode,
                ..Default::default()
            };
            assert!(
                tool_session_init(&json!({"run_id": ""}), &mut s).is_err(),
                "{mode:?}"
            );
            assert!(
                tool_session_init(&json!({"run_id": "r1"}), &mut s).is_ok(),
                "{mode:?}"
            );
            assert_eq!(s.run_id.as_deref(), Some("r1"));
        }
    }

    /// A network call naming another tenant than its token's is refused, in its arguments and in
    /// any batch operation; naming its own tenant, or none, goes through; stdio is unchanged.
    #[test]
    fn a_network_call_naming_another_tenant_is_refused() {
        let mut s = McpSession {
            trust_mode: TrustMode::Tcp,
            tool_groups: Default::default(),
            agent_id: "tcp-agent".into(),
            tenant: Some("acme".into()),
            roles: vec!["editor".into()],
            ..Default::default()
        };
        assert!(inject_for_session(&json!({"tenant": "other"}), &s).is_err());
        assert!(inject_for_session(&json!({"tenant": 7}), &s).is_err());
        assert!(inject_for_session(
            &json!({"operations": [{"op": "get", "koid": "k"}, {"op": "get", "tenant": "other"}]}),
            &s
        )
        .is_err());
        // a txn_stage op carries its own arguments
        assert!(inject_for_session(
            &json!({"txn_id": "t", "op": {"action": "create", "tenant": "other"}}),
            &s
        )
        .is_err());
        assert_eq!(
            inject_for_session(&json!({"tenant": "acme"}), &s).unwrap()["tenant"],
            "acme"
        );
        assert_eq!(
            inject_for_session(&json!({}), &s).unwrap()["tenant"],
            "acme"
        );
        assert_eq!(
            inject_for_session(&json!({"tenant": null}), &s).unwrap()["tenant"],
            "acme"
        );
        let refused = inject_for_session(&json!({"tenant": "other"}), &s).unwrap_err();
        assert!(
            !refused.contains("acme"),
            "the refusal names no tenant but the caller's own: {refused}"
        );
        // a token without a tenant: naming one is refused too (it would be stripped, unscoped)
        s.tenant = None;
        assert!(inject_for_session(&json!({"tenant": "acme"}), &s).is_err());
        assert!(inject_for_session(&json!({}), &s).is_ok());
        // stdio: the caller's own process, its tenant argument is its choice
        s.trust_mode = TrustMode::Stdio;
        assert_eq!(
            inject_for_session(&json!({"tenant": "other"}), &s).unwrap()["tenant"],
            "other"
        );
    }

    #[test]
    fn a_network_session_forces_path_confinement_and_stdio_does_not() {
        let mut s = McpSession {
            trust_mode: TrustMode::Tcp,
            tool_groups: Default::default(),
            agent_id: "tcp-agent".into(),
            roles: vec!["admin".into()],
            ..Default::default()
        };
        // a client cannot switch confinement off, or leave it unset
        for sent in [
            json!({}),
            json!({"confine_paths": false}),
            json!({"confine_paths": "no"}),
        ] {
            assert_eq!(
                inject_for_session(&sent, &s).unwrap()["confine_paths"],
                json!(true),
                "{sent}"
            );
        }
        // the local stdio process is its own trust boundary: nothing is added
        s.trust_mode = TrustMode::Stdio;
        assert!(inject_for_session(&json!({}), &s)
            .unwrap()
            .get("confine_paths")
            .is_none());
    }

    #[test]
    fn tcp_session_init_rejects_client_agent_id() {
        let mut s = McpSession {
            trust_mode: TrustMode::Tcp,
            tool_groups: Default::default(),
            ..Default::default()
        };
        // The auth gate sets this on successful token verify (see
        // handle_tcp_client); mirror that flow here.
        s.agent_id = "tcp-agent".into();
        let err = tool_session_init(&json!({"agent_id": "mallory"}), &mut s);
        assert!(err.is_err());
        // run_id-only init succeeds and keeps server identity.
        let ok = tool_session_init(&json!({"run_id": "r7"}), &mut s).unwrap();
        assert_eq!(s.agent_id, "tcp-agent".to_string());
        assert_eq!(s.run_id.as_deref(), Some("r7"));
        assert_eq!(ok["session"]["agent_id"], "tcp-agent");
    }
}
