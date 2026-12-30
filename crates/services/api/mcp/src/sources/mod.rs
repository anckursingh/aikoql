//! Source schema discovery: configured external databases, their schema as
//! knowledge, and the ontology drafted from it.

pub(crate) mod checks;
pub(crate) mod direct_connect;
pub(crate) mod federated;
pub(crate) mod import;
pub(crate) mod introspect;
pub(crate) mod ontology;
pub(crate) mod p2_live;
pub(crate) mod proposals;
pub(crate) mod reconcile;
pub(crate) mod reconcile_store;
pub(crate) mod registry;
#[cfg(test)]
mod registry_tests;
pub(crate) mod reserved;
pub(crate) mod resolve;
pub(crate) mod service;
pub(crate) mod store;
#[cfg(test)]
pub(crate) mod testkit;

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::sync::OnceLock;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum SourceKind {
    Postgres,
    Mongodb,
    Neo4j,
    Sqlite,
    Clickhouse,
}

impl SourceKind {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            SourceKind::Postgres => "postgres",
            SourceKind::Mongodb => "mongodb",
            SourceKind::Neo4j => "neo4j",
            SourceKind::Sqlite => "sqlite",
            SourceKind::Clickhouse => "clickhouse",
        }
    }
}

fn d_sample() -> u32 {
    100
}
fn d_containers() -> u32 {
    500
}
fn d_timeout() -> u64 {
    15
}
fn d_rows() -> u64 {
    10_000
}
fn d_profile_bytes() -> u64 {
    1 << 20
}

/// The container a source mapping's physical type names: `<source>:<container>` without its
/// source (a type not qualified by `source` is returned whole).
pub(crate) fn container_of<'a>(source: &str, physical: &'a str) -> &'a str {
    physical
        .strip_prefix(source)
        .and_then(|rest| rest.strip_prefix(':'))
        .unwrap_or(physical)
}

/// One `[[sources]]` entry, or one runtime registration (AIKOQL-001). The connection string is
/// never in the file or the store: `url_env` NAMES the environment variable that holds it (a path
/// for SQLite), or `url_file` names the file that holds it. Exactly one of the two is set.
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SourceConfig {
    pub name: String,
    pub kind: SourceKind,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub url_env: String,
    /// The canonical path of a file holding the connection string.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url_file: Option<String>,
    /// A runtime registration (not a source of the server's file): its secret file must still be
    /// inside the allow-list each time it is read. Never stored.
    #[serde(skip)]
    pub registered: bool,
    pub database: Option<String>,
    pub tenant: Option<String>,
    #[serde(default = "d_sample")]
    pub sample_limit: u32,
    #[serde(default = "d_containers")]
    pub max_containers: u32,
    #[serde(default = "d_timeout")]
    pub timeout_secs: u64,
    #[serde(default = "d_rows")]
    pub import_max_rows: u64,
    /// Profile mode reads at most this many value bytes from one container.
    #[serde(default = "d_profile_bytes")]
    pub profile_max_bytes: u64,
    /// Columns profile mode never reads, by container: `[sources.exclude] customers = ["ssn"]`.
    /// A map, not `"container.column"`: container and field names may themselves hold dots.
    #[serde(default)]
    pub exclude: BTreeMap<String, Vec<String>>,
    /// Columns whose raw values (min, max, quantiles, top values) a profile may keep.
    #[serde(default)]
    pub reveal: BTreeMap<String, Vec<String>>,
    /// System / ingestion columns (a leading `_`, AIKOQL-005) discovery may still propose, by
    /// container, exact names: `[sources.admit_reserved] customers = ["_score"]`.
    #[serde(default)]
    pub admit_reserved: BTreeMap<String, Vec<String>>,
}

