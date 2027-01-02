//! PRR-4: configuration pipeline — `defaults → aikoql.toml → env → CLI`.
//! One entry point (`load`) for serve-mode startup; subcommands keep their
//! own minimal tail parsing. Unknown TOML keys and invalid values are
//! rejected, not silently ignored.

use serde::Deserialize;

/// Merged runtime configuration after the full precedence pipeline.
#[derive(Clone, Debug)]
pub(crate) struct RuntimeConfig {
    pub db_path: String,
    /// Enterprise licensing: `AIKOQL_LICENSE` names the license file, else
    /// `<data-dir>/.aikoql-license` (the database directory). Resolved at
    /// the end of load() — a positional DB path moves the default too.
    pub license_path: String,
    /// Enterprise audit retention (Task 7): startup rotation drops audit
    /// entries older than this many days (`AIKOQL_AUDIT_RETENTION_DAYS`,
    /// default 90). Read only when the license arms audit-export.
    pub audit_retention_days: u64,
    pub listen_addr: Option<String>,
    /// D-15: the framed native protocol listener (§5/§6, ECO-2). Same
    /// loopback-only + token rules as the MCP TCP listener; CLI-only for
    /// now (add a [server] TOML key when someone asks).
    pub native_port: Option<String>,
    /// MRFC-0080 R3a: the replication stream listener (`--replicate-listen`).
    /// Same loopback-only + token rules as `--listen`; standbys need an
    /// `admin` token. Turns on log retention. CLI-only.
    pub replicate_listen: Option<String>,
    /// MRFC-0080 R4d: this node's client-facing address (`--advertise`),
    /// handed to standbys — and by them to a deposed leader — as the
    /// NOT_LEADER hint. CLI-only.
    pub advertise: Option<String>,
    /// MRFC-0080 R5a: automatic failover — the lease location
    /// (`--ha-lease`), this node's id in it (`--ha-node`) and its TTL
    /// (`--ha-ttl-ms`, default 10 s). CLI-only.
    pub ha_lease: Option<String>,
    /// MRFC-0080 R6: the continuous archive (`--archive DIR|s3://BUCKET[/PREFIX]`),
    /// its log-batch period (`--archive-log-ms`, default 5000 — the
    /// archive's RPO) and snapshot period (`--archive-snapshot-secs`,
    /// default 3600 — bounds restore replay). CLI-only.
    pub archive: Option<String>,
    /// MRFC-0080 standby reads: serve as a read replica of the leader's
    /// replication address (`--follow HOST:PORT`). CLI-only.
    pub follow: Option<String>,
    pub archive_log_ms: u64,
    pub archive_snapshot_secs: u64,
    /// MRFC-0080 R6 retention: keep the newest N snapshots
    /// (`--archive-keep`, pruned after each snapshot); unset keeps all.
    pub archive_keep: Option<usize>,
    /// AK-7 retention: prune archive snapshots older than N days after each snapshot (`--archive-retention-days`); off
    /// by default because it deletes backups (Cloud sets 30). Older snapshots keep erased records' bytes until then.
    pub archive_retention_days: Option<u64>,
    /// MRFC-0080 R3c: TLS on the replication stream — the leader's
    /// certificate chain and key (`--replicate-tls-cert/-key`, both or
    /// neither; with them the listener may bind any interface), the CA a
    /// standby trusts (`--replicate-tls-ca`), and the replication address
    /// recorded in the HA lease (`--replicate-advertise`, default the
    /// listen address). CLI-only.
    pub replicate_tls_cert: Option<String>,
    pub replicate_tls_key: Option<String>,
    pub replicate_tls_ca: Option<String>,
    /// TLS on the client listeners (`--listen`, `--native-port`) and the HTTP
    /// surface: the certificate chain and key (`--tls-cert/--tls-key` or
    /// AIKOQL_TLS_CERT / AIKOQL_TLS_KEY, both or neither). With them the
    /// bearer token travels encrypted, so the listeners may bind any interface.
    pub tls_cert: Option<String>,
    pub tls_key: Option<String>,
    pub replicate_advertise: Option<String>,
    pub ha_node: Option<String>,
    pub ha_ttl_ms: u64,
    /// AG-01: the listed tool surface — "full" (every tool) or "core" (a
    /// small set + tools_more). Listing only; calls are governed by roles.
    pub tool_profile: String,
    /// HLD §54/§55: `[ingestion]` limits and enable flags for document
    /// extraction and compile (defaults: `ProcessingPolicy::default()`).
    pub ingestion_policy: aikoql_ingestion::ProcessingPolicy,
    /// `[chat]` model endpoint for the Studio Ask panel; `None` = chat disabled.
    pub chat: Option<crate::chat::client::ChatConfig>,
    /// `[[sources]]`: external databases Studio may introspect (names only —
    /// connection strings stay in the environment).
    pub sources: Vec<crate::sources::SourceConfig>,
    /// `[source_registration]`: where a runtime-registered source may keep its secret (AIKOQL-001).
    /// Empty (the default) refuses every runtime registration.
    pub source_registration: crate::sources::RegistrationPolicy,
    pub metrics_addr: Option<String>,
    pub max_http_connections: usize,
    pub tcp_tokens: Vec<String>,
    /// `AIKOQL_TCP_TOKEN_FILE`, when it supplied the tokens: the server re-reads it while running (one token spec per line)
    pub tcp_token_file: Option<String>,
    /// the text of that file as it was parsed
    pub tcp_token_text: String,
    /// P3-M1 (§53): HTTP login users ([auth].users), plus the
    /// AIKOQL_ADMIN_PASSWORD bootstrap (plaintext in config only — hashed
    /// once into the AuthResolver at serve start).
    pub auth_users: Vec<AuthUser>,
    pub admin_password: Option<String>,
    pub auth_session_ttl_secs: u64,
    /// P3-M1 (auth004): non-loopback HTTP/metrics bind (loopback stays the
    /// default); refused at serve without configured credentials.
    pub allow_remote_http: bool,
    /// AG-52: X-Forwarded-For is trusted only from this proxy IP — the
    /// per-IP login layer's client address behind a reverse proxy.
    pub trusted_proxy: Option<String>,
    pub memory_dir: String,
    /// None = default (candle); Some("openai") = OpenAI-compatible HTTP endpoint.
    /// Canonical config names: "candle" | "http" | "ollama" (alias of http).
    /// Legacy "openai" is accepted with a deprecation warning; internally it
    /// is the same http-adapter sentinel. See normalize_provider.
    pub embedding_provider: Option<String>,
    pub embedding_base_url: String,
    pub embedding_model: String,
    /// The cross-encoder that re-scores retrieval candidates: empty = the bundled one when installed, "none" = off.
    pub rerank_model: String,
    /// The entity-tagging model that links memories by the entities they mention: empty = the bundled one when
    /// installed, "none" = off.
    pub entity_model: String,
    /// Where the local models run: auto (a GPU when the build has one and the machine has one, else the CPU), cpu, cuda
    /// or metal. A GPU needs a build with the `cuda` or `metal` feature.
    pub device: String,
    /// How much the keyword list counts in a memory search's fusion, against 1.0 for the vector list. 1.0 (the default) is the plain
    /// fusion; a strong embedder does better with less (0 = vectors only). Must be a number of at least 0.
    pub text_weight: f32,
    pub embedding_api_key: Option<String>,
    /// None = default store (~/.aikoql/models).
    pub model_dir: Option<String>,
    /// [embedding].auto_install / AIKOQL_MODEL_AUTO_INSTALL: serve downloads
    /// a missing default model once (the opt-in exception to PRR-3)
    pub model_auto_install: bool,
    pub log_level: String,
    pub log_format: String,
    /// [logging].file / AIKOQL_LOG_FILE: where the persistent server log goes. None = beside the
    /// database (`<db>.server.log`); "off" or "" = stderr only.
    pub log_file: Option<String>,
    /// [rate_limit] — enforced as a 60s window: per connection on MCP
    /// tools/call (TCP + stdio) and per token on the REST surface.
    pub rate_enabled: bool,
    /// [metric_query]: the limits every metric question runs under; a question may lower
    /// them, never raise them.
    pub metric_limits: aikoql_kernel::metric_exec::Limits,
    pub rate_max_calls_per_minute: u64,
    /// [encryption] — encryption-at-rest (MRFC-0020), wired in serve + all
    /// store-opening subcommands via engine::open_kernel.
    pub encryption: RuntimeEncryption,
    /// P5-M11 (ND-11): KOQL request timeout in seconds — a query running
    /// longer is cancelled and answered -32002.
    pub request_timeout_secs: u64,
    /// P5-M11 (ND-11): concurrent TCP connection cap — the accept loop
    /// rejects the overflow with -32000.
    pub max_connections: u64,
    /// MRFC-0080 R3b: with `--replicate-listen`, the leader checkpoints its
    /// indexes this often and ships each checkpoint to its standbys, so a
    /// promotion replays only the journal tail since the last one.
    pub index_checkpoint_secs: u64,
    /// MRFC-0080 R4b: with `--replicate-listen`, a client write is acked
    /// only once a standby holds it, or fails after this many ms.
    pub replicate_sync_ms: Option<u64>,
    /// The TOML path that took effect (for diagnostics).
    pub config_path: Option<String>,
}

/// Merged encryption settings (MRFC-0020). Disabled by default.
#[derive(Clone, Debug, Default)]
pub(crate) struct RuntimeEncryption {
    pub enabled: bool,
    /// Path to the LocalKms key file (v2 envelope, auto-created on first use).
    pub key_path: String,
    /// None = no passphrase configured (fail-closed at open when enabled).
    pub passphrase: Option<String>,
    /// Field-level policies: type_name → fields encrypted on remember.
    pub policies: std::collections::HashMap<String, Vec<String>>,
    /// Decrypt-only fields of governed types, for records encrypted before governed writes
    /// existed: read on get, never encrypted on a write.
    pub legacy_decrypt: std::collections::HashMap<String, Vec<String>>,
}

/// P3-M1 (§53): one [auth].users row — argon2id hash + roles.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct AuthUser {
    pub username: String,
    pub hash: String,
    pub roles: Vec<String>,
}

