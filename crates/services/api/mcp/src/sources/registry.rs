//! AIKOQL-001: runtime source registration. `source_register`, `source_update`, `source_remove`
//! (MCP) and `POST /api/v1/sources/{register,update,remove}` (REST) add, change and remove a
//! source in the caller's tenant while the server runs. Admin only.
//!
//! - A registration is the same [`SourceConfig`] a `[[sources]]` entry is, checked by the same
//!   rules. Its secret is named by reference only: `env:NAME` or `file:/path`, each inside the
//!   operator's `[source_registration]` allow-list for the caller's scope. A literal connection
//!   string or credential in any field is refused, and no reply, error, audit line or stored
//!   record ever holds a secret's value.
//! - The connection is tested (a schema read) before anything is stored; a failed test stores
//!   nothing.
//! - It is stored as an `aikoql:source-registration` record through the kernel's own registry
//!   writer, which no ordinary write can reach, so it survives a restart, rides backups and
//!   replication, and its history is the registration's audit trail. Removal is a new version.
//! - Every reader of sources ([`super::configured`]) reads the store on each call, so discovery,
//!   import and the rest see a registration at once, with no restart. A call resolves its source
//!   when it starts: an update applies to calls that start after it.

use super::introspect::{introspect_with, scrub, secrets_in, Mode};
use super::{
    args_obj, audit, file_path_ok, from_file, registration_policy, tenant_arg, RegistrationPolicy,
    SourceConfig, SourceKind, INVALID, NOT_FOUND,
};
use crate::error_codes::FAILED_PRECONDITION;
use crate::{json, Kernel, KnowledgeContext, Subject, Value, J};
use aikoql_kernel::knowledge::governance::{source_registration_koid, SOURCE_REGISTRATION_TYPE};
use aikoql_kernel::{KError, KnowledgeObject, PropertyMap};
use sha2::{Digest, Sha256};
use std::path::PathBuf;

const ACTIVE: &str = "active";
const REMOVED: &str = "removed";

/// The keys a registration takes beside its identity.
const CONFIG_KEYS: &[&str] = &[
    "name",
    "kind",
    "connection",
    "database",
    "sample_limit",
    "max_containers",
    "timeout_secs",
    "import_max_rows",
    "profile_max_bytes",
    "exclude",
    "reveal",
    "admit_reserved",
];
/// What the session puts into every call.
const IDENTITY_KEYS: &[&str] = &["subject", "roles", "tenant", "run_id", "confine_paths"];

fn system(tenant: Option<&str>) -> Subject {
    let s = Subject::with_roles("source-registry", &["admin"]).internal();
    match tenant {
        Some(t) => s.in_tenant(t),
        None => s,
    }
}

fn text<'a>(ko: &'a KnowledgeObject, key: &str) -> Option<&'a str> {
    match ko.properties.get(key) {
        Some(Value::Text(s)) => Some(s.as_str()),
        _ => None,
    }
}

/// An active registration as the source it registers, in its record's tenant. A record that no
/// longer decodes or validates is left out and logged, never served.
pub(super) fn decode(ko: &KnowledgeObject) -> Option<SourceConfig> {
    if text(ko, "state") != Some(ACTIVE) {
        return None;
    }
    let tenant = ko.metadata.tenant.clone();
    let cfg = text(ko, "config")
        .and_then(|c| serde_json::from_str::<SourceConfig>(c).ok())
        .map(|c| SourceConfig {
            tenant,
            registered: true,
            ..c
        })
        .filter(|c| c.validate().is_ok() && text(ko, "name") == Some(c.name.as_str()));
    if cfg.is_none() {
        tracing::warn!(koid = %ko.koid.to_hex(), "a source registration does not decode; it is not served");
    }
    cfg
}

pub(super) fn trusted_decode(
    k: &Kernel,
    ko: &KnowledgeObject,
) -> Result<Option<SourceConfig>, String> {
    match k
        .source_registration_trust_version(&ko.koid)
        .map_err(|e| e.to_string())?
    {
        Some(first) if first > 0 && first <= ko.version => {
            let Some(cfg) = decode(ko) else {
                return Ok(None);
            };
            let id = k
                .source_registration_name_koid(cfg.tenant.as_deref(), &cfg.name)
                .map_err(|e| e.to_string())?
                .unwrap_or_else(|| source_registration_koid(cfg.tenant.as_deref(), &cfg.name));
            Ok((id == ko.koid).then_some(cfg))
        }
        _ => Ok(None),
    }
}

/// Every active registration in one tenant with its record version, ordered by name.
pub(crate) fn registrations_for(
    k: &Kernel,
    tenant: Option<&str>,
) -> Result<Vec<(SourceConfig, u64)>, String> {
    const PAGE: usize = 128;
    const MAX_SCOPE: usize = 256;
    let mut out = Vec::new();
    let mut after = None;
    let mut examined = 0usize;
    loop {
        let page = k
            .active_source_registration_page(tenant, after.as_ref(), PAGE)
            .map_err(|e| e.to_string())?;
        if page.koids.is_empty() {
            break;
        }
        examined += page.koids.len();
        if examined > MAX_SCOPE {
            return Err(precondition(
                "source registry exceeds 256 names in this tenant".into(),
            ));
        }
        after = page.koids.last().cloned();
        for koid in page.koids {
            match k.get(KnowledgeContext::from(system(tenant)), &koid) {
                Ok(ko) => {
                    if let Some(cfg) = trusted_decode(k, &ko)? {
                        out.push((cfg, ko.version));
                    }
                }
                Err(KError::NotFound(_)) => {} // stale index entry from a prior retype
                Err(e) => return Err(e.to_string()),
            }
        }
        if after.is_none() {
            break;
        }
    }
    out.sort_by(|(a, _), (b, _)| (&a.tenant, &a.name).cmp(&(&b.tenant, &b.name)));
    Ok(out)
}