impl SourceConfig {
    pub(crate) fn validate(&self) -> Result<(), String> {
        let shown: String = self
            .name
            .chars()
            .take(40)
            .flat_map(char::escape_debug)
            .collect();
        let bad = |msg: &str| Err(format!("source '{shown}': {msg}"));
        let plain =
            |t: &str| !t.is_empty() && t.chars().count() <= 128 && !t.chars().any(char::is_control);
        // the kernel's rule: the name becomes the `src:<name>` provenance tag it checks
        if !aikoql_kernel::knowledge::system_columns::valid_source_name(&self.name) {
            return bad("name must be 1-64 characters of [A-Za-z0-9_-]");
        }
        match (&self.url_file, self.url_env.is_empty()) {
            (None, false) if !env_name_ok(&self.url_env) => {
                return bad(
                    "url_env must be an environment variable name ([A-Za-z_][A-Za-z0-9_]*)",
                )
            }
            (None, false) => {}
            (Some(f), true) if file_path_ok(f) => {}
            (Some(_), true) => {
                return bad("url_file must be an absolute path of at most 4096 characters, with no '.' or '..' part")
            }
            _ => return bad("set exactly one of url_env and url_file"),
        }
        match &self.database {
            Some(d) if !plain(d) => return bad("database must be 1-128 printable characters"),
            None if matches!(self.kind, SourceKind::Mongodb | SourceKind::Clickhouse) => {
                return bad("database is required for this kind")
            }
            _ => {}
        }
        if self.tenant.as_deref().is_some_and(|t| !plain(t)) {
            return bad("tenant must be 1-128 printable characters");
        }
        if !(1..=10_000).contains(&self.sample_limit) {
            return bad("sample_limit must be 1-10000");
        }
        if !(1..=100_000).contains(&self.max_containers) {
            return bad("max_containers must be 1-100000");
        }
        if !(1..=600).contains(&self.timeout_secs) {
            return bad("timeout_secs must be 1-600");
        }
        if !(1..=100_000_000).contains(&self.import_max_rows) {
            return bad("import_max_rows must be 1-100000000");
        }
        if !(1..=64 << 20).contains(&self.profile_max_bytes) {
            return bad("profile_max_bytes must be 1-67108864");
        }
        for (what, map) in [
            ("exclude", &self.exclude),
            ("reveal", &self.reveal),
            ("admit_reserved", &self.admit_reserved),
        ] {
            if map
                .iter()
                .any(|(t, cols)| !plain(t) || cols.iter().any(|c| !plain(c)))
            {
                return bad(&format!("{what} names must be 1-128 printable characters"));
            }
            if map.len() + map.values().map(Vec::len).sum::<usize>() > MAX_NAMES {
                return bad(&format!(
                    "{what} may name at most {MAX_NAMES} containers and columns"
                ));
            }
        }
        Ok(())
    }

    /// The connection string from the environment. The error names the variable,
    /// never a value.
    pub(crate) fn connection(&self) -> Result<String, String> {
        #[cfg(test)]
        if let Some(c) = TEST_CONNS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&self.name)
        {
            return Ok(c.clone());
        }
        if let Some(path) = &self.url_file {
            let allowed = if self.registered && !direct_connect::is_under_managed_root(path) {
                Some(registry::file_dirs_for(
                    &registration_policy(),
                    self.tenant.as_deref(),
                ))
            } else {
                None
            };
            return read_secret_file(&self.name, path, allowed.as_deref());
        }
        // a registration's variable must still be inside the allow-list: a record restored from a
        // backup, replicated, or kept from a wider list never names one outside it
        if self.registered
            && !registry::env_allowed(
                &registration_policy(),
                self.tenant.as_deref(),
                &self.url_env,
            )
        {
            return Err(format!(
                "source {}: env var {} is outside the server's allow-list for this scope",
                self.name, self.url_env
            ));
        }
        match std::env::var(&self.url_env) {
            Ok(v) if !v.trim().is_empty() => Ok(v),
            Ok(_) => Err(format!(
                "source {}: env var {} is empty",
                self.name, self.url_env
            )),
            Err(_) => Err(format!(
                "source {}: env var {} is not set",
                self.name, self.url_env
            )),
        }
    }
}

/// At most this many container and column names in one `exclude` or `reveal` map.
const MAX_NAMES: usize = 10_000;
/// A secret file holds one connection string: at most this many bytes.
const MAX_SECRET_FILE: u64 = 64 << 10;