// ---------------------------------------------------------------------------
// TOML schema — every section mirrors aikoql.toml. All fields Option so we
// can layer sections over defaults.
// ---------------------------------------------------------------------------

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct TomlConfig {
    storage: Option<TomlStorage>,
    database: Option<TomlDatabase>,
    server: Option<TomlServer>,
    auth: Option<TomlAuth>,
    encryption: Option<TomlEncryption>,
    rate_limit: Option<TomlRateLimit>,
    embedding: Option<TomlEmbedding>,
    logging: Option<TomlLogging>,
    /// Missing keys keep their defaults; unknown keys are rejected.
    ingestion: Option<aikoql_ingestion::ProcessingPolicy>,
    chat: Option<crate::chat::client::ChatConfig>,
    sources: Option<Vec<crate::sources::SourceConfig>>,
    metric_query: Option<TomlMetricQuery>,
    source_registration: Option<crate::sources::RegistrationPolicy>,
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct TomlStorage {
    // Launch S-02: `backend` is deleted — storage V2 is the only engine
    // (the launch plan §S-02). Any TOML [storage].backend now fails the
    // deny_unknown_fields gate, which is the honest post-decommission error.
    path: Option<String>,
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct TomlDatabase {
    path: Option<String>,
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct TomlServer {
    listen: Option<String>,
    metrics_addr: Option<String>,
    max_http_connections: Option<usize>,
    tcp_tokens: Option<Vec<String>>,
    // P3-M1 (auth004): the HTTP surface is loopback-only unless explicitly
    // armed — and arming it requires [auth] credentials (fail-closed).
    allow_remote_http: Option<bool>,
    /// AG-52: trust X-Forwarded-For from this proxy IP only.
    trusted_proxy: Option<String>,
    /// AG-01: "core" | "full"
    tool_profile: Option<String>,
}

/// P3-M1 (§53): HTTP login credentials — argon2id hashes (see
/// `aikoql hash-password`), never plaintext, never hardcoded.
#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct TomlAuth {
    users: Option<Vec<TomlAuthUser>>,
    session_ttl_seconds: Option<u64>,
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct TomlAuthUser {
    username: String,
    hash: String,
    roles: Option<Vec<String>>,
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct TomlEncryption {
    enabled: Option<bool>,
    key_path: Option<String>,
    passphrase: Option<String>,
    policies: Option<std::collections::HashMap<String, Vec<String>>>,
    legacy_decrypt: Option<std::collections::HashMap<String, Vec<String>>>,
}

/// `[metric_query]`: each limit a positive number; a missing one keeps its default.
#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct TomlMetricQuery {
    max_rows_read: Option<u64>,
    max_rows_per_group: Option<u64>,
    max_groups: Option<u64>,
    max_bytes: Option<u64>,
    deadline_ms: Option<u64>,
    max_index_entries: Option<u64>,
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct TomlRateLimit {
    enabled: Option<bool>,
    max_calls_per_minute: Option<u64>,
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct TomlEmbedding {
    provider: Option<String>,
    base_url: Option<String>,
    model: Option<String>,
    rerank_model: Option<String>,
    entity_model: Option<String>,
    device: Option<String>,
    text_weight: Option<f32>,
    api_key: Option<String>,
    auto_install: Option<bool>,
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct TomlLogging {
    level: Option<String>,
    format: Option<String>,
    file: Option<String>,
}

const LOG_LEVELS: &[&str] = &["trace", "debug", "info", "warn", "error"];

/// AG-01: the listed tool surface, validated at every layer.
fn tool_profile(v: &str) -> Result<String, String> {
    match v {
        "core" | "code" | "code-memory" | "handoff" | "full" => Ok(v.into()),
        _ => Err(format!(
            "tool_profile must be core, code, code-memory, handoff or full, got {v:?}"
        )),
    }
}

fn env_opt(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.is_empty())
}

/// Canonical user-facing provider names (MVP-008): "candle" (local, default),
/// "http" (any OpenAI-compatible HTTP endpoint, incl. Ollama), "ollama" (alias
/// of http). Legacy "openai" is accepted with a deprecation warning. Internal
/// representation: None = candle, Some("openai") = the http adapter sentinel.
fn normalize_provider(p: &str) -> Result<Option<String>, String> {
    match p {
        "candle" => Ok(None),
        "http" | "ollama" => Ok(Some("openai".to_string())),
        "openai" => {
            eprintln!(
                "warning: embedding provider \"openai\" is deprecated — use \"http\" \
                 (OpenAI-compatible endpoint) or \"ollama\""
            );
            Ok(Some("openai".to_string()))
        }
        other => Err(format!(
            "embedding provider \"{other}\" unknown — use \"candle\", \"http\", or \"ollama\""
        )),
    }
}

/// Find the config file: `--config PATH` flag → `./aikoql.toml` (if present)
/// → `/etc/aikoql/aikoql.toml` (Docker). None if nothing exists.
fn find_toml(args: &[String]) -> Result<Option<String>, String> {
    for i in 0..args.len().saturating_sub(1) {
        if args[i] == "--config" {
            let Some(v) = args.get(i + 1) else {
                return Err("--config requires a path".into());
            };
            if v.starts_with("--") {
                return Err(format!("--config requires a path, got flag {v}"));
            }
            return Ok(Some(v.clone()));
        }
    }
    for p in ["./aikoql.toml", "/etc/aikoql/aikoql.toml"] {
        if std::path::Path::new(p).is_file() {
            return Ok(Some(p.to_string()));
        }
    }
    Ok(None)
}

/// Apply a TOML [encryption] section onto merged settings (shared by `load`
/// and subcommand discovery).
fn apply_toml_encryption(enc: &mut RuntimeEncryption, e: TomlEncryption) -> Result<(), String> {
    enc.enabled = e.enabled.unwrap_or(enc.enabled);
    if let Some(kp) = e.key_path {
        enc.key_path = kp;
    }
    if let Some(p) = e.passphrase {
        enc.passphrase = Some(p);
    }
    if let Some(p) = e.policies {
        // a DEK roll commits one version per encrypted object, and only publication may version
        // a governed record
        let mut governed: Vec<&String> = p
            .keys()
            .filter(|t| aikoql_kernel::knowledge::governance::is_governed_type(t))
            .collect();
        if let Some(ty) = governed.pop() {
            return Err(format!(
                "[encryption.policies] names the governed type {ty:?}: governed records are \
                 written only by publication and cannot carry field encryption \
                 (see \"Background jobs never version a governed record\" in docs/SOURCES.md)"
            ));
        }
        enc.policies = p;
    }
    if let Some(p) = e.legacy_decrypt {
        // decrypt-only exists for records stored before governed writes; an ordinary type keeps
        // its fields in [encryption.policies]
        if let Some(ty) = p
            .keys()
            .find(|t| !aikoql_kernel::knowledge::governance::is_governed_type(t))
        {
            return Err(format!(
                "[encryption.legacy_decrypt] names {ty:?}, which is not a governed type: \
                 decrypt-only is for governed records stored before governed writes; an \
                 ordinary type's fields belong in [encryption.policies]"
            ));
        }
        enc.legacy_decrypt = p;
    }
    Ok(())
}

/// The one canonical default database path (P1-21): a fresh default is the
/// v2 DIRECTORY, named honestly. A legacy single-file database is migrated
/// by path with the WAL migrator (launch S-02), never auto-opened.
pub(crate) const DEFAULT_DB_PATH: &str = "./aikoql-v2";

/// Layering: defaults → TOML → env → CLI. `subcmd == Some("serve")` skips
/// the `serve` token when scanning flags/positionals (mirrors the old main.rs
/// loop); bare `aikoql [DB]` still works.
pub(crate) fn load(
    args: &[String],
    subcmd: Option<&str>,
    subcmd_idx: Option<usize>,
) -> Result<RuntimeConfig, String> {
    let mut cfg = RuntimeConfig {
        db_path: DEFAULT_DB_PATH.into(),
        license_path: String::new(), // resolved below, after every layer
        audit_retention_days: 90,
        listen_addr: None,
        native_port: None,
        replicate_listen: None,
        advertise: None,
        ha_lease: None,
        archive: None,
        follow: None,
        archive_log_ms: 5_000,
        archive_snapshot_secs: 3_600,
        archive_keep: None,
        archive_retention_days: None,
        replicate_tls_cert: None,
        replicate_tls_key: None,
        replicate_tls_ca: None,
        tls_cert: None,
        tls_key: None,
        replicate_advertise: None,
        ha_node: None,
        ha_ttl_ms: 10_000,
        tool_profile: "full".into(),
        ingestion_policy: aikoql_ingestion::ProcessingPolicy::default(),
        chat: None,
        sources: Vec::new(),
        metric_limits: Default::default(),
        source_registration: Default::default(),
        metrics_addr: None,
        max_http_connections: 32,
        tcp_tokens: Vec::new(),
        tcp_token_file: None,
        tcp_token_text: String::new(),
        auth_users: Vec::new(),
        admin_password: None,
        auth_session_ttl_secs: 86_400,
        allow_remote_http: false,
        trusted_proxy: None,
        memory_dir: "./memory".into(),
        embedding_provider: None,
        embedding_base_url: "http://localhost:11434".into(),
        embedding_model: String::new(),
        rerank_model: String::new(),
        entity_model: String::new(),
        device: "auto".into(),
        text_weight: 1.0,
        embedding_api_key: None,
        model_dir: None,
        model_auto_install: false,
        log_level: "info".into(),
        log_format: "text".into(),
        log_file: None,
        rate_enabled: true,
        // T-45: 120 denied the tail of a legitimate batch phase (~130
        // tool calls per dataset slice at the device eval's 115/min
        // throttle). 300 fits a phase with headroom; [rate_limit]
        // max_calls_per_minute stays the knob for anything stricter.
        rate_max_calls_per_minute: 300,
        encryption: RuntimeEncryption {
            key_path: "./aikoql.key".into(),
            ..Default::default()
        },
        request_timeout_secs: 30,
        max_connections: 64,
        index_checkpoint_secs: 30,
        replicate_sync_ms: None,
        config_path: None,
    };

    // Layer 2: TOML.
    let toml_path = find_toml(args)?;
    if let Some(path) = &toml_path {
        let raw = std::fs::read_to_string(path).map_err(|e| format!("config {path}: read: {e}"))?;
        let t: TomlConfig = toml::from_str(&raw).map_err(|e| format!("config {path}: {e}"))?;
        cfg.config_path = Some(path.clone());

        if let Some(s) = t.storage {
            if let Some(p) = s.path {
                cfg.db_path = p;
            }
        }
        if let Some(d) = t.database {
            if let Some(p) = d.path {
                cfg.db_path = p; // [database] wins over [storage] (legacy order)
            }
        }
        if let Some(s) = t.server {
            if let Some(v) = s.listen {
                cfg.listen_addr = Some(v);
            }
            if let Some(v) = s.metrics_addr {
                cfg.metrics_addr = Some(v);
            }
            if let Some(limit) = s.max_http_connections {
                if !(1..=128).contains(&limit) {
                    return Err("server.max_http_connections must be between 1 and 128".into());
                }
                cfg.max_http_connections = limit;
            }
            // R2 (review round 3): replacement, not union — each layer
            // overrides the one below it, so revoking a token at a higher
            // layer stops it working.
            if let Some(v) = s.tcp_tokens {
                cfg.tcp_tokens = v;
            }
            if let Some(v) = s.allow_remote_http {
                cfg.allow_remote_http = v;
            }
            if let Some(v) = s.trusted_proxy {
                cfg.trusted_proxy = Some(v);
            }
            if let Some(v) = s.tool_profile {
                cfg.tool_profile =
                    tool_profile(&v).map_err(|e| format!("config {path}: server.{e}"))?;
            }
        }
        if let Some(policy) = t.ingestion {
            policy
                .validate()
                .map_err(|e| format!("config {path}: ingestion.{e}"))?;
            cfg.ingestion_policy = policy;
        }
        if let Some(chat) = t.chat {
            chat.validate()
                .map_err(|e| format!("config {path}: chat.{e}"))?;
            cfg.chat = Some(chat);
        }
        if let Some(sources) = t.sources {
            crate::sources::validate_sources(&sources)
                .map_err(|e| format!("config {path}: sources.{e}"))?;
            cfg.sources = sources;
        }
        if let Some(policy) = t.source_registration {
            policy
                .validate()
                .map_err(|e| format!("config {path}: source_registration.{e}"))?;
            cfg.source_registration = policy;
        }
        if let Some(a) = t.auth {
            if let Some(users) = a.users {
                cfg.auth_users = users
                    .into_iter()
                    .map(|u| AuthUser {
                        username: u.username,
                        hash: u.hash,
                        roles: u.roles.unwrap_or_default(),
                    })
                    .collect();
            }
            if let Some(v) = a.session_ttl_seconds {
                cfg.auth_session_ttl_secs = v;
            }
        }
        if let Some(e) = t.encryption {
            apply_toml_encryption(&mut cfg.encryption, e)?;
        }
        if let Some(m) = t.metric_query {
            let positive = |v: Option<u64>, key: &str| match v {
                Some(0) => Err(format!(
                    "config {path}: metric_query.{key} must be positive"
                )),
                v => Ok(v),
            };
            let size = |v: u64| usize::try_from(v).unwrap_or(usize::MAX);
            let l = &mut cfg.metric_limits;
            if let Some(n) = positive(m.max_rows_read, "max_rows_read")? {
                l.max_rows_read = size(n);
            }
            if let Some(n) = positive(m.max_rows_per_group, "max_rows_per_group")? {
                l.max_rows_per_group = size(n);
            }
            if let Some(n) = positive(m.max_groups, "max_groups")? {
                l.max_groups = size(n);
            }
            if let Some(n) = positive(m.max_bytes, "max_bytes")? {
                l.max_bytes = size(n);
            }
            if let Some(n) = positive(m.deadline_ms, "deadline_ms")? {
                l.deadline_ms = Some(n);
            }
            if let Some(n) = positive(m.max_index_entries, "max_index_entries")? {
                l.max_index_entries = size(n);
            }
        }
        if let Some(r) = t.rate_limit {
            cfg.rate_enabled = r.enabled.unwrap_or(cfg.rate_enabled);
            cfg.rate_max_calls_per_minute = r
                .max_calls_per_minute
                .unwrap_or(cfg.rate_max_calls_per_minute);
        }
        if let Some(e) = t.embedding {
            if let Some(p) = e.provider {
                cfg.embedding_provider =
                    normalize_provider(&p).map_err(|msg| format!("config {path}: {msg}"))?;
            }
            if let Some(v) = e.base_url {
                cfg.embedding_base_url = v;
            }
            if let Some(v) = e.model {
                cfg.embedding_model = v;
            }
            if let Some(v) = e.rerank_model {
                cfg.rerank_model = v;
            }
            if let Some(v) = e.entity_model {
                cfg.entity_model = v;
            }
            if let Some(v) = e.device {
                cfg.device = v;
            }
            if let Some(v) = e.text_weight {
                cfg.text_weight = valid_text_weight(v)?;
            }
            cfg.embedding_api_key = e.api_key;
            if let Some(v) = e.auto_install {
                cfg.model_auto_install = v;
            }
        }
        if let Some(l) = t.logging {
            if let Some(v) = l.level {
                if !LOG_LEVELS.contains(&v.as_str()) {
                    return Err(format!(
                        "config {path}: logging.level \"{v}\" unknown — use one of {LOG_LEVELS:?}"
                    ));
                }
                cfg.log_level = v;
            }
            if let Some(v) = l.format {
                if v != "text" && v != "json" {
                    return Err(format!(
                        "config {path}: logging.format \"{v}\" unknown — use \"text\" or \"json\""
                    ));
                }
                cfg.log_format = v;
            }
            if let Some(v) = l.file {
                cfg.log_file = Some(v);
            }
        }
    }

    // Layer 3: env.
    if let Ok(v) = std::env::var("AIKOQL_LOG_FILE") {
        cfg.log_file = Some(v);
    }
    if let Some(v) = env_opt("AIKOQL_DB") {
        cfg.db_path = v;
    }
    if let Some(v) = env_opt("AIKOQL_LISTEN") {
        cfg.listen_addr = Some(v);
    }
    if let Some(v) = env_opt("AIKOQL_METRICS_ADDR") {
        cfg.metrics_addr = Some(v);
    }
    if let Some(v) = env_opt("AIKOQL_TLS_CERT") {
        cfg.tls_cert = Some(v);
    }
    if let Some(v) = env_opt("AIKOQL_TLS_KEY") {
        cfg.tls_key = Some(v);
    }
    // R2 (review round 3): an env credential REPLACES the TOML list (one
    // token per env var — role lists use commas, so multi-token env strings
    // would be ambiguous). R4: AIKOQL_TCP_TOKEN_FILE is the production
    // form (docker secrets etc. — keeps the token out of `ps`/inspections)
    // and wins over the inline AIKOQL_TCP_TOKEN var.
    if let Some(path) = env_opt("AIKOQL_TCP_TOKEN_FILE") {
        match std::fs::read_to_string(&path) {
            Ok(v) => {
                // one token spec per line (a file of one spec is the form this variable always took); the server re-reads the file while running
                let specs = crate::session::TcpAuthTable::specs_from_file_text(&v);
                if specs.is_empty() {
                    return Err(format!("AIKOQL_TCP_TOKEN_FILE {path}: file is empty"));
                }
                cfg.tcp_tokens = specs;
                cfg.tcp_token_file = Some(path.clone());
                cfg.tcp_token_text = v;
            }
            Err(e) => return Err(format!("AIKOQL_TCP_TOKEN_FILE {path}: {e}")),
        }
    } else if let Some(v) = env_opt("AIKOQL_TCP_TOKEN") {
        cfg.tcp_tokens = vec![v];
    }
    if let Some(v) = env_opt("AIKOQL_MEMORY_DIR") {
        cfg.memory_dir = v;
    }
    if let Some(v) = env_opt("AIKOQL_EMBEDDING_PROVIDER") {
        cfg.embedding_provider =
            normalize_provider(&v).map_err(|msg| format!("AIKOQL_EMBEDDING_PROVIDER: {msg}"))?;
    }
    if let Some(v) = env_opt("AIKOQL_EMBEDDING_BASE_URL") {
        cfg.embedding_base_url = v;
    }
    if let Some(v) = env_opt("AIKOQL_EMBEDDING_MODEL") {
        cfg.embedding_model = v;
    }
    if let Some(v) = env_opt("AIKOQL_RERANK_MODEL") {
        cfg.rerank_model = v;
    }
    if let Some(v) = env_opt("AIKOQL_ENTITY_MODEL") {
        cfg.entity_model = v;
    }
    if let Some(v) = env_opt("AIKOQL_DEVICE") {
        cfg.device = v;
    }
    if let Some(v) = env_opt("AIKOQL_TEXT_WEIGHT") {
        cfg.text_weight = valid_text_weight(
            v.parse()
                .map_err(|_| format!("AIKOQL_TEXT_WEIGHT must be a number, got {v:?}"))?,
        )?;
    }
    if let Some(v) = env_opt("AIKOQL_EMBEDDING_API_KEY") {
        cfg.embedding_api_key = Some(v);
    }
    if let Some(v) = env_opt("AIKOQL_MODEL_DIR") {
        cfg.model_dir = Some(v);
    }
    if let Some(v) = env_opt("AIKOQL_TOOL_PROFILE") {
        cfg.tool_profile = tool_profile(&v).map_err(|e| format!("AIKOQL_TOOL_PROFILE: {e}"))?;
    }
    if let Some(v) = env_opt("AIKOQL_MODEL_AUTO_INSTALL") {
        cfg.model_auto_install = v == "1" || v.eq_ignore_ascii_case("true");
    }
    if let Some(v) = env_opt("AIKOQL_PASSPHRASE") {
        cfg.encryption.passphrase = Some(v);
    }
    // P3-M1: allow_remote_http arming + the admin bootstrap password (the
    // password stays in the config struct only until serve hashes it into
    // the AuthResolver — it is never logged and never persisted).
    if let Some(v) = env_opt("AIKOQL_ALLOW_REMOTE_HTTP") {
        cfg.allow_remote_http = v == "1" || v.eq_ignore_ascii_case("true");
    }
    if let Some(v) = env_opt("AIKOQL_TRUSTED_PROXY") {
        cfg.trusted_proxy = Some(v);
    }
    if let Some(v) = env_opt("AIKOQL_ADMIN_PASSWORD") {
        cfg.admin_password = Some(v);
    }
    // Enterprise audit retention (Task 7): invalid values are rejected, not
    // silently defaulted — an operator's typo must not silently widen the
    // window evidence is kept for.
    if let Some(v) = env_opt("AIKOQL_AUDIT_RETENTION_DAYS") {
        cfg.audit_retention_days = v.parse().ok().filter(|n| *n > 0).ok_or_else(|| {
            format!("AIKOQL_AUDIT_RETENTION_DAYS: requires a positive number of days, got {v:?}")
        })?;
    }

    // Layer 4: CLI (highest precedence). Same semantics as the pre-PRR-4 loop.
    // R2 (review round 3): repeated --tcp-token flags accumulate WITHIN this
    // layer, then replace every lower layer (replacement, not union).
    let mut cli_tcp_tokens: Vec<String> = Vec::new();
    let mut i = if subcmd == Some("serve") {
        let Some(idx) = subcmd_idx else {
            return Err("Usage: aikoql serve [OPTIONS] [DB]".into());
        };
        idx + 2
    } else {
        1
    };
    while i < args.len() {
        match args[i].as_str() {
            "--listen" => {
                cfg.listen_addr = Some(
                    args.get(i + 1)
                        .cloned()
                        .unwrap_or_else(|| "127.0.0.1:9090".into()),
                );
                i += 2;
            }
            "--native-port" => {
                cfg.native_port = Some(
                    args.get(i + 1)
                        .cloned()
                        .unwrap_or_else(|| "127.0.0.1:9070".into()),
                );
                i += 2;
            }
            flag @ ("--tls-cert" | "--tls-key") => {
                let Some(v) = args.get(i + 1) else {
                    return Err(format!("{flag} requires a path"));
                };
                if flag == "--tls-cert" {
                    cfg.tls_cert = Some(v.clone());
                } else {
                    cfg.tls_key = Some(v.clone());
                }
                i += 2;
            }
            flag @ ("--replicate-tls-cert" | "--replicate-tls-key" | "--replicate-tls-ca") => {
                let Some(v) = args.get(i + 1) else {
                    return Err(format!("{flag} requires a path"));
                };
                let slot = match flag {
                    "--replicate-tls-cert" => &mut cfg.replicate_tls_cert,
                    "--replicate-tls-key" => &mut cfg.replicate_tls_key,
                    _ => &mut cfg.replicate_tls_ca,
                };
                *slot = Some(v.clone());
                i += 2;
            }
            "--replicate-advertise" => match args.get(i + 1) {
                Some(v) if crate::replication::valid_addr(v) => {
                    cfg.replicate_advertise = Some(v.clone());
                    i += 2;
                }
                Some(v) => {
                    return Err(format!(
                        "--replicate-advertise requires HOST:PORT, got {v:?}"
                    ))
                }
                None => return Err("--replicate-advertise requires an address".into()),
            },
            "--follow" => match args.get(i + 1) {
                Some(v) => {
                    cfg.follow = Some(v.clone());
                    i += 2;
                }
                None => return Err("--follow requires the leader's replication address".into()),
            },
            "--archive" => match args.get(i + 1) {
                Some(v) => {
                    cfg.archive = Some(v.clone());
                    i += 2;
                }
                None => return Err("--archive requires a directory or s3:// URL".into()),
            },
            "--archive-retention-days" => {
                let n = args
                    .get(i + 1)
                    .and_then(|v| v.parse::<u64>().ok())
                    .filter(|n| *n > 0)
                    .ok_or("--archive-retention-days requires a positive number of days")?;
                cfg.archive_retention_days = Some(n);
                i += 2;
            }
            "--archive-keep" => {
                let n = args
                    .get(i + 1)
                    .and_then(|v| v.parse::<usize>().ok())
                    .filter(|n| *n > 0)
                    .ok_or("--archive-keep requires a positive number of snapshots")?;
                cfg.archive_keep = Some(n);
                i += 2;
            }
            flag @ ("--archive-log-ms" | "--archive-snapshot-secs") => {
                let n = args
                    .get(i + 1)
                    .and_then(|v| v.parse::<u64>().ok())
                    .filter(|n| *n > 0)
                    .ok_or_else(|| format!("{flag} requires a positive number"))?;
                if flag == "--archive-log-ms" {
                    cfg.archive_log_ms = n;
                } else {
                    cfg.archive_snapshot_secs = n;
                }
                i += 2;
            }
            "--ha-lease" => match args.get(i + 1) {
                Some(v) => {
                    cfg.ha_lease = Some(v.clone());
                    i += 2;
                }
                None => return Err("--ha-lease requires a path".into()),
            },
            "--ha-node" => match args.get(i + 1) {
                Some(v) if crate::replication::valid_addr(v) => {
                    cfg.ha_node = Some(v.clone());
                    i += 2;
                }
                Some(v) => return Err(format!("--ha-node requires a plain id, got {v:?}")),
                None => return Err("--ha-node requires an id".into()),
            },
            "--tool-profile" => match args.get(i + 1) {
                Some(v) => {
                    cfg.tool_profile = tool_profile(v).map_err(|e| format!("--{e}"))?;
                    i += 2;
                }
                None => {
                    return Err(
                        "--tool-profile requires core, code, code-memory, handoff or full".into(),
                    )
                }
            },
            "--ha-ttl-ms" => match args.get(i + 1) {
                Some(v) => {
                    // below ~300 ms the renew period (TTL/3) is lost in
                    // scheduling noise and every node flaps
                    cfg.ha_ttl_ms = v.parse().ok().filter(|n| *n >= 300).ok_or_else(|| {
                        format!("--ha-ttl-ms requires a number >= 300, got {v:?}")
                    })?;
                    i += 2;
                }
                None => return Err("--ha-ttl-ms requires a value".into()),
            },
            "--advertise" => match args.get(i + 1) {
                Some(v) if crate::replication::valid_addr(v) => {
                    cfg.advertise = Some(v.clone());
                    i += 2;
                }
                Some(v) => return Err(format!("--advertise requires HOST:PORT, got {v:?}")),
                None => return Err("--advertise requires an address".into()),
            },
            "--replicate-listen" => match args.get(i + 1) {
                Some(v) => {
                    cfg.replicate_listen = Some(v.clone());
                    i += 2;
                }
                None => return Err("--replicate-listen requires an address".into()),
            },
            "--tcp-token" => match args.get(i + 1) {
                Some(v) => {
                    cli_tcp_tokens.push(v.clone());
                    i += 2;
                }
                None => {
                    return Err("--tcp-token requires a value: TOKEN[:TENANT[:ROLE1,ROLE2]]".into());
                }
            },
            "--metrics-addr" => {
                cfg.metrics_addr = Some(
                    args.get(i + 1)
                        .cloned()
                        .unwrap_or_else(|| "127.0.0.1:9091".into()),
                );
                i += 2;
            }
            "--trusted-proxy" => {
                let Some(v) = args.get(i + 1) else {
                    return Err("--trusted-proxy requires an IP address".into());
                };
                cfg.trusted_proxy = Some(v.clone());
                i += 2;
            }
            "--memory-dir" => {
                cfg.memory_dir = args
                    .get(i + 1)
                    .cloned()
                    .unwrap_or_else(|| "./memory".into());
                i += 2;
            }
            "--embedding-provider" => {
                let v = args.get(i + 1).cloned().unwrap_or_else(|| "candle".into());
                cfg.embedding_provider =
                    normalize_provider(&v).map_err(|msg| format!("--embedding-provider: {msg}"))?;
                i += 2;
            }
            "--embedding-base-url" => {
                cfg.embedding_base_url = args
                    .get(i + 1)
                    .cloned()
                    .unwrap_or_else(|| "http://localhost:11434".into());
                i += 2;
            }
            "--rerank-model" => {
                cfg.rerank_model = args
                    .get(i + 1)
                    .cloned()
                    .ok_or("--rerank-model requires a value")?;
                i += 2;
            }
            "--text-weight" => {
                let v = args.get(i + 1).ok_or("--text-weight requires a value")?;
                cfg.text_weight = valid_text_weight(
                    v.parse()
                        .map_err(|_| format!("--text-weight must be a number, got {v:?}"))?,
                )?;
                i += 2;
            }
            "--device" => {
                cfg.device = args
                    .get(i + 1)
                    .cloned()
                    .ok_or("--device requires a value")?;
                i += 2;
            }
            "--entity-model" => {
                cfg.entity_model = args
                    .get(i + 1)
                    .cloned()
                    .ok_or("--entity-model requires a value")?;
                i += 2;
            }
            "--embedding-model" => {
                cfg.embedding_model = args
                    .get(i + 1)
                    .cloned()
                    .unwrap_or_else(|| "nomic-embed-text".into());
                i += 2;
            }
            "--embedding-api-key" => {
                // justified: missing flag value → empty (no API key)
                cfg.embedding_api_key = Some(args.get(i + 1).cloned().unwrap_or_default());
                i += 2;
            }
            "--model-dir" => {
                cfg.model_dir = args.get(i + 1).cloned();
                if cfg.model_dir.is_none() {
                    return Err("--model-dir requires a value".into());
                }
                i += 2;
            }
            "--config" => {
                // Consumed by find_toml above; skip its value here.
                i += 2;
            }
            // P5-M11 (ND-11): request timeout + connection cap.
            "--request-timeout-secs" => match args.get(i + 1) {
                Some(v) => {
                    cfg.request_timeout_secs = v.parse().map_err(|_| {
                        format!("--request-timeout-secs requires a number of seconds, got {v:?}")
                    })?;
                    i += 2;
                }
                None => return Err("--request-timeout-secs requires a value".into()),
            },
            "--index-checkpoint-secs" => match args.get(i + 1) {
                Some(v) => {
                    cfg.index_checkpoint_secs =
                        v.parse().ok().filter(|n| *n > 0).ok_or_else(|| {
                            format!("--index-checkpoint-secs requires a positive number, got {v:?}")
                        })?;
                    i += 2;
                }
                None => return Err("--index-checkpoint-secs requires a value".into()),
            },
            "--replicate-sync-ms" => match args.get(i + 1) {
                Some(v) => {
                    cfg.replicate_sync_ms =
                        Some(v.parse().ok().filter(|n| *n > 0).ok_or_else(|| {
                            format!("--replicate-sync-ms requires a positive number, got {v:?}")
                        })?);
                    i += 2;
                }
                None => return Err("--replicate-sync-ms requires a value".into()),
            },
            "--max-connections" => match args.get(i + 1) {
                Some(v) => {
                    cfg.max_connections = v
                        .parse()
                        .map_err(|_| format!("--max-connections requires a number, got {v:?}"))?;
                    i += 2;
                }
                None => return Err("--max-connections requires a value".into()),
            },
            _ if args[i].starts_with("--") => {
                return Err(format!("Unknown option: {} (run `aikoql help`)", args[i]));
            }
            _ => {
                cfg.db_path = args[i].clone();
                i += 1;
            }
        }
    }

    // R2: any CLI token flags replace every lower layer.
    if !cli_tcp_tokens.is_empty() {
        cfg.tcp_tokens = cli_tcp_tokens;
    }

    // The enterprise license: AIKOQL_LICENSE wins, else the license lives
    // next to the database (the v2 data directory).
    cfg.license_path =
        env_opt("AIKOQL_LICENSE").unwrap_or_else(|| format!("{}/.aikoql-license", cfg.db_path));

    Ok(cfg)
}

/// Serializes env-mutating tests (process-global state). Shared with
/// engine.rs's startup-path test, which also reads process env through
/// load().
/// The keyword weight must be a finite number of at least 0 (0 = the vector list alone).
fn valid_text_weight(v: f32) -> Result<f32, String> {
    if v.is_finite() && v >= 0.0 {
        Ok(v)
    } else {
        Err(format!(
            "text_weight must be a number of at least 0, got {v}"
        ))
    }
}

#[cfg(test)]
pub(crate) static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(test)]
mod tests {
    use super::*;

    fn argv(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn archive_retention_days_is_off_by_default_and_takes_a_positive_number() {
        assert_eq!(
            load_bare(&argv(&["aikoql"]))
                .unwrap()
                .archive_retention_days,
            None,
            "it deletes backups: off unless set"
        );
        let cfg = load_bare(&argv(&["aikoql", "--archive-retention-days", "30"])).unwrap();
        assert_eq!(cfg.archive_retention_days, Some(30));
        assert!(load_bare(&argv(&["aikoql", "--archive-retention-days", "0"])).is_err());
    }

    fn load_bare(args: &[String]) -> Result<RuntimeConfig, String> {
        load_t(args, None, None)
    }

    /// load() reads process env — serialize every test that goes through it.
    fn load_t(
        args: &[String],
        subcmd: Option<&str>,
        subcmd_idx: Option<usize>,
    ) -> Result<RuntimeConfig, String> {
        let _guard = ENV_LOCK.lock().unwrap(); // justified: Mutex poison is unrecoverable
        load(args, subcmd, subcmd_idx)
    }

    /// Holds ENV_LOCK across the whole set→load→remove window so readers
    /// (via load_t) can't observe a half-applied env mutation. Calls plain
    /// `load` — load_t would deadlock on the held guard.
    fn load_with_env<F: FnOnce() -> Result<RuntimeConfig, String>>(
        f: F,
    ) -> Result<RuntimeConfig, String> {
        let _guard = ENV_LOCK.lock().unwrap(); // justified: Mutex poison is unrecoverable
        f()
    }

    /// Serializes env-mutating tests (process-global state).
    static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    static TOML_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

    // Temp toml files written by THIS test thread, swept when the thread
    // exits (the main thread's destructor runs at process exit — statics
    // are NOT dropped on Windows MSVC, TLS is). The files are tiny but used
    // to accumulate in the OS temp dir (3,934 leftovers at last count).
    thread_local! {
        static TEMP_FILES: std::cell::RefCell<TempSweeper> =
            const { std::cell::RefCell::new(TempSweeper { paths: Vec::new() }) };
    }

    struct TempSweeper {
        paths: Vec<std::path::PathBuf>,
    }
    impl Drop for TempSweeper {
        fn drop(&mut self) {
            for p in &self.paths {
                let _ = std::fs::remove_file(p);
            }
        }
    }

    fn tmp_toml(content: &str) -> String {
        let n = TOML_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let p = std::env::temp_dir().join(format!(
            "aikoql-config-test-{}-{n}.toml",
            std::process::id()
        ));
        std::fs::write(&p, content).unwrap();
        TEMP_FILES.with(|t| t.borrow_mut().paths.push(p.clone()));
        p.to_string_lossy().into_owned()
    }

    #[test]
    fn defaults_only() {
        let cfg = load_bare(&argv(&["aikoql"])).unwrap();
        assert_eq!(cfg.db_path, DEFAULT_DB_PATH);
        assert!(cfg.listen_addr.is_none());
        assert!(cfg.embedding_provider.is_none());
        assert_eq!(cfg.log_level, "info");
        assert_eq!(cfg.embedding_base_url, "http://localhost:11434");
    }

    #[test]
    fn toml_overrides_defaults() {
        let p = tmp_toml(
            r#"
[server]
listen = "127.0.0.1:7777"
tcp_tokens = ["a:b:admin", "c:d:viewer"]

[database]
path = "/data/kb"

[embedding]
provider = "openai"
model = "mxbai"

[logging]
level = "debug"
"#,
        );
        let cfg = load_t(&argv(&["aikoql", "--config", &p]), None, None).unwrap();
        assert_eq!(cfg.listen_addr.as_deref(), Some("127.0.0.1:7777"));
        assert_eq!(cfg.tcp_tokens.len(), 2);
        assert_eq!(cfg.db_path, "/data/kb");
        assert_eq!(cfg.embedding_provider.as_deref(), Some("openai"));
        assert_eq!(cfg.embedding_model, "mxbai");
        assert_eq!(cfg.log_level, "debug");
        assert_eq!(cfg.config_path.as_deref(), Some(p.as_str()));
    }

    #[test]
    fn the_rerank_model_is_a_flag_a_toml_key_and_empty_by_default() {
        let cfg = load_t(&argv(&["aikoql"]), None, None).unwrap();
        assert_eq!(
            cfg.rerank_model, "",
            "empty: the bundled cross-encoder when it is installed"
        );
        let cfg = load_t(&argv(&["aikoql", "--rerank-model", "none"]), None, None).unwrap();
        assert_eq!(cfg.rerank_model, "none");
        let p = tmp_toml("[embedding]\nrerank_model = \"my/cross-encoder\"\n");
        let cfg = load_t(&argv(&["aikoql", "--config", &p]), None, None).unwrap();
        assert_eq!(cfg.rerank_model, "my/cross-encoder");
    }

    #[test]
    fn the_entity_model_is_a_flag_a_toml_key_and_empty_by_default() {
        let cfg = load_t(&argv(&["aikoql"]), None, None).unwrap();
        assert_eq!(
            cfg.entity_model, "",
            "empty: the bundled entity model when it is installed"
        );
        let cfg = load_t(&argv(&["aikoql", "--entity-model", "none"]), None, None).unwrap();
        assert_eq!(cfg.entity_model, "none");
        let p = tmp_toml("[embedding]\nentity_model = \"my/entities\"\n");
        let cfg = load_t(&argv(&["aikoql", "--config", &p]), None, None).unwrap();
        assert_eq!(cfg.entity_model, "my/entities");
    }

    #[test]
    fn the_device_is_a_flag_a_toml_key_and_auto_by_default() {
        let cfg = load_t(&argv(&["aikoql"]), None, None).unwrap();
        assert_eq!(
            cfg.device, "auto",
            "auto: a GPU when the build has one, else the CPU"
        );
        let cfg = load_t(&argv(&["aikoql", "--device", "cpu"]), None, None).unwrap();
        assert_eq!(cfg.device, "cpu");
        let p = tmp_toml("[embedding]\ndevice = \"cuda\"\n");
        let cfg = load_t(&argv(&["aikoql", "--config", &p]), None, None).unwrap();
        assert_eq!(cfg.device, "cuda");
    }

    #[test]
    fn the_text_weight_is_a_flag_a_toml_key_one_by_default_and_must_be_a_number_of_at_least_zero() {
        let cfg = load_t(&argv(&["aikoql"]), None, None).unwrap();
        assert_eq!(
            cfg.text_weight, 1.0,
            "1.0: the plain fusion of keywords and vectors"
        );
        let cfg = load_t(&argv(&["aikoql", "--text-weight", "0.25"]), None, None).unwrap();
        assert_eq!(cfg.text_weight, 0.25);
        let p = tmp_toml("[embedding]\ntext_weight = 0.0\n");
        let cfg = load_t(&argv(&["aikoql", "--config", &p]), None, None).unwrap();
        assert_eq!(cfg.text_weight, 0.0);
        // a TOML integer is a number too
        for (text, want) in [("text_weight = 0", 0.0), ("text_weight = 1", 1.0)] {
            let p = tmp_toml(&format!("[embedding]\n{text}\n"));
            let cfg = load_t(&argv(&["aikoql", "--config", &p]), None, None).unwrap();
            assert_eq!(cfg.text_weight, want, "{text}");
        }
        assert!(load_t(
            &argv(&[
                "aikoql",
                "--config",
                &tmp_toml("[embedding]\ntext_weight = -0.5\n")
            ]),
            None,
            None
        )
        .is_err());
        for bad in ["-1", "nan", "inf", "x"] {
            assert!(
                load_t(&argv(&["aikoql", "--text-weight", bad]), None, None).is_err(),
                "{bad}"
            );
        }
    }

    #[test]
    fn toml_candle_provider_maps_to_default() {
        let p = tmp_toml("[embedding]\nprovider = \"candle\"\n");
        let cfg = load_t(&argv(&["aikoql", "--config", &p]), None, None).unwrap();
        assert!(cfg.embedding_provider.is_none());
    }

    #[test]
    fn http_and_ollama_providers_map_to_http_adapter() {
        for name in ["http", "ollama"] {
            let p = tmp_toml(&format!("[embedding]\nprovider = \"{name}\"\n"));
            let cfg = load_t(&argv(&["aikoql", "--config", &p]), None, None).unwrap();
            assert_eq!(cfg.embedding_provider.as_deref(), Some("openai"));
        }
    }

    #[test]
    fn unknown_toml_provider_rejected() {
        let p = tmp_toml("[embedding]\nprovider = \"gemini\"\n");
        let err = load_t(&argv(&["aikoql", "--config", &p]), None, None).unwrap_err();
        assert!(err.contains("candle") && err.contains("http") && err.contains("ollama"));
    }

    #[test]
    fn env_http_provider_maps_to_http_adapter() {
        let cfg = load_with_env(|| {
            std::env::set_var("AIKOQL_EMBEDDING_PROVIDER", "http");
            let r = load(&argv(&["aikoql"]), None, None);
            std::env::remove_var("AIKOQL_EMBEDDING_PROVIDER");
            r
        })
        .unwrap();
        assert_eq!(cfg.embedding_provider.as_deref(), Some("openai"));
    }

    #[test]
    fn cli_provider_ollama_maps_and_unknown_rejected() {
        let cfg = load_t(
            &argv(&["aikoql", "--embedding-provider", "ollama"]),
            None,
            None,
        )
        .unwrap();
        assert_eq!(cfg.embedding_provider.as_deref(), Some("openai"));
        // Unknown values are rejected now — the old loop silently fell back to
        // candle (MVP-008/MVP-009: no silent provider swaps).
        let err = load_t(
            &argv(&["aikoql", "--embedding-provider", "gemini"]),
            None,
            None,
        )
        .unwrap_err();
        assert!(err.contains("unknown"));
    }

    #[test]
    fn env_overrides_toml() {
        let p = tmp_toml("[server]\nlisten = \"127.0.0.1:7777\"\n");
        let cfg = load_with_env(|| {
            std::env::set_var("AIKOQL_LISTEN", "127.0.0.1:8888");
            let r = load(&argv(&["aikoql", "--config", &p]), None, None);
            std::env::remove_var("AIKOQL_LISTEN");
            r
        })
        .unwrap();
        assert_eq!(cfg.listen_addr.as_deref(), Some("127.0.0.1:8888"));
    }

    #[test]
    fn cli_overrides_env_and_toml() {
        let p = tmp_toml("[server]\nlisten = \"127.0.0.1:7777\"\n");
        let cfg = load_with_env(|| {
            std::env::set_var("AIKOQL_LISTEN", "127.0.0.1:8888");
            let r = load(
                &argv(&["aikoql", "--config", &p, "--listen", "0.0.0.0:9999"]),
                None,
                None,
            );
            std::env::remove_var("AIKOQL_LISTEN");
            r
        })
        .unwrap();
        assert_eq!(cfg.listen_addr.as_deref(), Some("0.0.0.0:9999"));
    }

    #[test]
    fn tcp_token_env_sets_single_token() {
        let cfg = load_with_env(|| {
            std::env::set_var("AIKOQL_TCP_TOKEN", "tok:acme:admin");
            let r = load(&argv(&["aikoql"]), None, None);
            std::env::remove_var("AIKOQL_TCP_TOKEN");
            r
        })
        .unwrap();
        assert_eq!(cfg.tcp_tokens, vec!["tok:acme:admin".to_string()]);
    }

    // R2 (review round 3): tcp_tokens follow REPLACEMENT precedence, not
    // union — a higher layer must be able to fully retract lower-layer
    // credentials (union means an operator can never revoke a TOML token).

    #[test]
    fn tcp_token_precedence_is_replacement_not_union() {
        let p = tmp_toml("[server]\ntcp_tokens = [\"old:acme:viewer\"]\n");
        let cfg = load_with_env(|| {
            std::env::set_var("AIKOQL_TCP_TOKEN", "new:acme:admin");
            let r = load(&argv(&["aikoql", "--config", &p]), None, None);
            std::env::remove_var("AIKOQL_TCP_TOKEN");
            r
        })
        .unwrap();
        // env REPLACES the TOML list — the TOML token is gone, not appended.
        assert_eq!(cfg.tcp_tokens, vec!["new:acme:admin".to_string()]);

        // Repeated --tcp-token flags accumulate within the CLI layer, then
        // replace every lower layer (still not a union).
        let cfg = load_with_env(|| {
            std::env::set_var("AIKOQL_TCP_TOKEN", "env:acme:admin");
            let r = load(
                &argv(&[
                    "aikoql",
                    "--config",
                    &p,
                    "--tcp-token",
                    "cli1:a:viewer",
                    "--tcp-token",
                    "cli2::admin",
                ]),
                None,
                None,
            );
            std::env::remove_var("AIKOQL_TCP_TOKEN");
            r
        })
        .unwrap();
        assert_eq!(
            cfg.tcp_tokens,
            vec!["cli1:a:viewer".to_string(), "cli2::admin".to_string()]
        );
    }

    fn tmp_token_file(content: &str) -> String {
        let n = TOML_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let p =
            std::env::temp_dir().join(format!("aikoql-token-test-{}-{n}.txt", std::process::id()));
        std::fs::write(&p, content).unwrap();
        TEMP_FILES.with(|t| t.borrow_mut().paths.push(p.clone()));
        p.to_string_lossy().into_owned()
    }

    #[test]
    fn tcp_token_file_env_reads_and_trims() {
        let f = tmp_token_file("  tok:acme:admin \n");
        let cfg = load_with_env(|| {
            std::env::set_var("AIKOQL_TCP_TOKEN_FILE", &f);
            let r = load(&argv(&["aikoql"]), None, None);
            std::env::remove_var("AIKOQL_TCP_TOKEN_FILE");
            r
        })
        .unwrap();
        assert_eq!(cfg.tcp_tokens, vec!["tok:acme:admin".to_string()]);
        let _ = std::fs::remove_file(&f);
    }

    #[test]
    fn tcp_token_file_wins_over_inline_env() {
        let f = tmp_token_file("file:acme:admin\n");
        let cfg = load_with_env(|| {
            std::env::set_var("AIKOQL_TCP_TOKEN_FILE", &f);
            std::env::set_var("AIKOQL_TCP_TOKEN", "inline:acme:viewer");
            let r = load(&argv(&["aikoql"]), None, None);
            std::env::remove_var("AIKOQL_TCP_TOKEN_FILE");
            std::env::remove_var("AIKOQL_TCP_TOKEN");
            r
        })
        .unwrap();
        assert_eq!(cfg.tcp_tokens, vec!["file:acme:admin".to_string()]);
        let _ = std::fs::remove_file(&f);
    }

    #[test]
    fn tcp_token_file_missing_is_error() {
        let f =
            std::env::temp_dir().join(format!("aikoql-token-missing-{}.txt", std::process::id()));
        let _ = std::fs::remove_file(&f);
        let err = load_with_env(|| {
            std::env::set_var("AIKOQL_TCP_TOKEN_FILE", &f);
            let r = load(&argv(&["aikoql"]), None, None);
            std::env::remove_var("AIKOQL_TCP_TOKEN_FILE");
            r
        })
        .unwrap_err();
        assert!(err.contains("AIKOQL_TCP_TOKEN_FILE"), "got: {err}");
    }

    #[test]
    fn tcp_token_file_empty_is_error() {
        let f = tmp_token_file("   \n");
        let err = load_with_env(|| {
            std::env::set_var("AIKOQL_TCP_TOKEN_FILE", &f);
            let r = load(&argv(&["aikoql"]), None, None);
            std::env::remove_var("AIKOQL_TCP_TOKEN_FILE");
            r
        })
        .unwrap_err();
        assert!(err.contains("empty"), "got: {err}");
        let _ = std::fs::remove_file(&f);
    }

    #[test]
    fn unknown_toml_key_rejected() {
        let p = tmp_toml("[server]\nbogus_key = 1\n");
        let err = load_t(&argv(&["aikoql", "--config", &p]), None, None).unwrap_err();
        assert!(err.contains("bogus_key"), "got: {err}");
    }

    #[test]
    fn encryption_defaults_disabled() {
        let cfg = load_bare(&argv(&["aikoql"])).unwrap();
        assert!(!cfg.encryption.enabled);
        assert_eq!(cfg.encryption.key_path, "./aikoql.key");
        assert!(cfg.encryption.passphrase.is_none());
        assert!(cfg.encryption.policies.is_empty());
    }

    #[test]
    fn subcommand_pipeline_sees_env_settings() {
        // R10 (review round 3): the subcommand open path (engine.rs
        // open_kernel_auto) runs the SAME load() pipeline as `serve` — env
        // encryption settings must reach it.
        let _guard = ENV_LOCK.lock().unwrap(); // justified: Mutex poison is unrecoverable
        std::env::set_var("AIKOQL_PASSPHRASE", "discover-test");
        let cfg = load(&[], None, None);
        std::env::remove_var("AIKOQL_PASSPHRASE");
        let enc = cfg.unwrap().encryption;
        assert_eq!(enc.passphrase.as_deref(), Some("discover-test"));
    }

    #[test]
    fn encryption_toml_parsed() {
        let p = tmp_toml(
            r#"
[encryption]
enabled = true
key_path = "/k/kf"
passphrase = "from-toml"

[encryption.policies]
employee = ["salary", "ssn"]
"#,
        );
        let cfg = load_t(&argv(&["aikoql", "--config", &p]), None, None).unwrap();
        assert!(cfg.encryption.enabled);
        assert_eq!(cfg.encryption.key_path, "/k/kf");
        assert_eq!(cfg.encryption.passphrase.as_deref(), Some("from-toml"));
        assert_eq!(
            cfg.encryption.policies.get("employee"),
            Some(&vec!["salary".to_string(), "ssn".to_string()])
        );
    }

    /// A field-encryption policy on a governed type is refused when the config loads: a DEK roll
    /// re-encrypts with one committed version per object, and only publication may version a
    /// governed record. The error names the type and points to the docs; an ordinary type loads.
    #[test]
    fn an_encryption_policy_on_a_governed_type_is_refused() {
        use aikoql_kernel::knowledge::governance::*;
        for ty in [
            aikoql_kernel::knowledge::ontology::ONTOLOGY_TYPE,
            IMPACT_TYPE,
            DECISION_TYPE,
            CERTIFICATION_TYPE,
            GOVERNANCE_POLICY_TYPE,
            ACTIVE_ONTOLOGY_TYPE,
        ] {
            let p = tmp_toml(&format!(
                "[encryption]\nenabled = true\npassphrase = \"pw\"\n\n[encryption.policies]\n\
                 employee = [\"ssn\"]\n\"{ty}\" = [\"rationale\"]\n"
            ));
            let err = load_t(&argv(&["aikoql", "--config", &p]), None, None)
                .expect_err(&format!("a policy on {ty} loaded"));
            assert!(err.contains(ty), "{ty}: {err}");
            assert!(err.contains("docs/SOURCES.md"), "{ty}: {err}");
        }
        let p = tmp_toml(
            "[encryption]\nenabled = true\npassphrase = \"pw\"\n\n[encryption.policies]\n\
             employee = [\"ssn\"]\n",
        );
        load_t(&argv(&["aikoql", "--config", &p]), None, None).expect("an ordinary type loads");
    }

    /// The decrypt-only setting that lets an upgraded database read its legacy ontologies: it
    /// names governed types only, sits beside the ordinary policies, and leaves the refusal of an
    /// ordinary policy on a governed type in force.
    #[test]
    fn legacy_decrypt_names_governed_types_only() {
        let ont = aikoql_kernel::knowledge::ontology::ONTOLOGY_TYPE;
        let p = tmp_toml(&format!(
            "[encryption]\nenabled = true\npassphrase = \"pw\"\n\n[encryption.policies]\n\
             employee = [\"ssn\"]\n\n[encryption.legacy_decrypt]\n\"{ont}\" = [\"version\"]\n"
        ));
        let cfg = load_t(&argv(&["aikoql", "--config", &p]), None, None)
            .expect("decrypt-only on a governed type loads");
        assert_eq!(
            cfg.encryption.legacy_decrypt.get(ont),
            Some(&vec!["version".to_string()])
        );
        assert!(!cfg.encryption.policies.contains_key(ont));

        let p = tmp_toml(
            "[encryption]\nenabled = true\npassphrase = \"pw\"\n\n\
             [encryption.legacy_decrypt]\nemployee = [\"ssn\"]\n",
        );
        let err = load_t(&argv(&["aikoql", "--config", &p]), None, None)
            .expect_err("decrypt-only on an ordinary type loaded");
        assert!(
            err.contains("legacy_decrypt") && err.contains("employee"),
            "{err}"
        );

        let p = tmp_toml(&format!(
            "[encryption]\nenabled = true\npassphrase = \"pw\"\n\n[encryption.policies]\n\
             \"{ont}\" = [\"version\"]\n\n[encryption.legacy_decrypt]\n\"{ont}\" = [\"version\"]\n"
        ));
        let err = load_t(&argv(&["aikoql", "--config", &p]), None, None)
            .expect_err("an ordinary policy on a governed type loaded beside decrypt-only");
        assert!(err.contains("[encryption.policies]"), "{err}");
    }

    #[test]
    fn encryption_passphrase_env_overrides_toml() {
        let p = tmp_toml("[encryption]\nenabled = true\npassphrase = \"from-toml\"\n");
        let cfg = load_with_env(|| {
            std::env::set_var("AIKOQL_PASSPHRASE", "from-env");
            let r = load(&argv(&["aikoql", "--config", &p]), None, None);
            std::env::remove_var("AIKOQL_PASSPHRASE");
            r
        })
        .unwrap();
        assert!(cfg.encryption.enabled);
        assert_eq!(cfg.encryption.passphrase.as_deref(), Some("from-env"));
    }

    #[test]
    fn the_log_file_is_configurable_and_defaults_to_beside_the_database() {
        let plain = tmp_toml("[logging]\nlevel = \"info\"\n");
        assert_eq!(
            load_t(&argv(&["aikoql", "--config", &plain]), None, None)
                .unwrap()
                .log_file,
            None
        );
        let set = tmp_toml("[logging]\nfile = \"/var/log/aikoql/server.log\"\n");
        assert_eq!(
            load_t(&argv(&["aikoql", "--config", &set]), None, None)
                .unwrap()
                .log_file
                .as_deref(),
            Some("/var/log/aikoql/server.log")
        );
        let off = tmp_toml("[logging]\nfile = \"off\"\n");
        assert_eq!(
            load_t(&argv(&["aikoql", "--config", &off]), None, None)
                .unwrap()
                .log_file
                .as_deref(),
            Some("off")
        );
        // env beats the file
        let cfg = load_with_env(|| {
            std::env::set_var("AIKOQL_LOG_FILE", "/env/aikoql.log");
            let r = load(&argv(&["aikoql", "--config", &set]), None, None);
            std::env::remove_var("AIKOQL_LOG_FILE");
            r
        })
        .unwrap();
        assert_eq!(cfg.log_file.as_deref(), Some("/env/aikoql.log"));
    }

    #[test]
    fn bad_log_level_rejected() {
        let p = tmp_toml("[logging]\nlevel = \"verbose\"\n");
        let err = load_t(&argv(&["aikoql", "--config", &p]), None, None).unwrap_err();
        assert!(err.contains("logging.level"), "got: {err}");
    }

    #[test]
    fn http_connection_capacity_accepts_only_bounded_server_settings() {
        assert_eq!(
            load_bare(&argv(&["aikoql"])).unwrap().max_http_connections,
            32
        );
        for limit in ["1", "32", "96", "128"] {
            let path = tmp_toml(&format!("[server]\nmax_http_connections = {limit}\n"));
            let config = load_t(&argv(&["aikoql", "--config", &path]), None, None);
            assert_eq!(
                config.unwrap().max_http_connections,
                limit.parse::<usize>().unwrap()
            );
        }
        for limit in ["0", "129", "-1", "1.5", "\"96\""] {
            let path = tmp_toml(&format!("[server]\nmax_http_connections = {limit}\n"));
            assert!(load_t(&argv(&["aikoql", "--config", &path]), None, None).is_err());
        }
    }

    #[test]
    fn env_and_cli_layers_apply_across_sections() {
        let p = tmp_toml(
            "[database]\npath = \"/toml/db\"\n[embedding]\nprovider = \"candle\"\n[server]\nmetrics_addr = \"127.0.0.1:1000\"\n",
        );
        let cfg = load_with_env(|| {
            std::env::set_var("AIKOQL_DB", "/env/db");
            std::env::set_var("AIKOQL_EMBEDDING_PROVIDER", "openai");
            let r = load(
                &argv(&["aikoql", "--config", &p, "--metrics-addr", "127.0.0.1:2000"]),
                None,
                None,
            );
            std::env::remove_var("AIKOQL_DB");
            std::env::remove_var("AIKOQL_EMBEDDING_PROVIDER");
            r
        })
        .unwrap();
        assert_eq!(cfg.db_path, "/env/db"); // env > TOML (database)
        assert_eq!(cfg.embedding_provider.as_deref(), Some("openai")); // env > TOML (embedding)
        assert_eq!(cfg.metrics_addr.as_deref(), Some("127.0.0.1:2000")); // CLI > all (server)
    }

    #[test]
    fn ingestion_policy_from_toml() {
        let d = load_bare(&argv(&["aikoql"])).unwrap().ingestion_policy;
        assert_eq!(d, aikoql_ingestion::ProcessingPolicy::default());
        let p = tmp_toml(
            "[ingestion]\nmax_pages = 10\nmax_image_dimension = 4000\nenable_ocr = false\nmax_ocr_seconds = 30\n",
        );
        let cfg = load_t(&argv(&["aikoql", "--config", &p]), None, None).unwrap();
        assert_eq!(cfg.ingestion_policy.max_pages, 10);
        assert_eq!(cfg.ingestion_policy.max_image_dimension, 4000);
        assert!(!cfg.ingestion_policy.enable_ocr);
        assert_eq!(cfg.ingestion_policy.max_ocr_seconds, 30);
        assert_eq!(cfg.ingestion_policy.max_image_count, d.max_image_count);
        let bad = tmp_toml("[ingestion]\nmax_pagez = 10\n");
        assert!(load_t(&argv(&["aikoql", "--config", &bad]), None, None).is_err());
        let zero = tmp_toml("[ingestion]\nmax_pages = 0\n");
        assert!(
            load_t(&argv(&["aikoql", "--config", &zero]), None, None).is_err(),
            "a zero page limit would refuse every document"
        );
    }

    #[test]
    fn chat_config_absent_means_disabled() {
        assert!(load_bare(&argv(&["aikoql"])).unwrap().chat.is_none());
    }

    #[test]
    fn chat_config_from_toml() {
        let p = tmp_toml(
            "[chat]\nurl = \"http://127.0.0.1:8080\"\nmodel = \"qwen\"\napi_key_env = \"CHAT_KEY\"\ntimeout_secs = 5\n",
        );
        let c = load_t(&argv(&["aikoql", "--config", &p]), None, None)
            .unwrap()
            .chat
            .unwrap();
        assert_eq!(c.url, "http://127.0.0.1:8080");
        assert_eq!(c.model, "qwen");
        assert_eq!(c.api_key_env.as_deref(), Some("CHAT_KEY"));
        assert_eq!(c.timeout_secs, 5);
        let d = tmp_toml("[chat]\nurl = \"https://x\"\nmodel = \"m\"\n");
        let c = load_t(&argv(&["aikoql", "--config", &d]), None, None)
            .unwrap()
            .chat
            .unwrap();
        assert_eq!((c.api_key_env, c.timeout_secs), (None, 60));
    }

    #[test]
    fn chat_config_rejects_typo_key() {
        let p = tmp_toml("[chat]\nurl = \"http://x\"\nmodle = \"x\"\n");
        let e = load_t(&argv(&["aikoql", "--config", &p]), None, None).unwrap_err();
        assert!(e.contains("modle"), "error should name the key: {e}");
    }

    #[test]
    fn chat_config_rejects_bad_url_empty_model_zero_timeout() {
        for body in [
            "url = \"ftp://x\"\nmodel = \"m\"\n",
            "url = \"http://x\"\nmodel = \"\"\n",
            "url = \"http://x\"\nmodel = \"m\"\ntimeout_secs = 0\n",
        ] {
            let p = tmp_toml(&format!("[chat]\n{body}"));
            assert!(
                load_t(&argv(&["aikoql", "--config", &p]), None, None).is_err(),
                "should reject: {body}"
            );
        }
    }

    #[test]
    fn source_registration_allow_list_parses_and_is_checked() {
        assert_eq!(
            load_bare(&argv(&["aikoql"])).unwrap().source_registration,
            Default::default(),
            "absent: every runtime registration is refused"
        );
        let directory = std::env::temp_dir().join("aikoql-sources").join("{tenant}");
        let directory = directory.to_str().unwrap();
        let ok = tmp_toml(&format!(
            "[source_registration]\nenv_prefixes = [\"SRC_{{tenant}}_\", \"OPS_SRC_\"]\nfile_dirs = [{}]\n",
            toml::Value::String(directory.to_owned())
        ));
        let cfg = load_bare(&argv(&["aikoql", "--config", &ok])).unwrap();
        assert_eq!(cfg.source_registration.env_prefixes.len(), 2);
        assert_eq!(cfg.source_registration.file_dirs, [directory]);
        for bad in [
            "[source_registration]\nenv_prefixes = [\"\"]\n",
            "[source_registration]\nenv_prefixes = [\"A\"]\n",
            "[source_registration]\nenv_prefixes = [\"A B_\"]\n",
            "[source_registration]\nfile_dirs = [\"relative/dir\"]\n",
            "[source_registration]\nfile_dirs = [\"/\"]\n",
            "[source_registration]\nfile_dirs = [\"/etc/../tmp\"]\n",
            "[source_registration]\nfile_dir = [\"/etc\"]\n",
        ] {
            let p = tmp_toml(bad);
            assert!(
                load_bare(&argv(&["aikoql", "--config", &p])).is_err(),
                "{bad}"
            );
        }
    }

    #[test]
    fn sources_absent_means_none() {
        assert!(load_bare(&argv(&["aikoql"])).unwrap().sources.is_empty());
    }

    #[test]
    fn sources_from_toml_parse_validate_and_reject_typos() {
        let ok = tmp_toml(
            "[[sources]]\nname = \"crm\"\nkind = \"postgres\"\nurl_env = \"CRM_URL\"\ntenant = \"acme\"\n\n[[sources]]\nname = \"logs\"\nkind = \"mongodb\"\nurl_env = \"LOGS_URI\"\ndatabase = \"logs\"\nsample_limit = 50\n",
        );
        let cfg = load_t(&argv(&["aikoql", "--config", &ok]), None, None).unwrap();
        assert_eq!(cfg.sources.len(), 2);
        assert_eq!(cfg.sources[0].tenant.as_deref(), Some("acme"));
        assert_eq!(cfg.sources[1].sample_limit, 50);
        let typo = tmp_toml(
            "[[sources]]\nname = \"a\"\nkind = \"sqlite\"\nurl_env = \"X\"\ndatabse = \"d\"\n",
        );
        let e = load_t(&argv(&["aikoql", "--config", &typo]), None, None).unwrap_err();
        assert!(e.contains("databse"), "{e}");
        let dup = tmp_toml("[[sources]]\nname = \"a\"\nkind = \"sqlite\"\nurl_env = \"X\"\n[[sources]]\nname = \"a\"\nkind = \"sqlite\"\nurl_env = \"Y\"\n");
        assert!(load_t(&argv(&["aikoql", "--config", &dup]), None, None).is_err());
    }

    #[test]
    fn tool_profile_from_toml_env_and_cli() {
        assert_eq!(load_bare(&argv(&["aikoql"])).unwrap().tool_profile, "full");
        let p = tmp_toml("[server]\ntool_profile = \"core\"\n");
        let file = argv(&["aikoql", "--config", &p]);
        assert_eq!(load_t(&file, None, None).unwrap().tool_profile, "core");
        let memory = tmp_toml("[server]\ntool_profile = \"code-memory\"\n");
        assert_eq!(
            load_t(&argv(&["aikoql", "--config", &memory]), None, None)
                .unwrap()
                .tool_profile,
            "code-memory"
        );
        let handoff = tmp_toml("[server]\ntool_profile = \"handoff\"\n");
        assert_eq!(
            load_t(&argv(&["aikoql", "--config", &handoff]), None, None)
                .unwrap()
                .tool_profile,
            "handoff"
        );
        let bad = tmp_toml("[server]\ntool_profile = \"tiny\"\n");
        assert!(load_t(&argv(&["aikoql", "--config", &bad]), None, None).is_err());
        let env = |v: &str, args: &[String]| {
            load_with_env(|| {
                std::env::set_var("AIKOQL_TOOL_PROFILE", v);
                let r = load(args, None, None);
                std::env::remove_var("AIKOQL_TOOL_PROFILE");
                r
            })
        };
        assert_eq!(
            env("full", &file).unwrap().tool_profile,
            "full",
            "env > TOML"
        );
        assert_eq!(
            env("code-memory", &file).unwrap().tool_profile,
            "code-memory"
        );
        assert!(env("tiny", &argv(&["aikoql"])).is_err());
        let cli = argv(&["aikoql", "--config", &p, "--tool-profile", "full"]);
        assert_eq!(
            load_t(&cli, None, None).unwrap().tool_profile,
            "full",
            "CLI > all"
        );
    }

    #[test]
    fn model_auto_install_from_toml_and_env() {
        assert!(!load_bare(&argv(&["aikoql"])).unwrap().model_auto_install);
        let p = tmp_toml("[embedding]\nauto_install = true\n");
        let on = argv(&["aikoql", "--config", &p]);
        assert!(load_t(&on, None, None).unwrap().model_auto_install);
        let env = |v: &str, args: &[String]| {
            load_with_env(|| {
                std::env::set_var("AIKOQL_MODEL_AUTO_INSTALL", v);
                let r = load(args, None, None);
                std::env::remove_var("AIKOQL_MODEL_AUTO_INSTALL");
                r
            })
            .unwrap()
            .model_auto_install
        };
        assert!(!env("0", &on), "env > TOML");
        assert!(env("true", &argv(&["aikoql"])));
    }

    #[test]
    fn metric_query_limits_from_toml() {
        use aikoql_kernel::metric_exec::Limits;
        assert_eq!(
            load_bare(&argv(&["aikoql"])).unwrap().metric_limits,
            Limits::default()
        );
        let p = tmp_toml("[metric_query]\nmax_rows_read = 10\ndeadline_ms = 500\n");
        let cfg = load_t(&argv(&["aikoql", "--config", &p]), None, None).unwrap();
        assert_eq!(cfg.metric_limits.max_rows_read, 10);
        assert_eq!(cfg.metric_limits.deadline_ms, Some(500));
        assert_eq!(cfg.metric_limits.max_groups, Limits::default().max_groups);
        let p = tmp_toml("[metric_query]\nmax_index_entries = 5000\n");
        let cfg = load_t(&argv(&["aikoql", "--config", &p]), None, None).unwrap();
        assert_eq!(cfg.metric_limits.max_index_entries, 5000);
        for bad in [
            "[metric_query]\nmax_index_entries = 0\n",
            "[metric_query]\nmax_rows_read = 0\n",
            "[metric_query]\ndeadline_ms = 0\n",
            "[metric_query]\nmax_row_read = 5\n",
            "[metric_query]\nmax_bytes = -1\n",
        ] {
            let p = tmp_toml(bad);
            assert!(
                load_t(&argv(&["aikoql", "--config", &p]), None, None).is_err(),
                "{bad}"
            );
        }
    }

    #[test]
    fn rate_limit_toml_parsed() {
        let p = tmp_toml("[rate_limit]\nenabled = false\nmax_calls_per_minute = 5\n");
        let cfg = load_t(&argv(&["aikoql", "--config", &p]), None, None).unwrap();
        assert!(!cfg.rate_enabled);
        assert_eq!(cfg.rate_max_calls_per_minute, 5);
    }

    #[test]
    fn positional_db_path_still_works() {
        let cfg = load_bare(&argv(&["aikoql", "./my-kb"])).unwrap();
        assert_eq!(cfg.db_path, "./my-kb");
    }

    #[test]
    fn license_path_env_else_data_dir_default() {
        let cfg = load_bare(&argv(&["aikoql"])).unwrap();
        assert_eq!(
            cfg.license_path,
            format!("{DEFAULT_DB_PATH}/.aikoql-license")
        );
        // a positional DB path moves the default next to the database
        let cfg = load_bare(&argv(&["aikoql", "/kb/x"])).unwrap();
        assert_eq!(cfg.license_path, "/kb/x/.aikoql-license");
        // AIKOQL_LICENSE wins over the default
        let cfg = load_with_env(|| {
            std::env::set_var("AIKOQL_LICENSE", "/lic/a.bin");
            let r = load(&argv(&["aikoql", "/kb/x"]), None, None);
            std::env::remove_var("AIKOQL_LICENSE");
            r
        })
        .unwrap();
        assert_eq!(cfg.license_path, "/lic/a.bin");
    }

    #[test]
    fn audit_retention_env_default_parsed_and_invalid_rejected() {
        assert_eq!(
            load_bare(&argv(&["aikoql"])).unwrap().audit_retention_days,
            90
        );
        let cfg = load_with_env(|| {
            std::env::set_var("AIKOQL_AUDIT_RETENTION_DAYS", "7");
            let r = load(&argv(&["aikoql"]), None, None);
            std::env::remove_var("AIKOQL_AUDIT_RETENTION_DAYS");
            r
        })
        .unwrap();
        assert_eq!(cfg.audit_retention_days, 7);
        for bad in ["0", "abc", "-3"] {
            let err = load_with_env(|| {
                std::env::set_var("AIKOQL_AUDIT_RETENTION_DAYS", bad);
                let r = load(&argv(&["aikoql"]), None, None);
                std::env::remove_var("AIKOQL_AUDIT_RETENTION_DAYS");
                r
            })
            .unwrap_err();
            assert!(err.contains("AIKOQL_AUDIT_RETENTION_DAYS"), "got: {err}");
        }
    }
}