fn registration_capacity(k: &Kernel, tenant: Option<&str>) -> Result<(), String> {
    let page = k
        .active_source_registration_page(tenant, None, 256)
        .map_err(|e| e.to_string())?;
    if page.koids.len() >= 256 {
        return Err(precondition(
            "source registry is full (256 names per tenant)".into(),
        ));
    }
    Ok(())
}

/// Every active registration, as sources.
pub(crate) fn registered_for(
    k: &Kernel,
    tenant: Option<&str>,
) -> Result<Vec<SourceConfig>, String> {
    Ok(registrations_for(k, tenant)?
        .into_iter()
        .map(|(c, _)| c)
        .collect())
}

/// The registration record of `name` in `tenant`, active or removed.
pub(super) fn head(
    k: &Kernel,
    tenant: Option<&str>,
    name: &str,
) -> Result<Option<KnowledgeObject>, String> {
    let indexed = k
        .source_registration_name_koid(tenant, name)
        .map_err(|e| e.to_string())?;
    let koid = indexed.unwrap_or_else(|| source_registration_koid(tenant, name));
    match k.get(KnowledgeContext::from(system(tenant)), &koid) {
        Ok(ko) => Ok(Some(ko)),
        Err(KError::NotFound(_)) => Ok(None),
        Err(e) => Err(e.to_string()),
    }
}

/// How a source names its secret, as a reply or a list shows it: the reference, never the value.
pub(crate) fn reference(s: &SourceConfig) -> String {
    match &s.url_file {
        Some(f) => format!("file:{f}"),
        None => format!("env:{}", s.url_env),
    }
}

fn in_file(tenant: Option<&str>, name: &str) -> bool {
    from_file()
        .iter()
        .any(|s| s.name == name && s.tenant.as_deref() == tenant)
}

fn precondition(what: String) -> String {
    format!("{FAILED_PRECONDITION}: {what}")
}

/// A value that looks like a connection string or a credential rather than a name.
fn looks_secret(s: &str) -> bool {
    let l = s.to_ascii_lowercase();
    l.contains("://")
        || !secrets_in(s).is_empty()
        // A colon after the last path separator is userinfo (`DOMAIN\user:pass@host`);
        // a colon before it is a scheme or Windows drive (`file:C:\dir@name`).
        || s.split_once('@').is_some_and(|(user, _)| {
            user.rfind(':').is_some_and(|colon| {
                user.rfind(['/', '\\']).is_none_or(|separator| colon > separator)
            })
        })
        || [
            "password=",
            "passwd=",
            "pwd=",
            "secret=",
            "token=",
            "apikey=",
            "api_key=",
        ]
        .iter()
        .any(|k| l.contains(k))
}

#[cfg(test)]
#[test]
fn windows_file_reference_is_not_a_credential_but_domain_userinfo_is() {
    assert!(!looks_secret(r"file:C:\sources\dir@name\crm.url"));
    assert!(looks_secret(r"DOMAIN\user:password@host"));
}

/// Refuses a literal secret anywhere in the arguments, naming the field, never the value. Over
/// stdio the caller also chooses its tenant and subject, so those are checked too; a network
/// session's are its token's.
fn refuse_literals(args: &J) -> Result<(), String> {
    let o = args_obj(args)?;
    let stdio = !crate::confine::is_confined(args);
    fn any_secret(v: &J) -> bool {
        match v {
            J::String(s) => looks_secret(s),
            J::Array(a) => a.iter().any(any_secret),
            J::Object(m) => m.iter().any(|(k, v)| looks_secret(k) || any_secret(v)),
            _ => false,
        }
    }
    for (key, v) in o {
        let identity = IDENTITY_KEYS.contains(&key.as_str());
        if (identity && !(stdio && matches!(key.as_str(), "tenant" | "subject")))
            || key == "expected_version"
        {
            continue;
        }
        if any_secret(v) {
            let field = CONFIG_KEYS
                .iter()
                .chain(&["tenant", "subject"])
                .find(|k| **k == key)
                .copied()
                .unwrap_or("an argument");
            return Err(format!(
                "{INVALID}{field} holds what looks like a connection string or credential; \
                 name a secret by reference only (connection: env:NAME or file:/path)"
            ));
        }
    }
    Ok(())
}

/// Refuses an argument the tool does not take, without echoing it.
fn refuse_unknown(o: &serde_json::Map<String, J>, extra: &[&str]) -> Result<(), String> {
    let known =
        |k: &str| CONFIG_KEYS.contains(&k) || IDENTITY_KEYS.contains(&k) || extra.contains(&k);
    if o.keys().any(|k| !known(k)) {
        return Err(format!(
            "{INVALID}unknown argument; a registration takes {}",
            CONFIG_KEYS.join(", ")
        ));
    }
    Ok(())
}