/// A source name: 1-64 characters of `[A-Za-z0-9_-]`.
pub(crate) fn source_name_ok(name: &str) -> bool {
    (1..=64).contains(&name.len())
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

/// An environment variable name: `[A-Za-z_][A-Za-z0-9_]*`, at most 128 characters.
pub(crate) fn env_name_ok(name: &str) -> bool {
    name.len() <= 128
        && name
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// An absolute path with no `.` or `..` part and no control character, at most 4096 characters.
pub(crate) fn file_path_ok(path: &str) -> bool {
    path.len() <= 4096
        && !path.chars().any(char::is_control)
        && std::path::Path::new(path).is_absolute()
        && !path
            .split(['/', '\\'])
            .any(|part| part == "." || part == "..")
}

/// The connection string a secret file holds. The checks apply to the file actually opened: it is
/// opened without following a symlink in its last part (nor blocking on a FIFO), must be a regular
/// file of at most `MAX_SECRET_FILE` bytes, and must still be the file at its canonical path, the
/// same device and inode, so a directory above it swapped for a symlink is refused. A registered
/// source's file must also be inside one of `allowed`. Errors name the path, never the content.
pub(crate) fn read_secret_file(
    source: &str,
    path: &str,
    allowed: Option<&[std::path::PathBuf]>,
) -> Result<String, String> {
    use std::io::Read;
    let unreadable = || format!("source {source}: secret file {path} can't be read");
    let too_big = || {
        format!(
            "source {source}: secret file {path} must be a regular file of at most {MAX_SECRET_FILE} bytes"
        )
    };
    let moved = || format!("source {source}: secret file {path} is not at its canonical path");
    park("secret_file:read");
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = opts.open(path).map_err(|e| {
        // a symlink in the file's own place: O_NOFOLLOW refuses it
        #[cfg(unix)]
        if e.raw_os_error() == Some(libc::ELOOP) {
            return moved();
        }
        let _ = e;
        unreadable()
    })?;
    let opened = file.metadata().map_err(|_| unreadable())?;
    park("secret_file:opened");
    if !opened.is_file() {
        return Err(too_big());
    }
    let at = std::path::Path::new(path);
    if std::fs::canonicalize(at).ok().as_deref() != Some(at) {
        return Err(moved());
    }
    // shortcut: off unix the open follows symlinks and there is no inode to compare, so only the
    // canonical-path check above holds; upgrade when the Windows build opens by handle
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let now = std::fs::symlink_metadata(at).map_err(|_| moved())?;
        if (now.dev(), now.ino()) != (opened.dev(), opened.ino()) {
            return Err(moved());
        }
    }
    if let Some(dirs) = allowed {
        if !dirs.iter().any(|d| at.starts_with(d) && at != d) {
            return Err(format!(
                "source {source}: secret file {path} is outside the server's allow-list for this scope"
            ));
        }
    }
    let mut text = String::new();
    file.take(MAX_SECRET_FILE + 1)
        .read_to_string(&mut text)
        .map_err(|_| unreadable())?;
    if text.len() as u64 > MAX_SECRET_FILE {
        return Err(too_big());
    }
    match text.trim() {
        "" => Err(format!("source {source}: secret file {path} is empty")),
        t => Ok(t.to_string()),
    }
}

/// Validate a whole `[[sources]]` list (per-entry rules plus unique names).
pub(crate) fn validate_sources(sources: &[SourceConfig]) -> Result<(), String> {
    let mut seen = std::collections::BTreeSet::new();
    for s in sources {
        s.validate()?;
        if !seen.insert(s.name.as_str()) {
            return Err(format!("duplicate source name {}", s.name));
        }
    }
    Ok(())
}

static SOURCES: OnceLock<Vec<SourceConfig>> = OnceLock::new();

/// Set once at startup from the loaded configuration.
pub(crate) fn install(sources: &[SourceConfig]) {
    let _ = SOURCES.set(sources.to_vec());
}

#[cfg(test)]
static TEST_SOURCES: std::sync::Mutex<Option<Vec<SourceConfig>>> = std::sync::Mutex::new(None);
#[cfg(test)]
static TEST_CONNS: std::sync::Mutex<std::collections::BTreeMap<String, String>> =
    std::sync::Mutex::new(std::collections::BTreeMap::new());
#[cfg(test)]
static TEST_SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// `[source_registration]`: where a runtime registration may keep its secret (AIKOQL-001).
/// An entry holding `{tenant}` serves tenant registrations, the caller's tenant put in its place;
/// an entry without it serves untenanted (operator) registrations only, so no tenant can name a
/// secret another tenant or the operator keeps. Empty refuses every runtime registration.
#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RegistrationPolicy {
    /// `env:NAME` is allowed when NAME starts with one of these (and is longer).
    #[serde(default)]
    pub env_prefixes: Vec<String>,
    /// `file:PATH` is allowed when PATH, canonical, is inside one of these directories.
    #[serde(default)]
    pub file_dirs: Vec<String>,
}

impl RegistrationPolicy {
    pub(crate) fn validate(&self) -> Result<(), String> {
        for p in &self.env_prefixes {
            if !env_name_ok(&p.replace("{tenant}", "T")) || p.replace("{tenant}", "").len() < 3 {
                return Err(format!(
                    "env_prefixes: {:?} must be an environment variable name prefix of at least 3 characters",
                    p.chars().take(40).collect::<String>()
                ));
            }
        }
        // a variable belongs to at most one tenant: one `{tenant}` entry, naming `{tenant}` once
        // and ending in `_` after it, so the suffix (no `_`) and the fixed text fix the tenant
        let tenanted: Vec<&String> = self
            .env_prefixes
            .iter()
            .filter(|p| p.contains("{tenant}"))
            .collect();
        let tells_apart = |p: &str| {
            p.matches("{tenant}").count() == 1
                && p.split_once("{tenant}")
                    .is_some_and(|(_, after)| after.ends_with('_'))
        };
        if tenanted.len() > 1 || tenanted.iter().any(|p| !tells_apart(p)) {
            return Err(
                "env_prefixes: at most one entry may hold {tenant}, once, ending in '_' after it \
                 (e.g. AIKOQL_SRC_{tenant}_), so each variable belongs to one tenant"
                    .into(),
            );
        }
        for d in &self.file_dirs {
            if !file_path_ok(&d.replace("{tenant}", "T")) || d.trim_end_matches('/').is_empty() {
                return Err(format!(
                    "file_dirs: {:?} must be an absolute directory path other than /",
                    d.chars().take(80).collect::<String>()
                ));
            }
        }
        Ok(())
    }
}

static POLICY: OnceLock<RegistrationPolicy> = OnceLock::new();

/// Set once at startup from the loaded configuration.
pub(crate) fn install_registration_policy(p: &RegistrationPolicy) {
    let _ = POLICY.set(p.clone());
}

#[cfg(test)]
static TEST_POLICY: std::sync::Mutex<Option<RegistrationPolicy>> = std::sync::Mutex::new(None);

/// The allow-list a test runs under; set only inside `with_test_sources`, which serialises the
/// tests that use it. Both empty puts the server's own back.
#[cfg(test)]
pub(crate) fn set_test_registration_policy(env_prefixes: &[&str], file_dirs: &[&str]) {
    let p = RegistrationPolicy {
        env_prefixes: env_prefixes.iter().map(|s| s.to_string()).collect(),
        file_dirs: file_dirs.iter().map(|s| s.to_string()).collect(),
    };
    *TEST_POLICY.lock().unwrap_or_else(|e| e.into_inner()) =
        (p != RegistrationPolicy::default()).then_some(p);
}

/// One-shot hooks a race test parks in a named gap of the registration code (test builds only).
#[cfg(test)]
type Parked = Vec<(&'static str, Box<dyn FnOnce() + Send>)>;
#[cfg(test)]
static PARKED: std::sync::Mutex<Parked> = std::sync::Mutex::new(Vec::new());

/// Run `f` the next time the code reaches the gap `at`.
#[cfg(test)]
pub(crate) fn park_at(at: &'static str, f: impl FnOnce() + Send + 'static) {
    PARKED
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push((at, Box::new(f)));
}

/// The gap `at`: runs a hook a test parked there, if any. Nothing in a release build.
pub(crate) fn park(at: &'static str) {
    #[cfg(test)]
    {
        let hook = {
            let mut parked = PARKED.lock().unwrap_or_else(|e| e.into_inner());
            parked
                .iter()
                .position(|(a, _)| *a == at)
                .map(|i| parked.remove(i).1)
        };
        if let Some(f) = hook {
            f();
        }
    }
    let _ = at;
}

/// The allow-list runtime registrations are checked against.
pub(crate) fn registration_policy() -> RegistrationPolicy {
    #[cfg(test)]
    if let Some(p) = TEST_POLICY
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
    {
        return p;
    }
    POLICY.get().cloned().unwrap_or_default()
}

/// Run `f` with `sources` as the configured list; serialised across tests.
#[cfg(test)]
pub(crate) fn with_test_sources<R>(
    sources: Vec<SourceConfig>,
    connections: Vec<(String, String)>,
    f: impl FnOnce() -> R,
) -> R {
    let _serial = TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    *TEST_SOURCES.lock().unwrap_or_else(|e| e.into_inner()) = Some(sources);
    *TEST_CONNS.lock().unwrap_or_else(|e| e.into_inner()) = connections.into_iter().collect();
    let out = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f));
    *TEST_SOURCES.lock().unwrap_or_else(|e| e.into_inner()) = None;
    TEST_CONNS.lock().unwrap_or_else(|e| e.into_inner()).clear();
    match out {
        Ok(v) => v,
        Err(p) => std::panic::resume_unwind(p),
    }
}

/// The sources of the server's file.
pub(crate) fn from_file() -> Vec<SourceConfig> {
    #[cfg(test)]
    if let Some(v) = TEST_SOURCES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
    {
        return v;
    }
    SOURCES.get().cloned().unwrap_or_default()
}

/// Every source: the server file's, then the runtime registrations read from the store now, so a
/// registration is seen by the next call, on this node and on a replica, with no restart. A
/// registration whose name the file also gives in its scope is left out: the file wins.
pub(crate) fn configured(
    k: &crate::Kernel,
    tenant: Option<&str>,
) -> Result<Vec<SourceConfig>, String> {
    let mut all: Vec<SourceConfig> = from_file()
        .into_iter()
        .filter(|s| s.tenant.as_deref() == tenant)
        .collect();
    let taken: std::collections::BTreeSet<(Option<String>, String)> = all
        .iter()
        .map(|s| (s.tenant.clone(), s.name.clone()))
        .collect();
    for r in registry::registered_for(k, tenant)? {
        if taken.contains(&(r.tenant.clone(), r.name.clone())) {
            tracing::warn!(source = %r.name, "a registered source has the name of one in the server file; the file's is used");
            continue;
        }
        all.push(r);
    }
    Ok(all)
}