/// The allow-list entries that serve `tenant`: with `{tenant}` replaced for a tenant, the entries
/// without it for the untenanted scope. A tenant name `fits` refuses yields no entry.
fn entries_for(list: &[String], tenant: Option<&str>, fits: impl Fn(&str) -> bool) -> Vec<String> {
    list.iter()
        .filter_map(|e| match (tenant, e.contains("{tenant}")) {
            (Some(t), true) if fits(t) => Some(e.replace("{tenant}", t)),
            (None, false) => Some(e.clone()),
            _ => None,
        })
        .collect()
}

/// Whether `env:name` is inside the allow-list for `tenant`. An untenanted entry allows any longer
/// name it starts; a `{tenant}` entry allows exactly its expanded prefix plus a suffix holding no
/// `_`, so a tenant whose name extends another's (`a`, `a_b`) never names the other's variables.
/// [`RegistrationPolicy::validate`] keeps the `{tenant}` entries to shapes where that holds.
pub(crate) fn env_allowed(policy: &RegistrationPolicy, tenant: Option<&str>, name: &str) -> bool {
    let word = |t: &str| t.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
    entries_for(&policy.env_prefixes, tenant, word)
        .iter()
        .any(|p| match name.strip_prefix(p.as_str()) {
            Some(rest) => !rest.is_empty() && (tenant.is_none() || !rest.contains('_')),
            None => false,
        })
}

/// The directories the allow-list gives `tenant`'s secret files, as the operator wrote them.
fn file_entries(policy: &RegistrationPolicy, tenant: Option<&str>) -> Vec<String> {
    let part = |t: &str| {
        t != "."
            && t != ".."
            && t.chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
    };
    let entries = entries_for(&policy.file_dirs, tenant, part);
    // Windows canonical paths use the verbatim `\\?\` prefix. Within such a path,
    // a `/` in the operator's configured suffix is not treated as a separator by
    // component comparisons. Normalize before both the written-path and canonical
    // containment checks.
    #[cfg(windows)]
    let entries = entries.into_iter().map(|d| d.replace('/', "\\")).collect();
    entries
}

/// The canonical directories the allow-list gives `tenant`'s secret files.
pub(crate) fn file_dirs_for(policy: &RegistrationPolicy, tenant: Option<&str>) -> Vec<PathBuf> {
    file_entries(policy, tenant)
        .iter()
        .filter_map(|d| std::fs::canonicalize(d).ok())
        .collect()
}

/// `path` strictly inside one of `dirs`.
fn inside(path: &std::path::Path, dirs: &[PathBuf]) -> bool {
    dirs.iter().any(|d| path.starts_with(d) && path != d)
}