/// Errors every `/api/v1/sources*` handler returns, and the HTTP status each maps to.
pub(crate) const NOT_FOUND: &str = "source not found";
pub(crate) const STALE: &str = "schema changed since preview";
pub(crate) const NOTHING: &str = "nothing to publish";
pub(crate) const INVALID: &str = "invalid request: ";
pub(crate) const NO_SCHEMA: &str = "no recorded schema";

/// The request arguments as an object (a missing body is `{}` only where the
/// caller allows it).
pub(crate) fn args_obj(args: &crate::J) -> Result<&serde_json::Map<String, crate::J>, String> {
    args.as_object()
        .ok_or_else(|| format!("{INVALID}arguments must be a JSON object"))
}

fn printable(t: &str) -> bool {
    !t.is_empty() && t.chars().count() <= 128 && !t.chars().any(char::is_control)
}

/// The request's tenant (`None` = the global scope).
pub(crate) fn tenant_arg(o: &serde_json::Map<String, crate::J>) -> Result<Option<String>, String> {
    match o.get("tenant") {
        None | Some(crate::J::Null) => Ok(None),
        Some(crate::J::String(t)) if printable(t) => Ok(Some(t.clone())),
        _ => Err(format!("{INVALID}tenant must be a non-empty string")),
    }
}

/// A source name argument: a string of 1-64 characters.
pub(crate) fn name_arg(v: Option<&crate::J>, what: &str) -> Result<String, String> {
    match v {
        Some(crate::J::String(n)) if !n.is_empty() && n.chars().count() <= 64 => Ok(n.clone()),
        _ => Err(format!(
            "{INVALID}{what} must be a string of 1-64 characters"
        )),
    }
}

/// One id-only audit line. ASCII-only and short on purpose: `audit_log` cuts its
/// detail at 200 bytes with a raw slice, which would panic inside a multi-byte character.
pub(crate) fn audit(db_path: &str, args: &crate::J, outcome: &str, detail: &str) {
    let ascii = |s: &str, n: usize| -> String {
        s.chars()
            .filter(|c| c.is_ascii_graphic() || *c == ' ')
            .take(n)
            .collect()
    };
    let who = args
        .get("subject")
        .and_then(|s| s.as_str())
        .unwrap_or("anonymous");
    crate::audit::audit_log(
        db_path,
        &ascii(who, 40),
        "sources",
        outcome,
        &ascii(detail, 150),
    );
}

/// HTTP status for a sources error message (None = fall through to the generic mapping).
pub(crate) fn status_for(msg: &str) -> Option<u16> {
    if msg == NOT_FOUND {
        Some(404)
    } else if msg == STALE
        || msg.starts_with("expected_version conflict")
        || msg.starts_with(crate::error_codes::FAILED_PRECONDITION)
    {
        Some(409)
    } else if msg.starts_with(INVALID) || msg.starts_with(NOTHING) || msg.contains(NO_SCHEMA) {
        Some(400)
    } else if msg.starts_with("source ") && msg.contains(": ") {
        Some(502)
    } else {
        None
    }
}

/// A source by name, visible only to the tenant it belongs to (a global source
/// to a request with no tenant). "Not found" is the same for a missing source
/// and another tenant's: existence is not leaked.
pub(crate) fn find_source(
    k: &crate::Kernel,
    name: &str,
    tenant: Option<&str>,
) -> Result<SourceConfig, String> {
    if let Some(s) = from_file()
        .into_iter()
        .find(|s| s.name == name && s.tenant.as_deref() == tenant)
    {
        return Ok(s);
    }
    let Some(ko) = registry::head(k, tenant, name)? else {
        return Err("source not found".into());
    };
    registry::trusted_decode(k, &ko)?.ok_or_else(|| "source not found".to_string())
}

/// The warning for merge suggestions left out past the suggester's cap, if any were.
pub(crate) fn merges_cut_warning(cut: usize) -> Option<String> {
    (cut > 0).then(|| {
        format!("ONT-GOV-003: {cut} merge suggestions past the best 200 were left out; discover fewer sources together to see them")
    })
}

#[cfg(test)]
mod draft_tests {
    use aikoql_ingestion::{definition_from_sources, discover_connector_schema, SourceInput};

    /// The draft is exactly what `tool_save_ontology` decodes and validates.
    #[test]
    fn draft_definition_round_trips_through_ontologydef() {
        let m = discover_connector_schema(
            "postgres",
            "shop",
            &[
                (
                    "customers",
                    &[
                        ("id", "integer", true, false, true),
                        ("email", "text", false, false, false),
                    ],
                ),
                (
                    "orders",
                    &[
                        ("id", "integer", true, false, true),
                        ("customer_id", "integer", false, true, false),
                    ],
                ),
            ],
            &[(
                "orders",
                &["customer_id"],
                "customers",
                &["id"],
                Some("orders_customer_fk"),
            )],
        );
        let draft = definition_from_sources(
            &[SourceInput {
                name: "shop",
                kind: "postgres",
                meta: &m,
                admit: &aikoql_ingestion::NO_ADMIT,
            }],
            &[],
        );
        let props = crate::helpers::parse_properties(
            &serde_json::json!({ "properties": draft.definition }),
        )
        .expect("draft JSON parses as properties");
        let def = aikoql_kernel::OntologyDef::from_property_map(&props)
            .expect("draft decodes and validates as an OntologyDef");
        assert_eq!(def.classes.len(), 2);
        assert_eq!(def.mappings.len(), 2);
        assert!(def
            .relationships_named("orders_customer_fk")
            .next()
            .is_some());
    }
}

#[cfg(test)]
mod config_tests {
    use super::*;

    fn src(name: &str, kind: SourceKind) -> SourceConfig {
        SourceConfig {
            name: name.into(),
            kind,
            url_env: "PATH".into(),
            url_file: None,
            registered: false,
            database: None,
            tenant: None,
            sample_limit: d_sample(),
            max_containers: d_containers(),
            timeout_secs: d_timeout(),
            import_max_rows: d_rows(),
            profile_max_bytes: d_profile_bytes(),
            exclude: BTreeMap::new(),
            reveal: BTreeMap::new(),
            admit_reserved: Default::default(),
        }
    }

    #[test]
    fn a_plain_entry_validates_and_defaults_are_the_documented_ones() {
        let s = src("crm", SourceKind::Postgres);
        assert!(s.validate().is_ok());
        assert_eq!(
            (
                s.sample_limit,
                s.max_containers,
                s.timeout_secs,
                s.import_max_rows
            ),
            (100, 500, 15, 10_000)
        );
    }

    #[test]
    fn profile_settings_parse_and_are_checked() {
        let cfg: SourceConfig = toml::from_str(
            r#"
name = "crm"
kind = "sqlite"
url_env = "CRM"
profile_max_bytes = 4096
[exclude]
customers = ["ssn"]
[reveal]
orders = ["total", "status"]
"#,
        )
        .unwrap();
        assert!(cfg.validate().is_ok());
        assert_eq!(cfg.profile_max_bytes, 4096);
        assert_eq!(cfg.exclude["customers"], ["ssn"]);
        assert_eq!(cfg.reveal["orders"], ["total", "status"]);
        let d = src("crm", SourceKind::Sqlite);
        assert_eq!(d.profile_max_bytes, 1 << 20);
        assert!(d.exclude.is_empty() && d.reveal.is_empty());
        let named = |k: &str, cols: &[&str]| {
            std::collections::BTreeMap::from([(
                k.to_string(),
                cols.iter().map(|c| c.to_string()).collect::<Vec<_>>(),
            )])
        };
        let bad = [
            (
                "bytes zero",
                SourceConfig {
                    profile_max_bytes: 0,
                    ..d.clone()
                },
            ),
            (
                "bytes too many",
                SourceConfig {
                    profile_max_bytes: (64 << 20) + 1,
                    ..d.clone()
                },
            ),
            (
                "empty table",
                SourceConfig {
                    exclude: named("", &["a"]),
                    ..d.clone()
                },
            ),
            (
                "empty column",
                SourceConfig {
                    exclude: named("t", &[""]),
                    ..d.clone()
                },
            ),
            (
                "control",
                SourceConfig {
                    exclude: named("t", &["a\n"]),
                    ..d.clone()
                },
            ),
            (
                "long",
                SourceConfig {
                    reveal: named("t", &[&"x".repeat(129)]),
                    ..d.clone()
                },
            ),
        ];
        for (what, cfg) in bad {
            assert!(cfg.validate().is_err(), "{what}");
        }
    }