/// A canonical Windows allow-list directory has a verbatim prefix, while a caller may
/// write the equivalent ordinary drive or UNC path. Both spellings must pass the
/// lexical precheck; the canonical check below still decides the final containment.
#[cfg(windows)]
fn written_forms(dir: &std::path::Path) -> Vec<PathBuf> {
    let mut forms = vec![dir.to_path_buf()];
    if let Some(rest) = dir.to_str().and_then(|d| d.strip_prefix(r"\\?\")) {
        if let Some(unc) = rest.strip_prefix("UNC\\") {
            forms.push(PathBuf::from(format!(r"\\{unc}")));
        } else {
            forms.push(PathBuf::from(rest));
        }
    }
    forms
}

#[cfg(all(test, windows))]
#[test]
fn written_forms_accepts_ordinary_drive_and_unc_spellings() {
    let drive = written_forms(std::path::Path::new(r"\\?\C:\sources\acme"));
    assert!(inside(
        std::path::Path::new(r"C:\sources\acme\crm.url"),
        &drive
    ));
    let unc = written_forms(std::path::Path::new(r"\\?\UNC\server\share\sources"));
    assert!(inside(
        std::path::Path::new(r"\\server\share\sources\crm.url"),
        &unc
    ));
}

/// The secret reference `conn` as `(url_env, url_file)`, once it is inside the allow-list for
/// `tenant`. The file is named by its canonical path. No error echoes the reference.
fn parse_reference(
    conn: &str,
    tenant: Option<&str>,
    policy: &RegistrationPolicy,
) -> Result<(String, Option<String>), String> {
    let not_allowed = |what: &str| {
        Err(format!(
            "{INVALID}connection: the {what} is not in the server's allow-list \
             ([source_registration] for this scope)"
        ))
    };
    if let Some(name) = conn.strip_prefix("env:") {
        if !super::env_name_ok(name) {
            return Err(format!(
                "{INVALID}connection: env: must name an environment variable ([A-Za-z_][A-Za-z0-9_]*)"
            ));
        }
        return match env_allowed(policy, tenant, name) {
            true => Ok((name.to_string(), None)),
            false => not_allowed("environment variable"),
        };
    }
    if let Some(path) = conn.strip_prefix("file:") {
        if !file_path_ok(path) {
            return Err(format!(
                "{INVALID}connection: file: must name an absolute path with no '.' or '..' part"
            ));
        }
        let unreadable = || Err(format!("{INVALID}connection: the file can't be read"));
        let dirs = file_dirs_for(policy, tenant);
        // the path as written is checked before anything about it is looked up, so a path outside
        // the allow-list gets one answer whether or not it exists
        let written: Vec<PathBuf> = file_entries(policy, tenant)
            .into_iter()
            .flat_map(|d| {
                #[cfg(windows)]
                {
                    written_forms(std::path::Path::new(&d))
                }
                #[cfg(not(windows))]
                {
                    vec![PathBuf::from(d)]
                }
            })
            .chain(dirs.iter().flat_map(|d| {
                #[cfg(windows)]
                {
                    written_forms(d)
                }
                #[cfg(not(windows))]
                {
                    vec![d.clone()]
                }
            }))
            .collect();
        if !inside(std::path::Path::new(path), &written) {
            return not_allowed("file");
        }
        let Ok(canonical) = std::fs::canonicalize(path) else {
            return unreadable();
        };
        if !inside(&canonical, &dirs) {
            return not_allowed("file");
        }
        let Some(c) = canonical.to_str() else {
            return unreadable();
        };
        // the same open and checks every later read makes
        if super::read_secret_file("new", c, Some(&dirs)).is_err() {
            return Err(format!(
                "{INVALID}connection: the file must be a readable regular file of at most {} bytes",
                super::MAX_SECRET_FILE
            ));
        }
        return Ok((String::new(), Some(c.to_string())));
    }
    Err(format!(
        "{INVALID}connection must be a reference, env:NAME or file:/absolute/path; \
         a literal connection string or secret is refused"
    ))
}

/// The `name` argument, once it is a source name: no error echoes one that is not.
fn source_name(o: &serde_json::Map<String, J>) -> Result<String, String> {
    match o.get("name").and_then(J::as_str) {
        Some(n) if super::source_name_ok(n) => Ok(n.to_string()),
        _ => Err(format!(
            "{INVALID}name must be 1-64 characters of [A-Za-z0-9_-]"
        )),
    }
}

fn kind_of(v: &J) -> Result<SourceKind, String> {
    match v.as_str() {
        Some("postgres") => Ok(SourceKind::Postgres),
        Some("mongodb") => Ok(SourceKind::Mongodb),
        Some("neo4j") => Ok(SourceKind::Neo4j),
        Some("sqlite") => Ok(SourceKind::Sqlite),
        Some("clickhouse") => Ok(SourceKind::Clickhouse),
        _ => Err(format!(
            "{INVALID}kind must be one of postgres, mongodb, neo4j, sqlite, clickhouse"
        )),
    }
}

fn names_map(
    v: &J,
    field: &str,
) -> Result<std::collections::BTreeMap<String, Vec<String>>, String> {
    let bad = || format!("{INVALID}{field} must map container names to lists of column names");
    let mut out = std::collections::BTreeMap::new();
    for (t, cols) in v.as_object().ok_or_else(bad)? {
        let cols = cols
            .as_array()
            .ok_or_else(bad)?
            .iter()
            .map(|c| c.as_str().map(String::from).ok_or_else(bad))
            .collect::<Result<Vec<_>, _>>()?;
        out.insert(t.clone(), cols);
    }
    Ok(out)
}

/// The configuration the arguments describe, over `base` (a new registration's defaults, or the
/// registration an update changes). Every type is checked here, so no parser error ever echoes a
/// value; `validate` then checks the ranges and names, as for the server's file.
fn config_from(
    o: &serde_json::Map<String, J>,
    mut cfg: SourceConfig,
    policy: &RegistrationPolicy,
) -> Result<SourceConfig, String> {
    let int = |key: &str| -> Result<Option<u64>, String> {
        match o.get(key) {
            None | Some(J::Null) => Ok(None),
            Some(v) => v
                .as_u64()
                .map(Some)
                .ok_or_else(|| format!("{INVALID}{key} must be a positive integer")),
        }
    };
    let small = |key: &str, v: u64| -> Result<u32, String> {
        u32::try_from(v).map_err(|_| format!("{INVALID}{key} is out of range"))
    };
    if let Some(c) = o.get("connection").filter(|c| !c.is_null()) {
        let c = c
            .as_str()
            .ok_or_else(|| format!("{INVALID}connection must be a string"))?;
        (cfg.url_env, cfg.url_file) = parse_reference(c, cfg.tenant.as_deref(), policy)?;
    }
    match o.get("database") {
        None => {}
        Some(J::Null) => cfg.database = None,
        Some(J::String(d)) => cfg.database = Some(d.clone()),
        Some(_) => return Err(format!("{INVALID}database must be a string")),
    }
    if let Some(v) = int("sample_limit")? {
        cfg.sample_limit = small("sample_limit", v)?;
    }
    if let Some(v) = int("max_containers")? {
        cfg.max_containers = small("max_containers", v)?;
    }
    if let Some(v) = int("timeout_secs")? {
        cfg.timeout_secs = v;
    }
    if let Some(v) = int("import_max_rows")? {
        cfg.import_max_rows = v;
    }
    if let Some(v) = int("profile_max_bytes")? {
        cfg.profile_max_bytes = v;
    }
    for (key, slot) in [
        ("exclude", &mut cfg.exclude),
        ("reveal", &mut cfg.reveal),
        ("admit_reserved", &mut cfg.admit_reserved),
    ] {
        if let Some(v) = o.get(key).filter(|v| !v.is_null()) {
            *slot = names_map(v, key)?;
        }
    }
    cfg.validate().map_err(|e| format!("{INVALID}{e}"))?;
    Ok(cfg)
}

/// A new registration's starting point: the `[[sources]]` defaults.
fn defaults(name: String, kind: SourceKind, tenant: Option<String>) -> SourceConfig {
    SourceConfig {
        name,
        kind,
        url_env: String::new(),
        url_file: None,
        registered: true,
        database: None,
        tenant,
        sample_limit: super::d_sample(),
        max_containers: super::d_containers(),
        timeout_secs: super::d_timeout(),
        import_max_rows: super::d_rows(),
        profile_max_bytes: super::d_profile_bytes(),
        exclude: Default::default(),
        reveal: Default::default(),
        admit_reserved: Default::default(),
    }
}

/// The source's configuration as stored: everything but its tenant, which is the record's.
fn stored_config(cfg: &SourceConfig) -> Result<String, String> {
    serde_json::to_string(&SourceConfig {
        tenant: None,
        ..cfg.clone()
    })
    .map_err(|e| e.to_string())
}

fn fingerprint(config: &str) -> String {
    Sha256::digest(config.as_bytes())
        .iter()
        .take(8)
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Reads the source's schema once through its reference: the registration's connection test.
/// The error is scrubbed of the connection string; nothing is stored either way.
fn test_connection(cfg: &SourceConfig) -> Result<usize, String> {
    let failed = |e: String| {
        format!(
            "source {}: connection test failed, nothing was stored: {e}",
            cfg.name
        )
    };
    let conn = cfg.connection().map_err(failed)?;
    introspect_with(cfg, &conn, Mode::Schema)
        .map(|m| m.containers.len())
        .map_err(|e| scrub(&failed(e), &conn))
}

/// The caller as the registry's writer: its own name, in its tenant, acting as the admin the
/// role gate already checked it is.
fn actor(args: &J, tenant: Option<&str>) -> Result<Subject, String> {
    let caller = crate::session::subject_of(args);
    if !crate::session::platform_caller(args) {
        return Err("capability denied: source registration requires the admin role".into());
    }
    Ok(Subject::scoped(
        caller.name,
        vec!["admin".to_string()],
        tenant.map(String::from),
    ))
}

fn write(
    k: &Kernel,
    who: &Subject,
    cfg: &SourceConfig,
    expected: u64,
    state: &str,
    op: &str,
    check: &dyn Fn() -> Result<(), String>,
) -> Result<(u64, String), String> {
    let config = stored_config(cfg)?;
    let fp = fingerprint(&config);
    let mut props = PropertyMap::new();
    for (key, v) in [
        ("name", cfg.name.as_str()),
        ("kind", cfg.kind.as_str()),
        ("connection", reference(cfg).as_str()),
        ("config", config.as_str()),
        ("state", state),
        ("operation", op),
        ("actor", who.name.as_str()),
        ("fingerprint", fp.as_str()),
    ] {
        props.insert(key.into(), Value::Text(v.into()));
    }
    props.insert("schema_version".into(), Value::Int(1));
    // `check` runs under the commit lock; its refusal comes back as it said it
    let refusal = std::cell::RefCell::new(None);
    let guard = || {
        check().map_err(|e| {
            *refusal.borrow_mut() = Some(e);
            KError::InvalidObject("the registration's check refused it".into())
        })
    };
    match k.write_source_registration_checked(who, &cfg.name, expected, props, &guard) {
        Ok(r) => Ok((r.version, fp)),
        Err(_) if refusal.borrow().is_some() => Err(refusal.take().unwrap_or_default()),
        Err(KError::VersionConflict { .. }) if op == "register" => Err(precondition(format!(
            "source {} is already registered in this scope; use source_update",
            cfg.name
        ))),
        Err(e) => Err(e.to_string()),
    }
}

fn audited(
    db_path: &str,
    args: &J,
    op: &str,
    result: Result<(J, String), String>,
) -> Result<J, String> {
    // only a name that passed the name rule, and no tenant or subject shaped like a secret
    let name = args
        .get("name")
        .and_then(J::as_str)
        .filter(|n| super::source_name_ok(n))
        .unwrap_or("?");
    let tenant = match args.get("tenant").and_then(J::as_str) {
        Some(t) if looks_secret(t) => "?",
        Some(t) => t,
        None => "-",
    };
    let mut shown = args.clone();
    if shown
        .get("subject")
        .and_then(J::as_str)
        .is_some_and(looks_secret)
    {
        shown["subject"] = json!("?");
    }
    let args = &shown;
    match result {
        Ok((reply, detail)) => {
            // An exact register retry is a read of the existing record. Do not emit a
            // second registry transition in the audit trail.
            if detail == "unchanged" {
                return Ok(reply);
            }
            audit(
                db_path,
                args,
                match op {
                    "register" => "registered",
                    "update" => "updated",
                    _ => "removed",
                },
                &format!("op={op} source={name} tenant={tenant} {detail}"),
            );
            Ok(reply)
        }
        Err(e) => {
            audit(
                db_path,
                args,
                "error",
                &format!(
                    "op={op} source={name} tenant={tenant} reason={}",
                    e.chars().take(60).collect::<String>()
                ),
            );
            Err(e)
        }
    }
}

fn reply(cfg: &SourceConfig, version: u64, fp: &str) -> J {
    json!({
        "name": cfg.name,
        "kind": cfg.kind.as_str(),
        "tenant": cfg.tenant,
        "connection": reference(cfg),
        "version": version,
        "fingerprint": fp,
    })
}

/// `source_register` / `POST /api/v1/sources/register`.
pub(crate) fn tool_source_register(k: &Kernel, args: &J, db_path: &str) -> Result<J, String> {
    if let Ok(o) = args_obj(args) {
        let has_direct = o.contains_key("host") || o.contains_key("path") || o.contains_key("uri");
        if has_direct && !o.contains_key("connection") {
            return audited(db_path, args, "register", register_direct(k, args, db_path));
        }
    }
    audited(db_path, args, "register", register(k, args))
}

fn register_direct(k: &Kernel, args: &J, db_path: &str) -> Result<(J, String), String> {
    let o = args_obj(args)?;
    const DIRECT_KEYS: &[&str] = &[
        "name",
        "kind",
        "database",
        "sample_limit",
        "max_containers",
        "timeout_secs",
        "import_max_rows",
        "profile_max_bytes",
        "exclude",
        "reveal",
        "admit_reserved",
        "host",
        "port",
        "username",
        "password",
        "path",
        "uri",
        "ssl_mode",
        "tls_sni",
        "ca_cert_pem",
        "client_cert_pem",
        "client_key_pem",
    ];
    let known = |k: &str| DIRECT_KEYS.contains(&k) || IDENTITY_KEYS.contains(&k);
    if o.keys().any(|k| !known(k)) {
        return Err(format!(
            "{INVALID}unknown argument for direct source registration"
        ));
    }
    let tenant = tenant_arg(o)?;
    let who = actor(args, tenant.as_deref())?;
    let name = source_name(o)?;
    let kind = kind_of(o.get("kind").unwrap_or(&J::Null))?;
    if in_file(tenant.as_deref(), &name) {
        return Err(precondition(format!(
            "source {name} is configured in the server's file; change it there"
        )));
    }

    let opt_str = |k: &str| -> Result<Option<String>, String> {
        match o.get(k) {
            None | Some(J::Null) => Ok(None),
            Some(J::String(s)) => Ok(Some(s.clone())),
            Some(_) => Err(format!("{INVALID}{k} must be a string")),
        }
    };
    let port = match o.get("port") {
        None | Some(J::Null) => None,
        Some(v) => {
            let p = v
                .as_u64()
                .ok_or_else(|| format!("{INVALID}port must be an integer between 1 and 65535"))?;
            if p == 0 || p > 65535 {
                return Err(format!("{INVALID}port must be between 1 and 65535"));
            }
            Some(p as u16)
        }
    };
    let tls = super::direct_connect::TlsCertInputs {
        ssl_mode: opt_str("ssl_mode")?,
        tls_sni: opt_str("tls_sni")?,
        ca_cert_pem: opt_str("ca_cert_pem")?,
        client_cert_pem: opt_str("client_cert_pem")?,
        client_key_pem: opt_str("client_key_pem")?,
    };
    let database = opt_str("database")?;
    let built = if let Some(raw_uri) = opt_str("uri")? {
        super::direct_connect::build_from_uri(kind, &raw_uri, database.as_deref(), tls)
    } else {
        super::direct_connect::build_from_fields(
            kind,
            opt_str("host")?.as_deref(),
            port,
            database.as_deref(),
            opt_str("username")?.as_deref(),
            opt_str("password")?.as_deref(),
            opt_str("path")?.as_deref(),
            tls,
        )
    }
    .map_err(|e| format!("{INVALID}{e}"))?;

    let expected = match head(k, tenant.as_deref(), &name)? {
        Some(h)
            if h.metadata.type_name != SOURCE_REGISTRATION_TYPE
                || h.metadata.tenant.as_deref() != tenant.as_deref()
                || text(&h, "name") != Some(name.as_str()) =>
        {
            0
        }
        Some(h)
            if k.source_registration_trust_version(&h.koid)
                .map_err(|e| e.to_string())?
                .is_none() =>
        {
            h.version
        }
        Some(h) if text(&h, "state") == Some(REMOVED) => h.version,
        Some(_) => {
            return Err(precondition(format!(
                "source {name} is already registered in this scope; remove it first to reconnect"
            )));
        }
        None => 0,
    };
    registration_capacity(k, tenant.as_deref())?;

    super::direct_connect::install_managed_root(db_path);
    let (_dir, url_path) = super::direct_connect::persist_managed_secret(
        db_path,
        tenant.as_deref(),
        &name,
        kind,
        &built,
    )?;

    let mut cfg = defaults(name.clone(), kind, tenant.clone());
    cfg.url_env.clear();
    cfg.url_file = Some(url_path.to_string_lossy().into_owned());
    cfg.database = built.database.clone();
    if let Some(v) = o.get("sample_limit").and_then(J::as_u64) {
        cfg.sample_limit = v.clamp(1, 10_000) as u32;
    }
    if let Some(v) = o.get("max_containers").and_then(J::as_u64) {
        cfg.max_containers = v.clamp(1, 100_000) as u32;
    }
    if let Some(v) = o.get("timeout_secs").and_then(J::as_u64) {
        cfg.timeout_secs = v.clamp(1, 600);
    }
    cfg.registered = true;
    if let Err(e) = cfg.validate() {
        super::direct_connect::remove_managed_secret(db_path, tenant.as_deref(), &name);
        return Err(format!("{INVALID}{e}"));
    }
    let containers = match test_connection(&cfg) {
        Ok(n) => n,
        Err(e) => {
            super::direct_connect::remove_managed_secret(db_path, tenant.as_deref(), &name);
            return Err(e);
        }
    };
    let (version, fp) = match write(k, &who, &cfg, expected, ACTIVE, "register", &|| {
        registration_capacity(k, tenant.as_deref())
    }) {
        Ok(v) => v,
        Err(e) => {
            super::direct_connect::remove_managed_secret(db_path, tenant.as_deref(), &name);
            return Err(e);
        }
    };
    let mut out = reply(&cfg, version, &fp);
    out["tested"] = json!({"containers": containers});
    out["connection_meta"] = serde_json::to_value(&built.display).unwrap_or(J::Null);
    let detail = format!(
        "kind={} mode={} tls={} v={version} fp={fp}",
        cfg.kind.as_str(),
        built.display.mode,
        built.display.ssl_mode.as_deref().unwrap_or("default"),
    );
    Ok((out, detail))
}

fn register(k: &Kernel, args: &J) -> Result<(J, String), String> {
    let o = args_obj(args)?;
    refuse_unknown(o, &[])?;
    refuse_literals(args)?;
    let tenant = tenant_arg(o)?;
    let who = actor(args, tenant.as_deref())?;
    let name = source_name(o)?;
    let kind = kind_of(o.get("kind").unwrap_or(&J::Null))?;
    if !o.get("connection").is_some_and(J::is_string) {
        return Err(format!(
            "{INVALID}connection is required (env:NAME or file:/path)"
        ));
    }
    let cfg = config_from(
        o,
        defaults(name, kind, tenant.clone()),
        &registration_policy(),
    )?;
    if in_file(tenant.as_deref(), &cfg.name) {
        return Err(precondition(format!(
            "source {} is configured in the server's file; change it there",
            cfg.name
        )));
    }
    let expected = match head(k, tenant.as_deref(), &cfg.name)? {
        // A caller may own an unrelated object at the old predictable ID. It is not a
        // registration to reclaim; the kernel assigns a fresh ID without changing it.
        Some(h)
            if h.metadata.type_name != SOURCE_REGISTRATION_TYPE
                || h.metadata.tenant.as_deref() != tenant.as_deref()
                || text(&h, "name") != Some(cfg.name.as_str()) =>
        {
            0
        }
        // Prior releases allowed caller-created records of this type. They have no writer marker:
        // an admin reclaims the name through a full connection test and the head's version pin.
        Some(h)
            if k.source_registration_trust_version(&h.koid)
                .map_err(|e| e.to_string())?
                .is_none() =>
        {
            h.version
        }
        Some(h) if text(&h, "state") == Some(REMOVED) => h.version,
        Some(h) => {
            if trusted_decode(k, &h)?.as_ref() == Some(&cfg) {
                let fp = fingerprint(&stored_config(&cfg)?);
                let mut out = reply(&cfg, h.version, &fp);
                out["unchanged"] = json!(true);
                return Ok((out, "unchanged".into()));
            }
            return Err(precondition(format!(
                "source {} is already registered in this scope; use source_update",
                cfg.name
            )));
        }
        None => 0,
    };
    registration_capacity(k, tenant.as_deref())?;
    let containers = test_connection(&cfg)?;
    let (version, fp) = write(k, &who, &cfg, expected, ACTIVE, "register", &|| {
        registration_capacity(k, tenant.as_deref())
    })?;
    let mut out = reply(&cfg, version, &fp);
    out["tested"] = json!({"containers": containers});
    let detail = format!(
        "kind={} ref={} v={version} fp={fp}",
        cfg.kind.as_str(),
        if cfg.url_file.is_some() {
            "file"
        } else {
            "env"
        }
    );
    Ok((out, detail))
}

/// The active registration `name` in `tenant` and its record version; the server file's sources
/// are not the tools' to change.
fn current(k: &Kernel, tenant: Option<&str>, name: &str) -> Result<(SourceConfig, u64), String> {
    if in_file(tenant, name) {
        return Err(precondition(format!(
            "source {name} is configured in the server's file; change it there"
        )));
    }
    let h = head(k, tenant, name)?.ok_or_else(|| NOT_FOUND.to_string())?;
    let cfg = trusted_decode(k, &h)?.ok_or_else(|| NOT_FOUND.to_string())?;
    Ok((cfg, h.version))
}

/// `source_update` / `POST /api/v1/sources/update`: the fields given replace the stored ones; the
/// changed configuration is checked and its connection tested again before it is stored.
pub(crate) fn tool_source_update(k: &Kernel, args: &J, db_path: &str) -> Result<J, String> {
    audited(db_path, args, "update", update(k, args))
}

fn update(k: &Kernel, args: &J) -> Result<(J, String), String> {
    let o = args_obj(args)?;
    refuse_unknown(o, &["expected_version"])?;
    refuse_literals(args)?;
    let tenant = tenant_arg(o)?;
    let who = actor(args, tenant.as_deref())?;
    let name = source_name(o)?;
    let (old, version) = current(k, tenant.as_deref(), &name)?;
    match o.get("expected_version") {
        None | Some(J::Null) => {}
        Some(v) if v.as_u64() == Some(version) => {}
        Some(v) if v.as_u64().is_some() => {
            return Err(format!(
                "expected_version conflict: source {name} is at version {version}"
            ))
        }
        Some(_) => {
            return Err(format!(
                "{INVALID}expected_version must be a positive integer"
            ))
        }
    }
    if let Some(kind) = o.get("kind").filter(|k| !k.is_null()) {
        if kind_of(kind)? != old.kind {
            return Err(format!(
                "{INVALID}kind can't change; remove the source and register it again"
            ));
        }
    }
    let cfg = config_from(o, old, &registration_policy())?;
    let containers = test_connection(&cfg)?;
    let (version, fp) = write(k, &who, &cfg, version, ACTIVE, "update", &|| Ok(()))?;
    let mut out = reply(&cfg, version, &fp);
    out["tested"] = json!({"containers": containers});
    let detail = format!(
        "kind={} ref={} v={version} fp={fp}",
        cfg.kind.as_str(),
        if cfg.url_file.is_some() {
            "file"
        } else {
            "env"
        }
    );
    Ok((out, detail))
}

/// The classes of the scope's ACTIVE ontology that map `src`: by its name, or by its kind (such a
/// mapping reads every source of the kind that has its container, as `checks` resolves it). A
/// kind mapping holds the source when its recorded schema has the container, or when it has no
/// recorded schema to tell. A source is seen only in its own scope, so that scope's active
/// ontology is the one that can read it, or, for a tenant with no ontology of its own, the global
/// active one its queries compile against; an inactive one (a discovered one beside a saved one)
/// maps nothing until it is activated. An active ontology that can't be read, or a scope whose
/// ontologies can't be read, refuses the removal: no one can say it does not map it.
fn mapped_by(k: &Kernel, src: &SourceConfig) -> Result<Vec<String>, String> {
    let (tenant, name) = (src.tenant.as_deref(), src.name.as_str());
    // the active ontology of `scope`: Ok(None) when the scope has none; refused when it has
    // ontologies but none that can be read as active
    let active = |scope: Option<&str>| -> Result<Option<aikoql_kernel::OntologyDef>, String> {
        let limits = aikoql_kernel::metric_exec::Limits {
            max_index_entries: 1024,
            ..Default::default()
        };
        let mut budget = aikoql_kernel::metric_exec::IndexBudget::start(&limits, None);
        match crate::http::active_ontology_bounded(k, scope, k.snapshot_now(), &mut budget)
            .map_err(|e| {
                precondition(format!(
                    "the active ontology for source {name} could not be checked: {e:?}"
                ))
            })? {
            Some((ko, _)) => aikoql_kernel::OntologyDef::from_ko(&ko)
                .map(Some)
                .map_err(|e| {
                    precondition(format!(
                        "the active ontology for source {name} is invalid: {e}"
                    ))
                }),
            None => Ok(None),
        }
    };
    // a tenant with no ontology of its own compiles against the global one (`http::registry_for`)
    let def = match (active(tenant)?, tenant) {
        (Some(def), _) => def,
        (None, Some(_)) => match active(None)? {
            Some(def) => def,
            None => return Ok(Vec::new()),
        },
        (None, None) => return Ok(Vec::new()),
    };
    // A kind mapping can read this source after a later schema refresh adds a table. Treat it
    // as a dependency already; the decisive check stays bounded by the ontology's own budget.
    let reads = |m: &aikoql_kernel::MappingEntry| m.source == name || m.source == src.kind.as_str();
    let classes: std::collections::BTreeSet<String> = def
        .mappings
        .iter()
        .filter(|m| reads(m))
        .map(|m| m.class.clone())
        .collect();
    Ok(classes.into_iter().collect())
}

/// `source_remove` / `POST /api/v1/sources/remove`: refused while an ontology of the scope maps
/// the source. The recorded schema, profiles and imported objects stay; registering the name
/// again carries on from them.
pub(crate) fn tool_source_remove(k: &Kernel, args: &J, db_path: &str) -> Result<J, String> {
    audited(db_path, args, "remove", remove(k, args, db_path))
}

fn remove(k: &Kernel, args: &J, db_path: &str) -> Result<(J, String), String> {
    let o = args_obj(args)?;
    refuse_unknown(o, &[])?;
    refuse_literals(args)?;
    let tenant = tenant_arg(o)?;
    let who = actor(args, tenant.as_deref())?;
    let name = source_name(o)?;
    let (cfg, version) = current(k, tenant.as_deref(), &name)?;
    let unmapped = || -> Result<(), String> {
        let classes = mapped_by(k, &cfg)?;
        if classes.is_empty() {
            return Ok(());
        }
        Err(precondition(format!(
            "source {name} is still mapped by {} (classes: {}); remove those mappings first",
            if classes.len() == 1 {
                "an ontology"
            } else {
                "ontologies"
            },
            classes.join(", ")
        )))
    };
    // the early answer, before the commit lock is taken
    unmapped()?;
    super::park("source_remove:checked");
    // the answer that decides: under the commit lock, so no ontology commits between it and the write
    let (version, fp) = write(k, &who, &cfg, version, REMOVED, "remove", &unmapped)?;
    if cfg
        .url_file
        .as_deref()
        .is_some_and(super::direct_connect::is_under_managed_root)
    {
        super::direct_connect::remove_managed_secret(db_path, tenant.as_deref(), &cfg.name);
    }
    let out = json!({"removed": cfg.name, "tenant": cfg.tenant, "version": version});
    Ok((out, format!("v={version} fp={fp}")))
}