    #[test]
    fn invalid_entries_are_rejected_naming_the_problem() {
        let bad: Vec<(&str, SourceConfig)> = vec![
            ("name chars", src("my source", SourceKind::Sqlite)),
            ("name empty", src("", SourceKind::Sqlite)),
            ("name too long", src(&"a".repeat(65), SourceKind::Sqlite)),
            ("name unicode lookalike", src("с", SourceKind::Sqlite)),
            (
                "url_env empty",
                SourceConfig {
                    url_env: "".into(),
                    ..src("a", SourceKind::Sqlite)
                },
            ),
            (
                "url_env with =",
                SourceConfig {
                    url_env: "A=B".into(),
                    ..src("a", SourceKind::Sqlite)
                },
            ),
            (
                "url_env with space",
                SourceConfig {
                    url_env: "A B".into(),
                    ..src("a", SourceKind::Sqlite)
                },
            ),
            (
                "url_env nul",
                SourceConfig {
                    url_env: "A\0B".into(),
                    ..src("a", SourceKind::Sqlite)
                },
            ),
            (
                "sample 0",
                SourceConfig {
                    sample_limit: 0,
                    ..src("a", SourceKind::Sqlite)
                },
            ),
            (
                "sample too big",
                SourceConfig {
                    sample_limit: 10_001,
                    ..src("a", SourceKind::Sqlite)
                },
            ),
            (
                "containers 0",
                SourceConfig {
                    max_containers: 0,
                    ..src("a", SourceKind::Sqlite)
                },
            ),
            (
                "timeout 0",
                SourceConfig {
                    timeout_secs: 0,
                    ..src("a", SourceKind::Sqlite)
                },
            ),
            (
                "timeout huge",
                SourceConfig {
                    timeout_secs: 601,
                    ..src("a", SourceKind::Sqlite)
                },
            ),
            (
                "rows 0",
                SourceConfig {
                    import_max_rows: 0,
                    ..src("a", SourceKind::Sqlite)
                },
            ),
            ("mongodb needs a database", src("a", SourceKind::Mongodb)),
            (
                "clickhouse needs a database",
                src("a", SourceKind::Clickhouse),
            ),
            (
                "database control char",
                SourceConfig {
                    database: Some("d\nb".into()),
                    ..src("a", SourceKind::Mongodb)
                },
            ),
            (
                "tenant empty",
                SourceConfig {
                    tenant: Some("".into()),
                    ..src("a", SourceKind::Sqlite)
                },
            ),
            (
                "tenant control char",
                SourceConfig {
                    tenant: Some("t\0".into()),
                    ..src("a", SourceKind::Sqlite)
                },
            ),
        ];
        for (what, s) in bad {
            assert!(s.validate().is_err(), "should reject: {what}");
        }
    }

    /// Exactly one of url_env and url_file; a file is named by an absolute path with no `.` or
    /// `..` part, and its content (the connection string) is never in an error.
    #[test]
    fn a_secret_file_reference_is_checked_and_read_without_echoing_it() {
        let base = src("a", SourceKind::Sqlite);
        let file = |f: &str| SourceConfig {
            url_env: String::new(),
            url_file: Some(f.into()),
            ..base.clone()
        };
        let dir = testkit::tmp_db("url-file");
        let secret = dir.with_file_name("conn.url");
        std::fs::write(&secret, "  /data/CANARY-file/db.sqlite\n").unwrap();
        let canonical = std::fs::canonicalize(&secret).unwrap();
        let canonical = canonical.to_str().unwrap();
        let ok = file(canonical);
        assert!(ok.validate().is_ok());
        assert_eq!(ok.connection().unwrap(), "/data/CANARY-file/db.sqlite");
        for (what, bad) in [
            (
                "both",
                SourceConfig {
                    url_file: Some(canonical.into()),
                    ..base.clone()
                },
            ),
            (
                "neither",
                SourceConfig {
                    url_env: String::new(),
                    ..base.clone()
                },
            ),
            ("relative", file("conn.url")),
            ("dot-dot", file("/etc/../etc/passwd")),
            ("dot", file("/etc/./passwd")),
            ("control", file("/etc/pass\nwd")),
            ("long", file(&format!("/{}", "x".repeat(4100)))),
        ] {
            assert!(bad.validate().is_err(), "{what}");
        }
        std::fs::write(&secret, "").unwrap();
        let e = ok.connection().unwrap_err();
        assert!(e.contains("empty"), "{e}");
        std::fs::write(&secret, "x".repeat(70_000)).unwrap();
        let e = ok.connection().unwrap_err();
        assert!(e.contains("at most"), "{e}");
        std::fs::remove_file(&secret).unwrap();
        let e = ok.connection().unwrap_err();
        assert!(e.contains("can't be read") && !e.contains("CANARY"), "{e}");
    }

    #[test]
    fn duplicate_names_are_rejected() {
        let list = vec![src("a", SourceKind::Sqlite), src("a", SourceKind::Postgres)];
        let e = validate_sources(&list).unwrap_err();
        assert!(e.contains("duplicate") && e.contains('a'), "{e}");
    }

    #[test]
    fn connection_reads_the_env_var_and_errors_name_the_variable_not_a_value() {
        // PATH is always set; the test only reads the environment
        let s = src("a", SourceKind::Sqlite);
        assert_eq!(s.connection().unwrap(), std::env::var("PATH").unwrap());
        let missing = SourceConfig {
            url_env: "AIKOQL_SOURCES_TEST_NEVER_SET".into(),
            url_file: None,
            ..s
        };
        let e = missing.connection().unwrap_err();
        assert!(
            e.contains("AIKOQL_SOURCES_TEST_NEVER_SET") && e.contains("not set"),
            "{e}"
        );
    }

    #[test]
    fn find_source_is_tenant_strict_and_does_not_leak_existence() {
        let list = vec![
            SourceConfig {
                tenant: Some("acme".into()),
                ..src("crm", SourceKind::Sqlite)
            },
            src("shared", SourceKind::Sqlite),
        ];
        let k = testkit::kernel();
        with_test_sources(list, vec![], || {
            assert_eq!(find_source(&k, "crm", Some("acme")).unwrap().name, "crm");
            assert_eq!(find_source(&k, "shared", None).unwrap().name, "shared");
            let other = find_source(&k, "crm", Some("globex")).unwrap_err();
            let none = find_source(&k, "crm", None).unwrap_err();
            let missing = find_source(&k, "nope", Some("acme")).unwrap_err();
            assert_eq!(other, none);
            assert_eq!(
                other.replace("crm", "X"),
                missing.replace("nope", "X"),
                "same wording for absent and foreign"
            );
            assert!(
                find_source(&k, "shared", Some("acme")).is_err(),
                "a tenant request cannot use a global source"
            );
        });
    }

    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }
        fn pick<'a>(&mut self, xs: &[&'a str]) -> &'a str {
            xs[(self.next() % xs.len() as u64) as usize]
        }
    }

    fn fuzz_iters() -> u64 {
        std::env::var("AIKOQL_FUZZ_ITERS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(2_000)
    }

    #[test]
    fn sources_config_fuzz_never_panics_and_valid_names_are_safe() {
        let strings = [
            "", "a", "crm", "с", "a b", "a\0b", "x\ny", "💥", "../x", "é", "A=B", "PATH",
        ];
        let kinds = [
            "postgres",
            "mongodb",
            "neo4j",
            "sqlite",
            "clickhouse",
            "oracle",
            "",
            "PostgreS",
        ];
        for seed in 1..=fuzz_iters() {
            let mut r = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
            let mut obj = serde_json::Map::new();
            let mut maybe = |k: &str, v: serde_json::Value, r: &mut Rng| {
                if !r.next().is_multiple_of(5) {
                    obj.insert(k.into(), v);
                }
            };
            maybe("name", serde_json::json!(r.pick(&strings)), &mut r);
            maybe("kind", serde_json::json!(r.pick(&kinds)), &mut r);
            maybe("url_env", serde_json::json!(r.pick(&strings)), &mut r);
            maybe("database", serde_json::json!(r.pick(&strings)), &mut r);
            maybe("tenant", serde_json::json!(r.pick(&strings)), &mut r);
            let ints = [
                serde_json::json!(0),
                serde_json::json!(1),
                serde_json::json!(u64::MAX),
                serde_json::json!(-5),
                serde_json::json!("x"),
                serde_json::json!(10_001),
                serde_json::json!(15),
            ];
            for k in [
                "sample_limit",
                "max_containers",
                "timeout_secs",
                "import_max_rows",
            ] {
                let v = ints[(r.next() % ints.len() as u64) as usize].clone();
                maybe(k, v, &mut r);
            }
            if r.next().is_multiple_of(7) {
                obj.insert("surprise".into(), serde_json::json!(1));
            }
            let Ok(cfg) = serde_json::from_value::<SourceConfig>(serde_json::Value::Object(obj))
            else {
                continue;
            };
            if cfg.validate().is_ok() {
                assert!(
                    !cfg.name.is_empty()
                        && cfg.name.len() <= 64
                        && cfg
                            .name
                            .chars()
                            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-'),
                    "seed {seed}: accepted name {:?}",
                    cfg.name
                );
                assert!(
                    (1..=10_000).contains(&cfg.sample_limit) && cfg.timeout_secs >= 1,
                    "seed {seed}"
                );
                assert!(
                    !cfg.url_env.contains(['=', '\0', ' ']) && !cfg.url_env.is_empty(),
                    "seed {seed}"
                );
                let _ = cfg.connection(); // never panics
            }
        }
    }
}
