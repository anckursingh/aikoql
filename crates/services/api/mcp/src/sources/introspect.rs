//! Production adapters: a configured source -> `ConnectorMetadata`.
//!
//! Read-only by construction (SQLite opened `READ_ONLY`, Postgres session set
//! read-only, ClickHouse `readonly=1`), bounded (`max_containers`, per-call
//! timeout), and secret-free in every error.

use super::{SourceConfig, SourceKind};
use aikoql_ingestion::ConnectorMetadata;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Mode {
    /// Catalog metadata only; schemaless kinds (Mongo, Neo4j) infer names and
    /// types from a small sample and keep no ratios.
    Schema,
    /// Schemaless kinds also keep a value profile (types, presence, nulls)
    /// over `sample_limit` records. SQL kinds read the catalog either way.
    Sample,
}

/// Passwords hiding in a connection string: `password=…` pairs and the
/// `user:password@` part of a URL, raw and percent-decoded.
pub(crate) fn secrets_in(conn: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let lower = conn.to_ascii_lowercase();
    let mut from = 0;
    while let Some(i) = lower[from..].find("password=") {
        let start = from + i + "password=".len();
        let rest = &conn[start..];
        let value: String = match rest.strip_prefix('\'') {
            Some(q) => q.split('\'').next().unwrap_or("").to_string(),
            None => rest.split_whitespace().next().unwrap_or("").to_string(),
        };
        if !value.is_empty() {
            out.push(value);
        }
        from = start;
    }
    if let Some((_, after)) = conn.split_once("://") {
        let authority = after.split(['/', '?']).next().unwrap_or("");
        if let Some((userinfo, _)) = authority.rsplit_once('@') {
            if let Some((_, pw)) = userinfo.split_once(':') {
                out.push(pw.to_string());
                out.push(percent_decode(pw));
            }
        }
    }
    out.retain(|s| !s.is_empty());
    out
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            if let Ok(v) = u8::from_str_radix(&s[i + 1..i + 3], 16) {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Bounds blocking source calls. A driver that blocks forever on a silent
/// server cannot be interrupted, so the call runs on its own thread and the
/// request gives up at the deadline; abandoned threads are counted, and when
/// too many are still stuck new calls are refused instead of piling up.
pub(crate) struct Gate {
    stuck: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    max: usize,
}

/// Process-wide: at most this many abandoned calls may be stuck at once.
pub(crate) static GATE: std::sync::LazyLock<Gate> = std::sync::LazyLock::new(|| Gate::new(8));

impl Gate {
    pub(crate) fn new(max: usize) -> Gate {
        Gate {
            stuck: Default::default(),
            max,
        }
    }

    pub(crate) fn stuck(&self) -> usize {
        self.stuck.load(std::sync::atomic::Ordering::SeqCst)
    }

    pub(crate) fn run<T: Send + 'static>(
        &self,
        limit: std::time::Duration,
        f: impl FnOnce() -> Result<T, String> + Send + 'static,
    ) -> Result<T, String> {
        use std::sync::atomic::{AtomicU8, Ordering::SeqCst};
        use std::sync::{mpsc, Arc};
        if self.stuck() >= self.max {
            return Err(
                "too many calls are still waiting on unresponsive sources; try again later".into(),
            );
        }
        // 0 = running, 1 = finished, 2 = abandoned by the waiter
        let state = Arc::new(AtomicU8::new(0));
        let (tx, rx) = mpsc::channel();
        let (st, stuck) = (state.clone(), self.stuck.clone());
        std::thread::Builder::new()
            .name("source-call".into())
            .spawn(move || {
                let out = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f));
                if st.swap(1, SeqCst) == 2 {
                    stuck.fetch_sub(1, SeqCst); // a straggler came home
                }
                let _ = tx.send(out);
            })
            .map_err(|e| format!("could not start the source call: {e}"))?;
        let failed = || "the source call failed unexpectedly".to_string();
        match rx.recv_timeout(limit) {
            Ok(Ok(v)) => v,
            Ok(Err(_panic)) => Err(failed()),
            Err(mpsc::RecvTimeoutError::Timeout) => {
                // count first, then claim: a finish racing in between must find the
                // count already there to undo
                self.stuck.fetch_add(1, SeqCst);
                if state.compare_exchange(0, 2, SeqCst, SeqCst).is_ok() {
                    Err(format!("timed out after {}s", limit.as_secs().max(1)))
                } else {
                    self.stuck.fetch_sub(1, SeqCst);
                    match rx.recv_timeout(std::time::Duration::from_millis(200)) {
                        Ok(Ok(v)) => v,
                        _ => Err(failed()),
                    }
                }
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => Err(failed()),
        }
    }
}

/// Remove the connection string and any password from an error message.
pub(crate) fn scrub(msg: &str, conn: &str) -> String {
    let mut out = msg.to_string();
    if !conn.is_empty() {
        out = out.replace(conn, "***");
    }
    for secret in secrets_in(conn) {
        out = out.replace(&secret, "***");
    }
    out
}

use aikoql_ingestion::{
    ContainerInfo, ContainerProfile, FieldInfo, FieldProfile, ProfileBudget, Provenance,
    ReferenceInfo,
};
use std::collections::{BTreeMap, HashSet};

fn non_null(types: &[String]) -> Vec<&String> {
    types.iter().filter(|t| t.as_str() != "Null").collect()
}

pub(super) fn map_mongo(
    name: &str,
    stats: &[aikoql_mongodb::FieldStats],
    mode: Mode,
) -> ContainerInfo {
    ContainerInfo {
        name: name.to_string(),
        fields: stats
            .iter()
            .map(|f| {
                let types = non_null(&f.types);
                FieldInfo {
                    name: f.name.clone(),
                    data_type: if types.is_empty() {
                        "Null".to_string()
                    } else {
                        types
                            .iter()
                            .map(|t| t.as_str())
                            .collect::<Vec<_>>()
                            .join("|")
                    },
                    is_primary_key: f.name == "_id",
                    nullable: f.name != "_id" && (f.nulls > 0 || f.present < f.samples),
                    is_unique: false,
                    provenance: Provenance::Observed,
                    profile: (mode == Mode::Sample).then(|| FieldProfile {
                        types: f.types.clone(),
                        presence_ratio: Some(f.presence_ratio()),
                        null_ratio: Some(f.null_ratio()),
                        samples: f.samples,
                        ..Default::default()
                    }),
                }
            })
            .collect(),
        ..Default::default()
    }
}

fn map_neo4j(label: &str, props: &[aikoql_neo4j::LabelProp], mode: Mode) -> ContainerInfo {
    ContainerInfo {
        name: label.to_string(),
        fields: props
            .iter()
            .map(|p| FieldInfo {
                name: p.name.clone(),
                data_type: if p.types.is_empty() {
                    "Any".to_string()
                } else {
                    p.types.join("|")
                },
                nullable: !p.mandatory,
                provenance: Provenance::Observed,
                // the schema procedure reports types and "mandatory", never how many nodes it looked at:
                // presence and nulls are unknown, not numbers from zero samples
                profile: (mode == Mode::Sample).then(|| FieldProfile {
                    types: p.types.clone(),
                    samples: 0,
                    unknown: ["presence_ratio", "null_ratio"]
                        .into_iter()
                        .map(|s| (s.to_string(), aikoql_ingestion::Unknown::Unsupported))
                        .collect(),
                    ..Default::default()
                }),
                ..Default::default()
            })
            .collect(),
        ..Default::default()
    }
}

/// Attach a label's indexes and constraints. A uniqueness / node-key
/// constraint is a guarantee (unique group, unique field); an existence or
/// node-key constraint makes its properties mandatory; a plain index is not.
/// What a Neo4j source would not show of its catalog, or `None` when both lists were read. The
/// uniqueness keys come from the constraints, so either list failing leaves the indexes unknown.
fn neo4j_catalog_unknown<I, C>(
    indexes: &Result<I, String>,
    constraints: &Result<C, String>,
) -> Option<String> {
    let e = indexes.as_ref().err().or(constraints.as_ref().err())?;
    Some(if e.starts_with("Neo.ClientError.Security.") {
        NOT_PERMITTED.into()
    } else if e.contains("timed out") {
        "budget".into()
    } else {
        // an older server without SHOW, or any other failure: never read as "none"
        "unsupported".into()
    })
}

fn apply_neo4j_schema(
    container: &mut ContainerInfo,
    indexes: &[aikoql_neo4j::SchemaIndex],
    constraints: &[aikoql_neo4j::SchemaConstraint],
) {
    let label = container.name.clone();
    container.indexes = indexes
        .iter()
        .filter(|i| i.labels.contains(&label) && !i.properties.is_empty())
        .map(|i| aikoql_ingestion::IndexInfo {
            name: i.name.clone(),
            columns: i.properties.clone(),
            unique: i.unique,
            method: Some(i.kind.to_lowercase()),
            predicate: None,
        })
        .collect();
    for k in constraints
        .iter()
        .filter(|k| k.labels.contains(&label) && !k.properties.is_empty())
    {
        let unique = matches!(k.kind.as_str(), "UNIQUENESS" | "NODE_KEY");
        let mandatory = matches!(k.kind.as_str(), "NODE_KEY" | "NODE_PROPERTY_EXISTENCE");
        if unique && !container.unique_groups.contains(&k.properties) {
            container.unique_groups.push(k.properties.clone());
        }
        for f in container
            .fields
            .iter_mut()
            .filter(|f| k.properties.contains(&f.name))
        {
            f.is_unique |= unique && k.properties.len() == 1;
            f.nullable &= !mandatory;
        }
    }
}

fn map_clickhouse(t: &aikoql_clickhouse::TableSchema) -> ContainerInfo {
    ContainerInfo {
        name: t.name.clone(),
        fields: t
            .columns
            .iter()
            .map(|c| FieldInfo {
                name: c.name.clone(),
                data_type: c.ch_type.clone(),
                is_primary_key: c.in_primary_key,
                nullable: c.is_nullable,
                ..Default::default()
            })
            .collect(),
        row_count: Some(t.row_count_estimate),
        kind: match t.engine.as_str() {
            "MaterializedView" => Some("materialized_view".to_string()),
            "View" | "LiveView" | "WindowView" => Some("view".to_string()),
            _ => None,
        },
        properties: [
            ("engine", t.engine.clone()),
            ("sorting_key", t.sorting_key.join(", ")),
            ("primary_key", t.primary_key.join(", ")),
            ("partition_key", t.partition_key.clone()),
            ("as_select", t.as_select.chars().take(4_000).collect()),
        ]
        .into_iter()
        .filter(|(_, v)| !v.is_empty())
        .map(|(k, v)| (k.to_string(), v))
        .collect(),
        indexes: t
            .skip_indexes
            .iter()
            .map(|i| aikoql_ingestion::IndexInfo {
                name: i.name.clone(),
                columns: vec![i.expr.clone()],
                unique: false,
                method: Some(i.kind.clone()),
                predicate: None,
            })
            .collect(),
        indexes_unknown: t
            .skip_indexes_unknown
            .then(|| aikoql_clickhouse::NOT_PERMITTED.to_string()),
        ..Default::default()
    }
}

/// Views point at the tables they read: `view -derived_from-> table`.
fn clickhouse_lineage(tables: &[aikoql_clickhouse::TableSchema]) -> Vec<ReferenceInfo> {
    let known: HashSet<&str> = tables.iter().map(|t| t.name.as_str()).collect();
    let mut out: Vec<ReferenceInfo> = tables
        .iter()
        .flat_map(|source| {
            source
                .dependents
                .iter()
                .filter(|d| known.contains(d.as_str()))
                .map(|view| ReferenceInfo {
                    from_container: view.clone(),
                    from_fields: Vec::new(),
                    to_container: source.name.clone(),
                    to_fields: Vec::new(),
                    name: Some("derived_from".to_string()),
                })
        })
        .collect();
    out.sort_by(|a, b| {
        (&a.from_container, &a.to_container).cmp(&(&b.from_container, &b.to_container))
    });
    out.dedup_by(|a, b| a.from_container == b.from_container && a.to_container == b.to_container);
    out
}

fn map_postgres(t: &aikoql_postgres::TableSchema) -> ContainerInfo {
    ContainerInfo {
        name: pg_container(&t.schema, &t.name),
        fields: t
            .columns
            .iter()
            .map(|c| FieldInfo {
                name: c.name.clone(),
                data_type: c.pg_type.clone(),
                is_primary_key: c.is_primary_key,
                nullable: c.is_nullable,
                is_unique: t
                    .unique_groups
                    .iter()
                    .any(|g| g.len() == 1 && g[0] == c.name),
                ..Default::default()
            })
            .collect(),
        row_count: u64::try_from(t.row_count_estimate).ok(),
        schema: (!t.schema.is_empty()).then(|| t.schema.clone()),
        unique_groups: t.unique_groups.clone(),
        indexes: t
            .indexes
            .iter()
            .map(|i| aikoql_ingestion::IndexInfo {
                name: i.name.clone(),
                columns: i.columns.clone(),
                unique: i.unique,
                method: Some(i.method.clone()),
                predicate: i.predicate.clone(),
            })
            .collect(),
        checks: t
            .checks
            .iter()
            .map(|k| aikoql_ingestion::CheckInfo {
                name: k.name.clone(),
                expression: k.expression.clone(),
            })
            .collect(),
        ..Default::default()
    }
}

/// A Postgres table's container name: the table in `public` (or an unknown schema), else
/// `schema:table`, so same-named tables of different schemas never share a name.
pub(crate) fn pg_container(schema: &str, table: &str) -> String {
    if schema.is_empty() || schema == "public" {
        table.to_string()
    } else {
        format!("{schema}:{table}")
    }
}

/// The Postgres table a container names (its name without the `schema:` it was given).
pub(crate) fn pg_table(c: &ContainerInfo) -> &str {
    c.schema
        .as_deref()
        .filter(|s| *s != "public")
        .and_then(|s| c.name.strip_prefix(s))
        .and_then(|rest| rest.strip_prefix(':'))
        .unwrap_or(&c.name)
}

fn map_pg_fks(
    fks: &[aikoql_postgres::ForeignKeyInfo],
    included: &HashSet<String>,
) -> Vec<ReferenceInfo> {
    fks.iter()
        .map(|f| {
            (
                f,
                pg_container(&f.child_schema, &f.child_table),
                pg_container(&f.parent_schema, &f.parent_table),
            )
        })
        .filter(|(_, child, parent)| included.contains(child) && included.contains(parent))
        .map(|(f, child, parent)| ReferenceInfo {
            from_container: child,
            from_fields: if f.child_columns.is_empty() {
                vec![f.child_column.clone()]
            } else {
                f.child_columns.clone()
            },
            to_container: parent,
            to_fields: if f.parent_columns.is_empty() {
                vec![f.parent_column.clone()]
            } else {
                f.parent_columns.clone()
            },
            name: Some(f.constraint_name.clone()),
        })
        .collect()
}

pub(crate) fn introspect_source(
    src: &SourceConfig,
    mode: Mode,
) -> Result<ConnectorMetadata, String> {
    introspect_with(src, &src.connection()?, mode)
}

/// Introspect with an already-resolved connection string (what tests use).
pub(crate) fn introspect_with(
    src: &SourceConfig,
    conn: &str,
    mode: Mode,
) -> Result<ConnectorMetadata, String> {
    run(src, conn, mode, None).map(|(meta, _)| meta)
}

/// A container's profile: what was read, under which limits, and each profiled field's statistics.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub(crate) struct Profiled {
    pub profile: ContainerProfile,
    pub fields: BTreeMap<String, FieldProfile>,
}

/// Attach stored profiles to the containers and fields of `meta` they were taken from.
pub(crate) fn attach_profiles(
    meta: &mut ConnectorMetadata,
    mut profiles: BTreeMap<String, Profiled>,
) {
    for c in &mut meta.containers {
        if let Some(p) = profiles.remove(&c.name) {
            for f in &mut c.fields {
                f.profile = p.fields.get(&f.name).cloned();
            }
            c.profile = Some(p.profile);
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, serde::Serialize)]
pub(crate) struct Profiles {
    pub containers: BTreeMap<String, Profiled>,
    /// The rows each container's read returned, kept only until its links are checked.
    #[serde(skip)]
    pub kept: BTreeMap<String, aikoql_ingestion::KeptRows>,
    /// What checking the source's links found (profile mode only).
    #[serde(skip)]
    pub links: Option<LinkRecord>,
    /// `exclude` entries that name no discovered column, as (container, column).
    pub unmatched_exclude: Vec<(String, String)>,
}

/// What one profile run's link check found.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct LinkRecord {
    pub verified: aikoql_ingestion::Verified,
    pub candidates_cut: usize,
    /// The bounded complete-data recovery pass abstained because coverage was incomplete.
    pub recovery_limited: bool,
    /// Containers whose rows were not kept, past the memory cap.
    pub kept_cut: usize,
    /// (`source.container.field`, `source.container`) of every child column and parent the check
    /// looked at: the name rule's link from that column to that parent is replaced; any other
    /// name-rule link stands.
    pub considered: Vec<(String, String)>,
}

struct ProfileArgs {
    /// The source's name: links are named `source.container.field`.
    source: String,
    budget: ProfileBudget,
    deadline: std::time::Instant,
    /// When link verification must stop, inside the gate's limit.
    verify_by: std::time::Instant,
    /// The kernel's clock when the run began: when its links were observed.
    observed_at: u64,
    exclude: BTreeMap<String, Vec<String>>,
    reveal: BTreeMap<String, Vec<String>>,
    /// The source's kind and re-admitted reserved columns: link checks read the business view
    /// (AIKOQL-005), never a loader's columns.
    kind: &'static str,
    admit_reserved: BTreeMap<String, Vec<String>>,
}

/// The most a profile of `src` may read: its `sample_limit` rows, `profile_max_bytes` bytes and three
/// quarters of its timeout. A caller's budget may lower these, never raise them.
pub(crate) fn profile_ceiling(src: &SourceConfig) -> ProfileBudget {
    ProfileBudget {
        rows: u64::from(src.sample_limit),
        bytes: src.profile_max_bytes,
        ms: src.timeout_secs.saturating_mul(750),
    }
}

/// Profile mode within `budget` (checked by the caller against `profile_ceiling`).
pub(crate) fn profile_source(
    src: &SourceConfig,
    budget: ProfileBudget,
    observed_at: u64,
) -> Result<(ConnectorMetadata, Profiles), String> {
    profile_run(src, &src.connection()?, budget, None, observed_at)
}

#[cfg(test)]
/// Profile mode: the sample-mode schema exactly as `sample` returns it, plus a bounded profile of each
/// container's values, within the source's ceiling.
pub(crate) fn profile_with(
    src: &SourceConfig,
    conn: &str,
) -> Result<(ConnectorMetadata, Profiles), String> {
    profile_budgeted(src, conn, profile_ceiling(src))
}

#[cfg(test)]
/// Profile mode with link verification due by `by` (what tests use to run verification out of time).
pub(crate) fn profile_verify_by(
    src: &SourceConfig,
    conn: &str,
    by: std::time::Instant,
) -> Result<(ConnectorMetadata, Profiles), String> {
    profile_run(src, conn, profile_ceiling(src), Some(by), 0)
}

#[cfg(test)]
/// Profile mode with `ms` for profiling (what tests use to run out of time).
pub(crate) fn profile_within(
    src: &SourceConfig,
    conn: &str,
    ms: u64,
) -> Result<(ConnectorMetadata, Profiles), String> {
    profile_budgeted(
        src,
        conn,
        ProfileBudget {
            ms,
            ..profile_ceiling(src)
        },
    )
}

#[cfg(test)]
fn profile_budgeted(
    src: &SourceConfig,
    conn: &str,
    budget: ProfileBudget,
) -> Result<(ConnectorMetadata, Profiles), String> {
    profile_run(src, conn, budget, None, 0)
}

fn profile_run(
    src: &SourceConfig,
    conn: &str,
    budget: ProfileBudget,
    verify_by: Option<std::time::Instant>,
    observed_at: u64,
) -> Result<(ConnectorMetadata, Profiles), String> {
    let ms = budget.ms;
    let now = std::time::Instant::now();
    let args = ProfileArgs {
        source: src.name.clone(),
        budget,
        deadline: now + std::time::Duration::from_millis(ms),
        // the gate allows the whole timeout and a little more; verification ends well inside it
        verify_by: verify_by.unwrap_or(
            now + std::time::Duration::from_millis(src.timeout_secs.saturating_mul(950)),
        ),
        observed_at,
        exclude: src.exclude.clone(),
        reveal: src.reveal.clone(),
        kind: src.kind.as_str(),
        admit_reserved: src.admit_reserved.clone(),
    };
    run(src, conn, Mode::Sample, Some(args))
}

fn run(
    src: &SourceConfig,
    conn: &str,
    mode: Mode,
    profile: Option<ProfileArgs>,
) -> Result<(ConnectorMetadata, Profiles), String> {
    let ms = src.timeout_secs.saturating_mul(1000);
    let max = src.max_containers as usize;
    let sample = match mode {
        Mode::Schema => src.sample_limit.min(20),
        Mode::Sample => src.sample_limit,
    };
    let (kind, conn_owned, database) = (
        src.kind,
        conn.to_string(),
        src.database.clone().unwrap_or_default(),
    );
    // the connector ends its own work just inside the gate's limit, so the thread returns
    let own = std::time::Duration::from_millis(ms + 1_000);
    let result = GATE.run(
        std::time::Duration::from_millis(ms + 1_500),
        move || match kind {
            SourceKind::Sqlite => sqlite_meta(&conn_owned, ms, max, own, profile.as_ref()),
            SourceKind::Postgres => postgres_meta(&conn_owned, ms, max, profile.as_ref()),
            SourceKind::Mongodb => mongo_meta(
                &conn_owned,
                &database,
                ms,
                max,
                sample,
                mode,
                own,
                profile.as_ref(),
            ),
            SourceKind::Neo4j => neo4j_meta(&conn_owned, ms, max, sample, mode, profile.as_ref()),
            SourceKind::Clickhouse => {
                clickhouse_meta(&conn_owned, &database, ms, max, profile.as_ref())
            }
        },
    );
    let ((containers, references, truncated, version), mut profiles) =
        result.map_err(|e| format!("source {}: {}", src.name, scrub(&e, conn)))?;
    mark_reference_keys(&references, &mut profiles);
    Ok((
        ConnectorMetadata {
            connector_type: src.kind.as_str().to_string(),
            label: src.name.clone(),
            containers,
            references,
            version,
            truncated,
        },
        profiles,
    ))
}

/// A column that references another container is a key as well: the detectors saw only its own container's key.
fn mark_reference_keys(references: &[ReferenceInfo], profiles: &mut Profiles) {
    for r in references {
        let Some(p) = profiles.containers.get_mut(&r.from_container) else {
            continue;
        };
        for f in &r.from_fields {
            if let Some(c) = p
                .fields
                .get_mut(f)
                .and_then(|fp| fp.semantic_types.as_mut())
            {
                aikoql_ingestion::mark_key(c);
            }
        }
    }
}

type Parts = (Vec<ContainerInfo>, Vec<ReferenceInfo>, bool, Option<String>);

fn cap(mut names: Vec<String>, max: usize) -> (Vec<String>, bool) {
    names.sort();
    names.dedup();
    let truncated = names.len() > max;
    names.truncate(max);
    (names, truncated)
}

fn sqlite_meta(
    path: &str,
    ms: u64,
    max: usize,
    own: std::time::Duration,
    profile: Option<&ProfileArgs>,
) -> Result<(Parts, Profiles), String> {
    let started = std::time::Instant::now();
    let mut c = aikoql_sqlite::SqliteConnector::open_read_only(path, ms)?
        .with_deadline(own.saturating_sub(started.elapsed()));
    let (table_names, tables_truncated) = cap(c.list_tables()?, max);
    let remaining = max.saturating_sub(table_names.len());
    let (view_names, views_truncated) = cap(c.list_views()?, remaining);
    let mut truncated = tables_truncated || views_truncated;
    let included: HashSet<String> = table_names.iter().cloned().collect();
    let mut containers = Vec::with_capacity(table_names.len() + view_names.len());
    let mut keys = BTreeMap::new();
    for (n, is_view) in table_names
        .iter()
        .map(|s| (s, false))
        .chain(view_names.iter().map(|s| (s, true)))
    {
        let t = match c.introspect_table_with(n, false) {
            Ok(t) => t,
            Err(e)
                if is_view
                    && !e.to_ascii_lowercase().contains("timeout")
                    && !e.to_ascii_lowercase().contains("interrupted") =>
            {
                truncated = true;
                continue;
            }
            Err(e) => return Err(e),
        };
        if !is_view {
            keys.insert(t.name.clone(), t.primary_key.clone());
        }
        containers.push(ContainerInfo {
            name: t.name.clone(),
            fields: t
                .columns
                .iter()
                .map(|col| FieldInfo {
                    name: col.name.clone(),
                    data_type: col.sqlite_type.clone(),
                    is_primary_key: !is_view && col.is_primary_key,
                    nullable: col.is_nullable && (is_view || !col.is_primary_key),
                    is_unique: !is_view
                        && t.unique_groups
                            .iter()
                            .any(|g| g.len() == 1 && g[0] == col.name),
                    ..Default::default()
                })
                .collect(),
            row_count: None,
            schema: None,
            unique_groups: if is_view { Vec::new() } else { t.unique_groups },
            kind: is_view.then(|| "view".to_string()),
            ..Default::default()
        });
    }
    let references = c
        .introspect_foreign_keys()?
        .into_iter()
        .filter(|f| included.contains(&f.child_table) && included.contains(&f.parent_table))
        .map(|f| ReferenceInfo {
            from_container: f.child_table,
            from_fields: f.child_columns,
            to_container: f.parent_table,
            to_fields: f.parent_columns,
            name: Some(f.constraint_name),
        })
        .collect();
    // SQLite matches names without regard to ASCII case
    let same = |x: &str, y: &str| x.eq_ignore_ascii_case(y);
    let mut profiles = profile
        .map(|a| {
            profile_containers(&containers, &keys, a, same, |t, cols, order, ms| {
                c.sample_rows(
                    &t.name,
                    cols,
                    order,
                    a.budget.rows,
                    PROFILE_CHARS,
                    a.budget.bytes,
                    ms,
                )
                .map(|s| Read {
                    rows: s.rows,
                    bytes: s.bytes,
                    stopped: s.stopped,
                    observed: BTreeMap::new(),
                    columns: None,
                })
            })
        })
        .unwrap_or_default();
    if let Some(a) = profile {
        verify_source(
            &containers,
            &mut profiles,
            a,
            same,
            &mut SqliteProbe(&mut c),
        );
    }
    Ok(((containers, references, truncated, None), profiles))
}

/// What a probe's answer means for verification: a count, a spent budget, or no answer.
fn probed(r: Result<Option<u64>, String>) -> aikoql_ingestion::Probed {
    use aikoql_ingestion::Probed;
    match r {
        Ok(Some(n)) => Probed::Found(n),
        Ok(None) => Probed::Budget,
        // a connector that ran past its own deadline gave no answer in time
        Err(e) if e == "timed out" => Probed::Budget,
        Err(_) => Probed::Unsupported,
    }
}

/// Asks Postgres itself whether a parent's key holds the child's values.
struct PostgresProbe<'a> {
    c: &'a mut aikoql_postgres::PostgresConnector,
    /// container -> (schema, table)
    schemas: BTreeMap<String, (Option<String>, String)>,
}

impl aikoql_ingestion::KeyProbe for PostgresProbe<'_> {
    fn probe(
        &mut self,
        parent: &str,
        key: &[String],
        tuples: &[Vec<String>],
        ms: u64,
    ) -> aikoql_ingestion::Probed {
        let key: Vec<&str> = key.iter().map(String::as_str).collect();
        let (schema, table) = self
            .schemas
            .get(parent)
            .cloned()
            .unwrap_or_else(|| (None, parent.to_string()));
        probed(
            self.c
                .count_present(schema.as_deref(), &table, &key, tuples, ms)
                .map(|p| p.found),
        )
    }
}

/// Asks ClickHouse itself whether a parent's key holds the child's values.
struct ClickHouseProbe<'a>(&'a aikoql_clickhouse::ClickHouseConnector);

impl aikoql_ingestion::KeyProbe for ClickHouseProbe<'_> {
    fn probe(
        &mut self,
        parent: &str,
        key: &[String],
        tuples: &[Vec<String>],
        ms: u64,
    ) -> aikoql_ingestion::Probed {
        let key: Vec<&str> = key.iter().map(String::as_str).collect();
        probed(
            self.0
                .count_present(parent, &key, tuples, ms)
                .map(|p| p.found),
        )
    }
}

/// Asks Mongo itself whether a parent's key field holds the child's values, each sent as the BSON
/// type the parent field was seen to hold; a field of mixed or unknown type is not asked.
struct MongoProbe<'a> {
    c: &'a aikoql_mongodb::MongoConnector,
    /// The types each container's fields were seen to hold.
    types: BTreeMap<String, BTreeMap<String, Vec<String>>>,
}

impl aikoql_ingestion::KeyProbe for MongoProbe<'_> {
    fn probe(
        &mut self,
        parent: &str,
        key: &[String],
        tuples: &[Vec<String>],
        ms: u64,
    ) -> aikoql_ingestion::Probed {
        use aikoql_ingestion::Probed;
        let [field] = key else {
            return Probed::Unsupported;
        };
        let Some(types) = self.types.get(parent).and_then(|f| f.get(field)) else {
            return Probed::Unsupported;
        };
        let values: Option<Vec<aikoql_mongodb::ProbeValue>> = tuples
            .iter()
            .map(|t| aikoql_mongodb::bson_from_text(t.first()?, types))
            .collect();
        match values {
            Some(v) => probed(self.c.count_present(parent, field, &v, ms).map(|p| p.found)),
            None => Probed::Unsupported,
        }
    }
}

/// An engine that cannot be asked: only a parent read in full can verify a link.
struct NoProbe;

impl aikoql_ingestion::KeyProbe for NoProbe {
    fn probe(
        &mut self,
        _: &str,
        _: &[String],
        _: &[Vec<String>],
        _: u64,
    ) -> aikoql_ingestion::Probed {
        aikoql_ingestion::Probed::Unsupported
    }
}

/// P1-10a (LLD §5) — per-session ontology verification probe accounting.
/// Preserves the distinction between verified, disproved, budget/timeout,
/// unsupported, and provider errors without changing caller decisions.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub(crate) struct ProbeStats {
    pub calls: u64,
    pub verified: u64,
    pub disproved: u64,
    pub unknown_budget: u64,
    pub unsupported: u64,
    pub provider_error: u64,
    pub elapsed_us: u64,
}

impl ProbeStats {
    fn record_bool(&mut self, r: &Result<Option<bool>, String>, elapsed_us: u64) {
        self.calls += 1;
        self.elapsed_us = self.elapsed_us.saturating_add(elapsed_us);
        match r {
            Ok(Some(true)) => self.verified += 1,
            Ok(Some(false)) => self.disproved += 1,
            Ok(None) => self.unknown_budget += 1,
            Err(e) if e == "timed out" => self.unknown_budget += 1,
            Err(_) => self.provider_error += 1,
        }
    }

    fn record_counts(&mut self, r: &Result<Option<(u64, u64)>, String>, elapsed_us: u64) {
        self.calls += 1;
        self.elapsed_us = self.elapsed_us.saturating_add(elapsed_us);
        match r {
            Ok(Some(_)) => self.verified += 1,
            Ok(None) => self.unknown_budget += 1,
            Err(e) if e == "timed out" => self.unknown_budget += 1,
            Err(_) => self.provider_error += 1,
        }
    }
}

/// Asks SQLite itself whether a parent's key holds the child's values.
struct SqliteProbe<'a>(&'a mut aikoql_sqlite::SqliteConnector);

/// Same SQLite probe, recording P1-10a outcome counters into `stats`.
#[cfg(test)]
struct TrackedSqliteProbe<'a> {
    c: &'a mut aikoql_sqlite::SqliteConnector,
    stats: &'a mut ProbeStats,
}

#[cfg(test)]
impl aikoql_ingestion::KeyProbe for TrackedSqliteProbe<'_> {
    fn unique_key(&mut self, parent: &str, column: &str, ms: u64) -> Option<bool> {
        let t = std::time::Instant::now();
        let res = self.c.column_is_unique(parent, column, ms);
        self.stats.record_bool(&res, t.elapsed().as_micros() as u64);
        res.ok().flatten()
    }

    fn full_relationship(
        &mut self,
        candidate: &aikoql_ingestion::LinkCandidate,
        ms: u64,
    ) -> Option<(u64, u64)> {
        let ([child], [parent]) = (
            candidate.child_cols.as_slice(),
            candidate.parent_cols.as_slice(),
        ) else {
            self.stats.calls += 1;
            self.stats.unsupported += 1;
            return None;
        };
        let t = std::time::Instant::now();
        let res =
            self.c
                .relationship_counts(&candidate.child, child, &candidate.parent, parent, ms);
        self.stats
            .record_counts(&res, t.elapsed().as_micros() as u64);
        res.ok().flatten()
    }

    fn probe(
        &mut self,
        parent: &str,
        key: &[String],
        tuples: &[Vec<String>],
        ms: u64,
    ) -> aikoql_ingestion::Probed {
        use aikoql_ingestion::Probed;
        let t = std::time::Instant::now();
        let key: Vec<&str> = key.iter().map(String::as_str).collect();
        let res = self.c.count_present(parent, &key, tuples, ms);
        self.stats.calls += 1;
        self.stats.elapsed_us = self
            .stats
            .elapsed_us
            .saturating_add(t.elapsed().as_micros() as u64);
        match res {
            Ok(aikoql_sqlite::Probe { found: Some(n), .. }) => {
                self.stats.verified += 1;
                Probed::Found(n)
            }
            Ok(_) => {
                self.stats.unknown_budget += 1;
                Probed::Budget
            }
            Err(e) if e == "timed out" => {
                self.stats.unknown_budget += 1;
                Probed::Budget
            }
            Err(_) => {
                self.stats.provider_error += 1;
                Probed::Unsupported
            }
        }
    }
}

impl aikoql_ingestion::KeyProbe for SqliteProbe<'_> {
    fn unique_key(&mut self, parent: &str, column: &str, ms: u64) -> Option<bool> {
        self.0.column_is_unique(parent, column, ms).ok().flatten()
    }
    fn full_relationship(
        &mut self,
        candidate: &aikoql_ingestion::LinkCandidate,
        ms: u64,
    ) -> Option<(u64, u64)> {
        let ([child], [parent]) = (
            candidate.child_cols.as_slice(),
            candidate.parent_cols.as_slice(),
        ) else {
            return None;
        };
        self.0
            .relationship_counts(&candidate.child, child, &candidate.parent, parent, ms)
            .ok()
            .flatten()
    }

    fn probe(
        &mut self,
        parent: &str,
        key: &[String],
        tuples: &[Vec<String>],
        ms: u64,
    ) -> aikoql_ingestion::Probed {
        use aikoql_ingestion::Probed;
        let key: Vec<&str> = key.iter().map(String::as_str).collect();
        match self.0.count_present(parent, &key, tuples, ms) {
            Ok(aikoql_sqlite::Probe { found: Some(n), .. }) => Probed::Found(n),
            Ok(_) => Probed::Budget,
            Err(_) => Probed::Unsupported,
        }
    }
}

/// The most engine probes one source's verification asks.
const MAX_PROBES: usize = 200;
/// The most one probe may take.
const PROBE_MS: u64 = 2_000;
/// The most memory read rows held for verification take, over all containers, counting each
/// cell's own size as well as its text; past it a container's rows are dropped and its links are
/// left unverified.
const MAX_KEPT_BYTES: u64 = 64 << 20;

/// Whether `exclude` covers field `f` of container `t`: an excluded path covers its children ("p"
/// covers "p.city"), since excluding more is the safe side.
fn is_excluded(
    exclude: &BTreeMap<String, Vec<String>>,
    same: fn(&str, &str) -> bool,
    t: &str,
    f: &str,
) -> bool {
    let covers = |e: &str| {
        same(e, f)
            || f.get(..e.len()).is_some_and(|head| same(head, e))
                && f.as_bytes().get(e.len()) == Some(&b'.')
    };
    exclude
        .iter()
        .any(|(mt, cols)| same(mt, t) && cols.iter().any(|e| covers(e)))
}

/// Checks the source's own link candidates against the rows the profile kept and, past them, the
/// engine; then drops the rows. A parent is a container with a declared identity, the one the name
/// rule takes as declared (an enforced primary key, a unique group, a replacing ClickHouse engine's
/// sorting key); a plain ClickHouse sort key enforces nothing and is no parent.
fn verify_source(
    containers: &[ContainerInfo],
    profiles: &mut Profiles,
    a: &ProfileArgs,
    same: fn(&str, &str) -> bool,
    probe: &mut dyn aikoql_ingestion::KeyProbe,
) {
    let kept = std::mem::take(&mut profiles.kept);
    let mut full = ConnectorMetadata {
        containers: containers.to_vec(),
        ..Default::default()
    };
    attach_profiles(&mut full, profiles.containers.clone());
    // a loader's row number is unique in every table it writes: never a key, never a link
    let (meta, _) = aikoql_ingestion::business_schema(&a.source, a.kind, &full, &a.admit_reserved);
    let keys: BTreeMap<String, Vec<String>> = meta
        .containers
        .iter()
        .map(|c| (c.name.clone(), aikoql_ingestion::declared_identity(c)))
        .filter(|(_, k)| !k.is_empty())
        .collect();
    let (mut candidates, candidates_cut) =
        aikoql_ingestion::link_candidates(&meta, &keys, aikoql_ingestion::MAX_CANDIDATES);
    if candidates_cut > 0 {
        // A truncated candidate set cannot establish a unique parent for a weak name.
        candidates.retain(|c| !c.requires_exact_evidence());
    }
    let excluded = |t: &str, f: &str| is_excluded(&a.exclude, same, t, f);
    let input = aikoql_ingestion::VerifyInput {
        source: &a.source,
        meta: &meta,
        keys: &keys,
        kept: &kept,
        max_chars: PROFILE_CHARS,
        excluded: &excluded,
        observed_at: a.observed_at,
        deadline: a.verify_by,
        max_probes: MAX_PROBES,
        ms: PROBE_MS,
    };
    let mut verified = aikoql_ingestion::verify_links_with_coverage(
        &input,
        &candidates,
        probe,
        candidates_cut == 0,
    );
    let recovery = if candidates_cut == 0 {
        aikoql_ingestion::recover_complete_candidates(
            &input,
            &candidates,
            &verified,
            aikoql_ingestion::MAX_CANDIDATES.saturating_sub(candidates.len()),
        )
    } else {
        aikoql_ingestion::RecoveryPlan {
            candidates: Vec::new(),
            limited: true,
        }
    };
    let mut recovery_limited = recovery.limited;
    if !recovery.candidates.is_empty() {
        let recovery_input = aikoql_ingestion::VerifyInput {
            max_probes: 0,
            ..input
        };
        let extra = aikoql_ingestion::verify_links_with_coverage(
            &recovery_input,
            &recovery.candidates,
            probe,
            true,
        );
        if extra.links.len() < recovery.candidates.len()
            && std::time::Instant::now() >= recovery_input.deadline
        {
            recovery_limited = true;
        }
        verified.links.extend(extra.links);
        verified.junctions.extend(extra.junctions);
        verified.junctions.sort();
        verified.junctions.dedup();
        candidates.extend(recovery.candidates);
    }
    if candidates_cut == 0 {
        type RecoveryFn = fn(
            &aikoql_ingestion::VerifyInput<'_>,
            &[aikoql_ingestion::LinkCandidate],
            &aikoql_ingestion::Verified,
            &mut dyn aikoql_ingestion::KeyProbe,
            usize,
            usize,
        ) -> aikoql_ingestion::SampledRecovery;
        let recoveries: [RecoveryFn; 2] = [
            aikoql_ingestion::recover_sampled_alternates,
            aikoql_ingestion::recover_role_companions,
        ];
        for recover in recoveries {
            let remaining = MAX_PROBES.saturating_sub(verified.probes);
            let plan = recover(
                &input,
                &candidates,
                &verified,
                probe,
                remaining / 2,
                aikoql_ingestion::MAX_CANDIDATES.saturating_sub(candidates.len()),
            );
            recovery_limited |= plan.limited;
            verified.probes += plan.probes;
            if plan.candidates.is_empty() {
                continue;
            }
            let recovery_input = aikoql_ingestion::VerifyInput {
                max_probes: MAX_PROBES.saturating_sub(verified.probes),
                ..input
            };
            let extra = aikoql_ingestion::verify_links_with_coverage(
                &recovery_input,
                &plan.candidates,
                probe,
                true,
            );
            verified.probes += extra.probes;
            verified.probes_cut += extra.probes_cut;
            verified.links.extend(extra.links);
            verified.junctions.extend(extra.junctions);
            verified.junctions.sort();
            verified.junctions.dedup();
            candidates.extend(plan.candidates);
        }
    }
    let kept_cut = profiles
        .containers
        .iter()
        .filter(|(n, p)| p.profile.rows_read > 0 && !kept.contains_key(*n))
        .count();
    // a column that is only part of a composite key is not the name rule's whole link: it stands
    let resolved_pairs: std::collections::BTreeSet<(&str, &str)> = verified
        .links
        .iter()
        .chain(&verified.rejected)
        .map(|l| (l.from.as_str(), l.to.as_str()))
        .collect();
    let considered: std::collections::BTreeSet<(String, String)> = candidates
        .iter()
        .filter(|c| c.child_cols.len() == 1)
        .filter_map(|c| {
            let from = format!("{}.{}.{}", a.source, c.child, c.child_cols[0]);
            let parent = format!("{}.{}", a.source, c.parent);
            if c.requires_exact_evidence() {
                let to = format!("{parent}.{}", c.parent_cols[0]);
                if !resolved_pairs.contains(&(from.as_str(), to.as_str())) {
                    return None;
                }
            }
            Some((from, parent))
        })
        .collect();
    profiles.links = Some(LinkRecord {
        verified,
        candidates_cut,
        recovery_limited,
        kept_cut,
        considered: considered.into_iter().collect(),
    });
}

/// What SQL profiling measures; a statistic it could not measure carries its reason.
const SQL_STATS: [&str; 10] = [
    "presence_ratio",
    "null_ratio",
    "distinct",
    "uniqueness",
    "min",
    "max",
    "quantiles",
    "top_k",
    "patterns",
    "outliers",
];
/// Values are cut to this many characters in the query. Numbers come back as text and stay whole;
/// distinct and uniqueness are measured on the cut values.
const PROFILE_CHARS: usize = 64;

/// The rows one container's sample read.
struct Read {
    rows: Vec<Vec<Option<String>>>,
    bytes: u64,
    stopped: Option<&'static str>,
    /// What a schemaless source saw of each field (types, presence, nulls, samples): it replaces the
    /// counts from `rows`, where a missing field and a null both read as `None`.
    observed: BTreeMap<String, FieldProfile>,
    /// The columns of `rows` when the read decided them itself (a schemaless source profiles the fields
    /// of the documents it read, not of a random schema sample); otherwise the columns asked for.
    columns: Option<Vec<String>>,
}

/// Most fields per container, in the schema of a schemaless source and in any profile: past it a schema
/// keeps the first fields by name and says it was cut, and a profile leaves the rest unprofiled for
/// budget, so thousands of tiny fields cannot turn a bounded read into a record many times its size.
const MAX_FIELDS: usize = 1_000;

/// A sampler's whole error when the source refused the read for lack of privilege; each connector that can
/// tell a refusal apart returns exactly this.
const NOT_PERMITTED: &str = "not permitted";

/// One bounded sample per container, through the connector's `sample(container, columns, order, ms)`,
/// ordered by the container's key from `keys` when it has one; `same` is the dialect's rule for two names
/// being the same. A container the sample could not read keeps
/// its schema and says why.
fn profile_containers(
    containers: &[ContainerInfo],
    keys: &BTreeMap<String, Vec<String>>,
    a: &ProfileArgs,
    same: fn(&str, &str) -> bool,
    mut sample: impl FnMut(&ContainerInfo, &[&str], &[&str], u64) -> Result<Read, String>,
) -> Profiles {
    use aikoql_ingestion::Unknown;
    let named = |map: &BTreeMap<String, Vec<String>>, t: &str, f: &str| {
        map.iter()
            .any(|(mt, cols)| same(mt, t) && cols.iter().any(|c| same(c, f)))
    };
    let mut out = Profiles::default();
    let mut kept_bytes = 0u64;
    for (t, cols) in &a.exclude {
        for col in cols {
            let found = containers
                .iter()
                .any(|c| same(&c.name, t) && c.fields.iter().any(|f| same(&f.name, col)));
            if !found {
                out.unmatched_exclude.push((t.clone(), col.clone()));
            }
        }
    }
    for (at, c) in containers.iter().enumerate() {
        let excluded = |f: &str| is_excluded(&a.exclude, same, &c.name, f);
        let mut profile = ContainerProfile {
            method: "none".into(),
            budget: a.budget.clone(),
            capabilities: SQL_STATS.iter().map(|s| s.to_string()).collect(),
            ..Default::default()
        };
        let mut fields = BTreeMap::new();
        let mut read = Vec::new();
        let mut wide = false;
        for f in &c.fields {
            if excluded(&f.name) {
                profile.unprofiled.insert(f.name.clone(), Unknown::Excluded);
                // never read: its name alone may still say what personal data it holds
                let by_name = aikoql_ingestion::detect_pii(&f.name, None);
                if !by_name.is_empty() {
                    profile.pii.insert(f.name.clone(), by_name);
                }
            } else if read.len() == MAX_FIELDS {
                profile.unprofiled.insert(f.name.clone(), Unknown::Budget);
                wide = true;
            } else {
                read.push(f.name.as_str());
            }
        }
        let left = a
            .deadline
            .saturating_duration_since(std::time::Instant::now());
        let not_read = |profile: &mut ContainerProfile, why: Unknown| {
            if why == Unknown::Budget {
                profile.exhausted = Some("time".into());
            }
            for f in &read {
                profile.unprofiled.insert(f.to_string(), why);
            }
        };
        if read.is_empty() {
            // nothing left to read: no query at all
        } else if left.is_zero() {
            not_read(&mut profile, Unknown::Budget);
        } else {
            // the connector's key in key order: column order would defeat the index
            let keys: Vec<&str> = keys
                .get(&c.name)
                .map(|k| k.iter().map(String::as_str).collect())
                .unwrap_or_default();
            // ordering by an excluded key would name it in the query
            let keyed = !keys.is_empty() && !keys.iter().any(|k| excluded(k));
            let (order, method) = if keyed {
                (&keys[..], "key_order")
            } else {
                (&[][..], "first_rows")
            };
            // an even share of what is left, so one slow table cannot spend the time of those after it;
            // a floor keeps a late container's share usable
            let share = (left / u32::try_from(containers.len() - at).unwrap_or(u32::MAX))
                .max(left.min(std::time::Duration::from_millis(250)));
            let ms = u64::try_from(share.as_millis()).unwrap_or(u64::MAX);
            match sample(c, &read, order, ms) {
                Ok(s) if s.stopped == Some("time") && s.rows.is_empty() => {
                    not_read(&mut profile, Unknown::Budget)
                }
                Ok(s) => {
                    profile.method = method.into();
                    profile.rows_read = s.rows.len() as u64;
                    profile.bytes_read = Some(s.bytes);
                    profile.exhausted = s
                        .stopped
                        .map(String::from)
                        .or_else(|| (profile.rows_read == a.budget.rows).then(|| "rows".into()));
                    let names: Vec<String> = s
                        .columns
                        .clone()
                        .unwrap_or_else(|| read.iter().map(|n| n.to_string()).collect());
                    for (i, name) in names.iter().enumerate() {
                        if excluded(name) {
                            continue;
                        }
                        if fields.len() == MAX_FIELDS {
                            profile.unprofiled.insert(name.clone(), Unknown::Budget);
                            wide = true;
                            continue;
                        }
                        let values: Vec<Option<String>> =
                            s.rows.iter().map(|r| r[i].clone()).collect();
                        let mut fp = aikoql_ingestion::profile_values(
                            &values,
                            named(&a.reveal, &c.name, name),
                        );
                        fp.method = Some(method.into());
                        // the sampler cut values to PROFILE_CHARS: a value at the cut may be a
                        // truncated longer one, so its code list would merge distinct codes — the
                        // profile skips it with the reason rather than store a maybe-cut list.
                        // Revealed only: an unrevealed column keeps its privacy reason, and the
                        // length of its values is no caller's business.
                        if named(&a.reveal, &c.name, name)
                            && values
                                .iter()
                                .flatten()
                                .any(|v| v.chars().count() >= PROFILE_CHARS)
                        {
                            fp.code_list = None;
                            fp.unknown
                                .insert("code_list".into(), aikoql_ingestion::Unknown::TooLarge);
                        }
                        let info = c.fields.iter().find(|f| same(&f.name, name));
                        fp.semantic_types = Some(aikoql_ingestion::semantic_types_of(
                            name,
                            info.map(|f| f.data_type.as_str()).filter(|d| !d.is_empty()),
                            info.is_some_and(|f| f.is_primary_key),
                            &values,
                        ));
                        fp.pii = Some(aikoql_ingestion::pii_of(name, &values));
                        if let Some(o) = s.observed.get(name) {
                            fp.types = o.types.clone();
                            fp.presence_ratio = o.presence_ratio;
                            fp.null_ratio = o.null_ratio;
                            fp.samples = o.samples;
                        }
                        fields.insert(name.clone(), fp);
                    }
                    // a schemaless read cut short (rows, bytes or time) never saw some fields: unknown, not absent
                    if profile.exhausted.is_some() {
                        for f in &read {
                            if !fields.contains_key(*f) {
                                profile
                                    .unprofiled
                                    .entry(f.to_string())
                                    .or_insert(Unknown::Budget);
                            }
                        }
                    }
                    // the rows stay in memory, without an excluded column, until links are checked
                    // a one-character value still costs a cell, and each row a vector
                    let cells = s.rows.iter().map(Vec::len).sum::<usize>();
                    let cost = s.bytes.saturating_add(
                        (cells * std::mem::size_of::<Option<String>>()
                            + s.rows.len() * std::mem::size_of::<Vec<Option<String>>>())
                            as u64,
                    );
                    if kept_bytes.saturating_add(cost) <= MAX_KEPT_BYTES {
                        kept_bytes += cost;
                        let at: Vec<usize> =
                            (0..names.len()).filter(|&i| !excluded(&names[i])).collect();
                        let rows = s
                            .rows
                            .into_iter()
                            .map(|r| at.iter().map(|&i| r.get(i).cloned().flatten()).collect())
                            .collect();
                        let complete = s.stopped.is_none() && profile.rows_read < a.budget.rows;
                        out.kept.insert(
                            c.name.clone(),
                            aikoql_ingestion::KeptRows {
                                columns: at.iter().map(|&i| names[i].clone()).collect(),
                                rows,
                                complete,
                            },
                        );
                    }
                }
                // before the time arm: a refusal that arrives late is still a refusal
                Err(e) if e == NOT_PERMITTED => not_read(&mut profile, Unknown::NotPermitted),
                Err(_) if std::time::Instant::now() >= a.deadline => {
                    not_read(&mut profile, Unknown::Budget)
                }
                Err(_) => not_read(&mut profile, Unknown::Unsupported),
            }
        }
        if wide && profile.exhausted.is_none() {
            profile.exhausted = Some("fields".into());
        }
        out.containers
            .insert(c.name.clone(), Profiled { profile, fields });
    }
    out
}

fn postgres_meta(
    conn: &str,
    ms: u64,
    max: usize,
    profile: Option<&ProfileArgs>,
) -> Result<(Parts, Profiles), String> {
    let mut c = aikoql_postgres::PostgresConnector::connect_with_timeout(conn, Some(ms))?;
    c.read_only_session()?;
    if !c.is_read_only()? {
        return Err("could not make the session read-only".into());
    }
    let tables: BTreeMap<String, (String, String)> = c
        .list_qualified_tables()?
        .into_iter()
        .map(|(schema, table)| (pg_container(&schema, &table), (schema, table)))
        .collect();
    let (names, truncated) = cap(tables.keys().cloned().collect(), max);
    let included: HashSet<String> = names.iter().cloned().collect();
    let mut containers = Vec::with_capacity(names.len());
    let mut keys = BTreeMap::new();
    for n in &names {
        let (schema, table) = &tables[n];
        let t = c.introspect_in(schema, table, false)?;
        keys.insert(n.clone(), t.primary_keys.clone());
        containers.push(map_postgres(&t));
    }
    let references = map_pg_fks(&c.introspect_foreign_keys()?, &included);
    let mut profiles = profile
        .map(|a| {
            // quoted Postgres names keep their case
            profile_containers(
                &containers,
                &keys,
                a,
                |x, y| x == y,
                |t, cols, order, ms| {
                    c.sample_rows(
                        t.schema.as_deref(),
                        pg_table(t),
                        cols,
                        order,
                        a.budget.rows,
                        PROFILE_CHARS,
                        a.budget.bytes,
                        ms,
                    )
                    .map(|s| Read {
                        rows: s.rows,
                        bytes: s.bytes,
                        stopped: s.stopped,
                        observed: BTreeMap::new(),
                        columns: None,
                    })
                },
            )
        })
        .unwrap_or_default();
    if let Some(a) = profile {
        let schemas = containers
            .iter()
            .map(|t| (t.name.clone(), (t.schema.clone(), pg_table(t).to_string())))
            .collect();
        let mut probe = PostgresProbe { c: &mut c, schemas };
        verify_source(&containers, &mut profiles, a, |x, y| x == y, &mut probe);
    }
    Ok(((containers, references, truncated, None), profiles))
}

#[allow(clippy::too_many_arguments)]
fn mongo_meta(
    uri: &str,
    database: &str,
    ms: u64,
    max: usize,
    sample: u32,
    mode: Mode,
    own: std::time::Duration,
    profile: Option<&ProfileArgs>,
) -> Result<(Parts, Profiles), String> {
    let started = std::time::Instant::now();
    let c = aikoql_mongodb::MongoConnector::connect_with_timeout(uri, database, Some(ms))?
        .with_deadline(own.saturating_sub(started.elapsed()));
    let names: Vec<String> = c
        .list_collections()?
        .into_iter()
        .filter(|n| !n.starts_with("system."))
        .collect();
    let (names, mut truncated) = cap(names, max);
    let mut containers = Vec::with_capacity(names.len());
    for n in &names {
        let (stats, cut) = c.introspect_collection_sampled(n, sample, MAX_FIELDS)?;
        let mut container = map_mongo(n, &stats, mode);
        container.fields_truncated = cut;
        truncated |= cut;
        containers.push(container);
    }
    let keys: BTreeMap<String, Vec<String>> = names
        .iter()
        .map(|n| (n.clone(), vec!["_id".to_string()]))
        .collect();
    let mut profiles = profile
        .map(|a| {
            // Mongo names are case-sensitive
            profile_containers(
                &containers,
                &keys,
                a,
                |x, y| x == y,
                |t, _cols, order, ms| {
                    let hidden: Vec<&str> = a
                        .exclude
                        .iter()
                        .filter(|(k, _)| **k == t.name)
                        .flat_map(|(_, v)| v.iter().map(String::as_str))
                        .collect();
                    let s = c.sample_docs(
                        &t.name,
                        &hidden,
                        !order.is_empty(),
                        a.budget.rows,
                        a.budget.bytes,
                        ms,
                    )?;
                    // one past the budget, so the loop still sees the documents were wider than it
                    let (stats, _) = aikoql_mongodb::profile_from_docs(&s.docs, MAX_FIELDS + 1);
                    // the fields of these documents, so the same documents always give the same profile
                    let names: Vec<String> = stats.iter().map(|f| f.name.clone()).collect();
                    let observed = stats
                        .into_iter()
                        .map(|f| {
                            let p = FieldProfile {
                                types: f.types.clone(),
                                presence_ratio: Some(f.presence_ratio()),
                                null_ratio: Some(f.null_ratio()),
                                samples: f.samples,
                                ..Default::default()
                            };
                            (f.name, p)
                        })
                        .collect();
                    let rows = s
                        .docs
                        .iter()
                        .map(|d| {
                            names
                                .iter()
                                .map(|p| aikoql_mongodb::value_text(d, p, PROFILE_CHARS))
                                .collect()
                        })
                        .collect();
                    Ok(Read {
                        rows,
                        bytes: s.bytes,
                        stopped: s.stopped,
                        observed,
                        columns: Some(names),
                    })
                },
            )
        })
        .unwrap_or_default();
    if let Some(a) = profile {
        let types = profiles
            .containers
            .iter()
            .map(|(n, p)| {
                let fields = p
                    .fields
                    .iter()
                    .map(|(f, fp)| (f.clone(), fp.types.clone()))
                    .collect();
                (n.clone(), fields)
            })
            .collect();
        let mut probe = MongoProbe { c: &c, types };
        verify_source(&containers, &mut profiles, a, |x, y| x == y, &mut probe);
    }
    Ok(((containers, Vec::new(), truncated, None), profiles))
}

/// A Neo4j connector from `http(s)://user:password@host[:port]`, every request
/// bounded by `ms`. The error never contains the password.
pub(super) fn neo4j_connector(conn: &str, ms: u64) -> Result<aikoql_neo4j::Neo4jConnector, String> {
    let (_, rest) = conn.split_once("://").ok_or("invalid Neo4j URL")?;
    let scheme = &conn[..conn.len() - rest.len()];
    let (userinfo, host) = rest
        .rsplit_once('@')
        .ok_or("Neo4j URL needs user:password@host")?;
    let (user, pass) = userinfo.split_once(':').unwrap_or((userinfo, ""));
    aikoql_neo4j::Neo4jConnector::connect_with_timeout(
        &format!("{scheme}{host}"),
        &percent_decode(user),
        &percent_decode(pass),
        Some(ms),
    )
}

fn neo4j_meta(
    conn: &str,
    ms: u64,
    max: usize,
    sample: u32,
    mode: Mode,
    profile: Option<&ProfileArgs>,
) -> Result<(Parts, Profiles), String> {
    let c = neo4j_connector(conn, ms)?;
    let (labels, truncated) = cap(c.list_labels()?, max);
    let included: HashSet<String> = labels.iter().cloned().collect();
    let mut containers: Vec<ContainerInfo> = labels
        .iter()
        .zip(c.introspect_label_schemas(&labels, sample)?)
        .map(|(l, props)| map_neo4j(l, &props, mode))
        .collect();
    // best effort: SHOW needs Neo4j 4.3+ and the privilege to run it, and a
    // source that worked before must not start failing for lacking either
    let (indexes, constraints) = (c.introspect_indexes(), c.introspect_constraints());
    let unknown = neo4j_catalog_unknown(&indexes, &constraints);
    let (indexes, constraints) = (indexes.unwrap_or_default(), constraints.unwrap_or_default());
    for container in &mut containers {
        apply_neo4j_schema(container, &indexes, &constraints);
        container.indexes_unknown.clone_from(&unknown);
    }
    let references = c
        .introspect_rel_patterns(1_000)?
        .into_iter()
        .filter(|(_, from, to)| included.contains(from) && included.contains(to))
        .map(|(rel, from, to)| ReferenceInfo {
            from_container: from,
            from_fields: Vec::new(),
            to_container: to,
            to_fields: Vec::new(),
            name: Some(rel),
        })
        .collect();
    let mut profiles = profile
        .map(|a| {
            // Neo4j names are case-sensitive; a label has no key, so samples are first nodes
            let keys = BTreeMap::new();
            profile_containers(
                &containers,
                &keys,
                a,
                |x, y| x == y,
                |t, cols, _, ms| {
                    let s = c.sample_nodes(
                        &t.name,
                        cols,
                        a.budget.rows,
                        PROFILE_CHARS,
                        a.budget.bytes,
                        ms,
                    )?;
                    // a missing property is the only "null" Neo4j has: presence is measured, nulls are none
                    let n = s.rows.len() as u64;
                    let observed = cols
                        .iter()
                        .enumerate()
                        .map(|(i, name)| {
                            let present = s.rows.iter().filter(|r| r[i].is_some()).count() as u64;
                            let types = t
                                .fields
                                .iter()
                                .find(|f| f.name == *name)
                                .and_then(|f| f.profile.as_ref())
                                .map(|p| p.types.clone())
                                .unwrap_or_default();
                            let p = FieldProfile {
                                types,
                                presence_ratio: if n == 0 {
                                    None
                                } else {
                                    Some(present as f64 / n as f64)
                                },
                                null_ratio: (n > 0).then_some(0.0),
                                samples: n,
                                ..Default::default()
                            };
                            (name.to_string(), p)
                        })
                        .collect();
                    Ok(Read {
                        rows: s.rows,
                        bytes: s.bytes,
                        stopped: s.stopped,
                        observed,
                        columns: None,
                    })
                },
            )
        })
        .unwrap_or_default();
    if let Some(a) = profile {
        // Neo4j cannot be asked: only a label read in full verifies a link
        verify_source(&containers, &mut profiles, a, |x, y| x == y, &mut NoProbe);
    }
    Ok(((containers, references, truncated, None), profiles))
}

fn clickhouse_meta(
    url: &str,
    database: &str,
    ms: u64,
    max: usize,
    profile: Option<&ProfileArgs>,
) -> Result<(Parts, Profiles), String> {
    let c = aikoql_clickhouse::ClickHouseConnector::connect_with_timeout(url, database, Some(ms))?;
    let mut tables = c.introspect_all(max)?;
    let truncated = tables.len() > max;
    tables.truncate(max);
    let version = Some(c.version().to_string()).filter(|v| !v.is_empty());
    let containers: Vec<ContainerInfo> = tables.iter().map(map_clickhouse).collect();
    // the primary key may hold expressions (toDate(ts)): its plain-column prefix still reads in order
    let keys: BTreeMap<String, Vec<String>> = tables
        .iter()
        .map(|t| {
            let cols: Vec<String> = t
                .primary_key
                .iter()
                .take_while(|k| t.columns.iter().any(|c| &c.name == *k))
                .cloned()
                .collect();
            (t.name.clone(), cols)
        })
        .collect();
    let mut profiles = profile
        .map(|a| {
            // ClickHouse names are case-sensitive
            profile_containers(
                &containers,
                &keys,
                a,
                |x, y| x == y,
                |t, cols, order, ms| {
                    c.sample_rows(
                        &t.name,
                        cols,
                        order,
                        a.budget.rows,
                        PROFILE_CHARS,
                        a.budget.bytes,
                        ms,
                    )
                    .map(|s| Read {
                        rows: s.rows,
                        bytes: s.bytes,
                        stopped: s.stopped,
                        observed: BTreeMap::new(),
                        columns: None,
                    })
                },
            )
        })
        .unwrap_or_default();
    if let Some(a) = profile {
        verify_source(
            &containers,
            &mut profiles,
            a,
            |x, y| x == y,
            &mut ClickHouseProbe(&c),
        );
    }
    Ok((
        (containers, clickhouse_lineage(&tables), truncated, version),
        profiles,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    fn src(name: &str, kind: SourceKind) -> SourceConfig {
        SourceConfig {
            name: name.into(),
            kind,
            url_env: "PATH".into(),
            url_file: None,
            registered: false,
            database: None,
            tenant: None,
            sample_limit: 100,
            max_containers: 500,
            timeout_secs: 3,
            import_max_rows: 100_000,
            profile_max_bytes: 1 << 20,
            exclude: Default::default(),
            reveal: Default::default(),
            admit_reserved: Default::default(),
        }
    }

    /// customers: 5000 rows (tier NULL unless id % 3 == 0, a column spelled `SSN`); notes: 2 rows, no key.
    fn profile_db(tag: &str) -> PathBuf {
        let p = tmp_db(tag);
        make(
            &p,
            "CREATE TABLE customers (id INTEGER PRIMARY KEY, email TEXT, SSN TEXT, tier TEXT);
             CREATE TABLE notes (body TEXT);
             WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 5000)
             INSERT INTO customers SELECT i, 'user' || i || '@x.test', 'ssn-' || i,
                 CASE i % 3 WHEN 0 THEN 'gold' ELSE NULL END FROM n;
             INSERT INTO notes VALUES ('a'), ('b');",
        );
        p
    }

    /// customers: 1,000 keys; orders: 300 rows pointing at keys 400-699 (past the 100 keys a
    /// profile reads); returns: 5 rows pointing at keys that do not exist; notes: no key.
    fn links_db(tag: &str) -> PathBuf {
        let p = tmp_db(tag);
        make(
            &p,
            "CREATE TABLE customers (customer_id INTEGER PRIMARY KEY, name TEXT);
             CREATE TABLE orders (order_id INTEGER PRIMARY KEY, customer_id INTEGER, note TEXT);
             CREATE TABLE returns (return_id INTEGER PRIMARY KEY, order_id INTEGER);
             CREATE TABLE notes (body TEXT);
             WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 1000)
             INSERT INTO customers SELECT i, 'c' || i FROM n;
             WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 300)
             INSERT INTO orders SELECT i, 399 + i, 'zz_canary_' || i FROM n;
             WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 5)
             INSERT INTO returns SELECT i, 900000 + i FROM n;
             INSERT INTO notes VALUES ('a');",
        );
        p
    }

    fn statuses(pr: &Profiles) -> Vec<(String, String, &'static str, Option<String>)> {
        let r = pr.links.as_ref().expect("a profile run verifies its links");
        r.verified
            .links
            .iter()
            .chain(&r.verified.rejected)
            .map(|l| {
                let d = l.detail.as_ref().unwrap();
                (
                    l.from.clone(),
                    l.to.clone(),
                    d.status.as_str(),
                    d.reason.clone(),
                )
            })
            .collect()
    }

    #[test]
    fn a_profile_run_verifies_its_sources_links_by_the_engine() {
        let p = links_db("verify");
        let (_, pr) = profile_with(&src("shop", SourceKind::Sqlite), p.to_str().unwrap()).unwrap();
        let got = statuses(&pr);
        // the customer keys the orders point at lie past the 100 the profile read: the engine finds them
        assert!(
            got.contains(&(
                "shop.orders.customer_id".into(),
                "shop.customers.customer_id".into(),
                "verified",
                None
            )),
            "{got:?}"
        );
        // returns point at no order at all: the engine says so, and only the engine may
        assert!(
            got.contains(&(
                "shop.returns.order_id".into(),
                "shop.orders.order_id".into(),
                "rejected",
                Some("dangling".into())
            )),
            "{got:?}"
        );
        assert!(pr.kept.is_empty(), "the read rows are dropped once checked");
        let text = format!("{:?}", pr.links);
        assert!(!text.contains("zz_canary"), "{text}");
    }

    #[test]
    fn a_verdict_speaks_for_the_rows_read_and_says_how_many() {
        // orders 1-100 point at real customers, 101-300 at none: a key-order read sees only the first 100.
        // The same rows go in forwards and backwards: key order reads the same rows either way
        let build = |tag: &str, order: &str| {
            let p = tmp_db(tag);
            make(
                &p,
                &format!(
                    "CREATE TABLE customers (customer_id INTEGER PRIMARY KEY, name TEXT);
                     CREATE TABLE orders (order_id INTEGER PRIMARY KEY, customer_id INTEGER);
                     WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 50)
                     INSERT INTO customers SELECT i, 'c' || i FROM n;
                     WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 300)
                     INSERT INTO orders SELECT i, CASE WHEN i <= 100 THEN 1 + i % 50 ELSE 900000 + i END
                     FROM n ORDER BY i {order};"
                ),
            );
            p
        };
        let s = src("shop", SourceKind::Sqlite);
        let run = |p: &PathBuf| {
            let (_, pr) = profile_with(&s, p.to_str().unwrap()).unwrap();
            let r = pr.links.as_ref().unwrap();
            let d = r
                .verified
                .links
                .iter()
                .find(|l| l.from == "shop.orders.customer_id")
                .and_then(|l| l.detail.clone())
                .expect("the link was checked");
            let o = &pr.containers["orders"].profile;
            (
                (o.method.clone(), o.rows_read, o.exhausted.clone()),
                (d.status.as_str(), d.method, d.checked, d.found),
            )
        };
        let forwards = run(&build("skew-fwd", "ASC"));
        assert_eq!(
            forwards,
            (
                ("key_order".into(), 100, Some("rows".into())),
                ("verified", "in_memory".into(), 50, Some(50))
            ),
            "the 200 dangling orders past the sample are not seen: the verdict says it checked 50 values"
        );
        assert_eq!(run(&build("skew-back", "DESC")), forwards);
    }

    #[test]
    fn verification_never_changes_profiles() {
        let p = links_db("unchanged");
        let s = src("shop", SourceKind::Sqlite);
        let (meta, on) = profile_with(&s, p.to_str().unwrap()).unwrap();
        // verification out of time before it starts: every probe-needing link is unknown
        let (meta_late, late) =
            profile_verify_by(&s, p.to_str().unwrap(), std::time::Instant::now()).unwrap();
        assert_eq!(
            serde_json::to_string(&meta).unwrap(),
            serde_json::to_string(&meta_late).unwrap()
        );
        assert_eq!(on.containers, late.containers);
        assert_eq!(on.unmatched_exclude, late.unmatched_exclude);
        let got = statuses(&late);
        assert!(
            got.contains(&(
                "shop.orders.customer_id".into(),
                "shop.customers.customer_id".into(),
                "unverified",
                Some("budget".into())
            )),
            "{got:?}"
        );
    }

    #[test]
    fn an_excluded_key_is_never_probed_and_schema_mode_verifies_nothing() {
        let p = links_db("excluded");
        let mut s = src("shop", SourceKind::Sqlite);
        s.exclude
            .insert("customers".into(), vec!["customer_id".into()]);
        let (_, pr) = profile_with(&s, p.to_str().unwrap()).unwrap();
        let got = statuses(&pr);
        assert!(
            got.contains(&(
                "shop.orders.customer_id".into(),
                "shop.customers.customer_id".into(),
                "unverified",
                Some("excluded".into())
            )),
            "{got:?}"
        );
        assert!(!pr.kept.values().any(|k| k
            .columns
            .iter()
            .any(|c| c == "customer_id" && k.rows.is_empty())));
        let (_, none) = run(&s, p.to_str().unwrap(), Mode::Schema, None).unwrap();
        assert!(none.links.is_none());
    }

    #[test]
    fn profile_leaves_the_schema_and_its_fingerprint_alone() {
        let p = profile_db("fp");
        let s = src("crm", SourceKind::Sqlite);
        let (meta, _) = profile_with(&s, p.to_str().unwrap()).unwrap();
        for mode in [Mode::Schema, Mode::Sample] {
            let m = introspect_with(&s, p.to_str().unwrap(), mode).unwrap();
            assert_eq!(
                serde_json::to_string(&meta).unwrap(),
                serde_json::to_string(&m).unwrap()
            );
            assert_eq!(meta.fingerprint(), m.fingerprint());
        }
    }

    #[test]
    fn profile_stays_within_budget() {
        let p = profile_db("budget");
        let (_, pr) = profile_with(&src("crm", SourceKind::Sqlite), p.to_str().unwrap()).unwrap();
        let c = &pr.containers["customers"];
        assert_eq!(
            (c.profile.method.as_str(), c.profile.rows_read),
            ("key_order", 100)
        );
        assert_eq!(c.profile.exhausted.as_deref(), Some("rows"));
        assert_eq!(
            c.profile.budget,
            aikoql_ingestion::ProfileBudget {
                rows: 100,
                bytes: 1 << 20,
                ms: 2_250
            }
        );
        assert!(c.profile.bytes_read.is_some_and(|b| b > 0));
        let email = &c.fields["email"];
        assert_eq!(
            (email.samples, email.distinct, email.method.as_deref()),
            (100, Some(100), Some("key_order"))
        );
        // ids 1..=100 in key order: 33 multiples of 3 are gold, the rest NULL
        assert_eq!(c.fields["tier"].null_ratio, Some(67.0 / 100.0));
        let notes = &pr.containers["notes"].profile;
        assert_eq!(
            (
                notes.method.as_str(),
                notes.rows_read,
                notes.exhausted.as_deref()
            ),
            ("first_rows", 2, None)
        );
    }

    #[test]
    fn a_row_budget_of_n_reads_n_and_says_so_only_when_it_may_have_stopped_early() {
        let p = tmp_db("rowedge");
        make(
            &p,
            "CREATE TABLE under (id INTEGER PRIMARY KEY, v TEXT);
             CREATE TABLE exact (id INTEGER PRIMARY KEY, v TEXT);
             CREATE TABLE over (id INTEGER PRIMARY KEY, v TEXT);
             WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 101)
             INSERT INTO over SELECT i, 'x' FROM n;
             INSERT INTO exact SELECT * FROM over WHERE id <= 100;
             INSERT INTO under SELECT * FROM over WHERE id <= 99;",
        );
        let (_, pr) = profile_with(&src("crm", SourceKind::Sqlite), p.to_str().unwrap()).unwrap();
        let got = |t: &str| {
            let p = &pr.containers[t].profile;
            (p.rows_read, p.exhausted.clone())
        };
        // the budget is 100 rows: a read of 100 cannot tell "exactly 100" from "more", so it says rows
        assert_eq!(got("under"), (99, None));
        assert_eq!(got("exact"), (100, Some("rows".into())));
        assert_eq!(got("over"), (100, Some("rows".into())));
    }

    #[test]
    fn a_composite_key_is_read_in_key_order_not_column_order() {
        let p = tmp_db("keyorder");
        // the key is (a, b) though b is declared first; a rises as b falls, so the two orders differ
        make(
            &p,
            "CREATE TABLE t (b INTEGER, a INTEGER, note TEXT, PRIMARY KEY (a, b));
             WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 20000)
             INSERT INTO t SELECT 20001 - i, i, 'x' FROM n;",
        );
        let mut s = src("crm", SourceKind::Sqlite);
        s.reveal = BTreeMap::from([("t".into(), vec!["a".into()])]);
        let (_, pr) = profile_with(&s, p.to_str().unwrap()).unwrap();
        let t = &pr.containers["t"];
        assert_eq!(
            (t.profile.method.as_str(), t.profile.rows_read),
            ("key_order", 100)
        );
        // key order (a, b) reads a = 1..=100; column order (b, a) would read a = 19901..=20000
        assert_eq!(t.fields["a"].max.as_deref(), Some("100"));
    }

    #[test]
    fn each_container_gets_a_fair_share_of_the_time_left() {
        let containers: Vec<ContainerInfo> = (0..4)
            .map(|i| ContainerInfo {
                name: format!("t{i}"),
                fields: vec![FieldInfo {
                    name: "v".into(),
                    ..Default::default()
                }],
                ..Default::default()
            })
            .collect();
        let a = ProfileArgs {
            source: "test".into(),
            verify_by: std::time::Instant::now() + std::time::Duration::from_secs(60),
            observed_at: 0,
            budget: ProfileBudget {
                rows: 10,
                bytes: 1 << 20,
                ms: 4_000,
            },
            deadline: Instant::now() + Duration::from_millis(4_000),
            exclude: BTreeMap::new(),
            reveal: BTreeMap::new(),
            kind: "sqlite",
            admit_reserved: BTreeMap::new(),
        };
        let mut given = Vec::new();
        profile_containers(
            &containers,
            &BTreeMap::new(),
            &a,
            |x, y| x == y,
            |_, _, _, ms| {
                given.push(ms);
                Ok(Read {
                    rows: vec![],
                    bytes: 0,
                    stopped: None,
                    observed: BTreeMap::new(),
                    columns: None,
                })
            },
        );
        // one slow table must not spend the time of the tables after it
        assert!(given[0] <= 1_000 && given[0] >= 900, "{given:?}");
        assert!(given.iter().all(|ms| *ms <= 4_000), "{given:?}");
        // a container late in a long list still gets a usable floor, never more than is left
        let late = ProfileArgs {
            source: "test".into(),
            verify_by: std::time::Instant::now() + std::time::Duration::from_secs(60),
            observed_at: 0,
            deadline: Instant::now() + Duration::from_millis(100),
            ..a
        };
        let mut floor = Vec::new();
        profile_containers(
            &containers,
            &BTreeMap::new(),
            &late,
            |x, y| x == y,
            |_, _, _, ms| {
                floor.push(ms);
                Ok(Read {
                    rows: vec![],
                    bytes: 0,
                    stopped: None,
                    observed: BTreeMap::new(),
                    columns: None,
                })
            },
        );
        assert!(floor[0] > 25 && floor[0] <= 100, "{floor:?}");
    }

    #[test]
    fn a_profile_names_each_read_fields_semantic_type_without_holding_a_value() {
        let field = |n: &str, ty: &str, pk: bool| FieldInfo {
            name: n.into(),
            data_type: ty.into(),
            is_primary_key: pk,
            ..Default::default()
        };
        let c = ContainerInfo {
            name: "people".into(),
            fields: vec![
                field("pk", "INTEGER", true),
                field("contact", "TEXT", false),
                field("standing", "TEXT", false),
                field("ssn", "TEXT", false),
                field("seen", "TIMESTAMP", false),
            ],
            ..Default::default()
        };
        let a = ProfileArgs {
            source: "test".into(),
            verify_by: std::time::Instant::now() + std::time::Duration::from_secs(60),
            observed_at: 0,
            budget: ProfileBudget {
                rows: 100,
                bytes: 1 << 20,
                ms: 4_000,
            },
            deadline: Instant::now() + Duration::from_secs(4),
            exclude: [("people".to_string(), vec!["ssn".to_string()])].into(),
            reveal: BTreeMap::new(),
            kind: "sqlite",
            admit_reserved: BTreeMap::new(),
        };
        let rows: Vec<Vec<Option<String>>> = (1..=30)
            .map(|i| {
                vec![
                    Some(i.to_string()),
                    Some(format!("person{i}@mail.example")),
                    Some(["active", "lapsed", "banned"][i % 3].to_string()),
                    None,
                ]
            })
            .collect();
        let pr = profile_containers(
            &[c],
            &BTreeMap::new(),
            &a,
            |x, y| x == y,
            |_, cols, _, _| {
                assert!(!cols.contains(&"ssn"), "an excluded column is never read");
                Ok(Read {
                    rows: rows.clone(),
                    bytes: 1_000,
                    stopped: None,
                    observed: BTreeMap::new(),
                    columns: None,
                })
            },
        );
        let f = &pr.containers["people"].fields;
        let first = |n: &str| {
            f[n].semantic_types.as_ref().expect("measured")[0]
                .semantic_type
                .clone()
        };
        use aikoql_ingestion::SemanticType as T;
        assert_eq!(first("contact"), T::Email);
        assert_eq!(first("standing"), T::Enumeration);
        assert!(f["pk"]
            .semantic_types
            .as_ref()
            .unwrap()
            .iter()
            .any(|t| t.semantic_type == T::Identifier && t.detector == "key"));
        // no values at all: measured, and the declared type still speaks
        assert_eq!(first("seen"), T::Timestamp);
        // an excluded column is not profiled, so it has no candidates either
        assert!(!f.contains_key("ssn"));
        // a candidate is a type and counts: no value of the column, revealed or not, is in it
        let json = serde_json::to_string(f).unwrap();
        for leak in ["person1@mail.example", "lapsed", "banned"] {
            assert!(!json.contains(leak), "{leak} in {json}");
        }
    }

    /// Benchmark, not a check: profiles each database of a semantic-type sample's split with the product's
    /// defaults and writes the first candidate of every sampled column as label lines the benchmark scores.
    ///   AIKOQL_SEMTYPES_SAMPLE=SAMPLE.json AIKOQL_SEMTYPES_SPLIT=dev AIKOQL_SEMTYPES_OUT=PRED.jsonl
    ///   AIKOQL_SEMTYPES_DBS=spider=DIR,bird_dev=DIR cargo test -p aikoql --bin aikoql semtypes_through_profile -- --ignored
    /// With AIKOQL_SEMTYPES_CHAT_URL, _CHAT_MODEL and optionally _CHAT_KEY_ENV (the name of the variable
    /// holding the key) it also asks that model about the sampled columns left without a type, through
    /// the type model's own request, and writes those labels to AIKOQL_SEMTYPES_OUT_MODEL. Dev only.
    #[test]
    #[ignore]
    fn semtypes_through_profile() {
        let env = |k: &str| std::env::var(k).unwrap_or_else(|_| panic!("{k} is not set"));
        let sample: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(env("AIKOQL_SEMTYPES_SAMPLE")).unwrap())
                .unwrap();
        let dirs: BTreeMap<String, String> = env("AIKOQL_SEMTYPES_DBS")
            .split(',')
            .filter_map(|d| {
                d.split_once('=')
                    .map(|(a, b)| (a.to_string(), b.to_string()))
            })
            .collect();
        let cols = sample[env("AIKOQL_SEMTYPES_SPLIT").as_str()]
            .as_array()
            .unwrap();
        let s = |c: &serde_json::Value, k: &str| c[k].as_str().unwrap().to_string();
        let chat = std::env::var("AIKOQL_SEMTYPES_CHAT_URL").ok();
        if chat.is_some() {
            assert_eq!(
                env("AIKOQL_SEMTYPES_SPLIT"),
                "dev",
                "a model is only ever asked about dev columns"
            );
        }
        let mut dbs: BTreeMap<(String, String), (ConnectorMetadata, Profiles)> = BTreeMap::new();
        let mut labels: Vec<(serde_json::Value, String)> = Vec::new();
        for c in cols {
            let (ds, db) = (s(c, "dataset"), s(c, "db"));
            let (_, pr) = dbs.entry((ds.clone(), db.clone())).or_insert_with(|| {
                let file = Path::new(&dirs[&ds]).join(format!("{db}.sqlite"));
                let mut cfg = src(&db, SourceKind::Sqlite);
                cfg.sample_limit = 100;
                cfg.timeout_secs = 15;
                run(&cfg, file.to_str().unwrap(), Mode::Sample, {
                    let b = profile_ceiling(&cfg);
                    Some(ProfileArgs {
                        source: "test".into(),
                        verify_by: std::time::Instant::now() + std::time::Duration::from_secs(60),
                        observed_at: 0,
                        deadline: Instant::now() + Duration::from_millis(b.ms),
                        budget: b,
                        exclude: BTreeMap::new(),
                        reveal: BTreeMap::new(),
                        kind: "sqlite",
                        admit_reserved: BTreeMap::new(),
                    })
                })
                .unwrap_or_default()
            });
            let label = pr
                .containers
                .get(&s(c, "table"))
                .and_then(|t| t.fields.get(&s(c, "column")))
                .and_then(|f| f.semantic_types.as_ref())
                .and_then(|t| t.first())
                .map_or("none".to_string(), |t| t.semantic_type.as_str().to_string());
            let line = serde_json::json!({"dataset": ds, "db": db, "table": s(c, "table"), "column": s(c, "column")});
            labels.push((line, label));
        }
        let write = |path: String, labels: &[(serde_json::Value, String)]| {
            let mut out = String::new();
            for (line, label) in labels {
                let mut line = line.clone();
                line["label"] = label.as_str().into();
                out.push_str(&format!("{line}\n"));
            }
            std::fs::write(path, out).unwrap();
        };
        write(env("AIKOQL_SEMTYPES_OUT"), &labels);
        let Some(url) = chat else { return };
        let cfg = crate::chat::client::ChatConfig {
            url,
            model: env("AIKOQL_SEMTYPES_CHAT_MODEL"),
            api_key_env: std::env::var("AIKOQL_SEMTYPES_CHAT_KEY_ENV").ok(),
            timeout_secs: 60,
        };
        let model: std::sync::Arc<dyn aikoql_ingestion::TypeModel> =
            std::sync::Arc::new(crate::chat::types::ChatTypeModel::new(
                crate::chat::client::HttpModel::new(cfg.clone()),
                &cfg.model,
            ));
        let (mut calls, mut asked, mut named) = (0, 0, 0);
        for ((ds, db), (meta, pr)) in &dbs {
            let mut m = meta.clone();
            attach_profiles(&mut m, pr.containers.clone());
            let input = [aikoql_ingestion::SourceInput {
                name: db,
                kind: "sqlite",
                meta: &m,
                admit: &aikoql_ingestion::NO_ADMIT,
            }];
            let here =
                |l: &serde_json::Value| l["dataset"] == ds.as_str() && l["db"] == db.as_str();
            let sampled: Vec<(String, String)> = labels
                .iter()
                .filter(|(l, _)| here(l))
                .map(|(l, _)| (s(l, "table"), s(l, "column")))
                .collect();
            let mut gaps: Vec<aikoql_ingestion::GapColumn> =
                aikoql_ingestion::model_columns(&input)
                    .into_iter()
                    .filter(|g| sampled.contains(&(g.container.clone(), g.field.clone())))
                    .collect();
            for (i, g) in gaps.iter_mut().enumerate() {
                g.sent.id = i;
            }
            let r = aikoql_ingestion::run_type_model(
                std::sync::Arc::clone(&model),
                &gaps,
                Duration::from_secs(300),
            );
            assert!(r.completed(), "{db}: {:?}", r.warnings);
            calls += r.calls;
            asked += gaps.len();
            for (i, t) in &r.accepted {
                let g = &gaps[*i];
                for (l, label) in labels.iter_mut() {
                    if here(l)
                        && l["table"] == g.container.as_str()
                        && l["column"] == g.field.as_str()
                        && label == "none"
                    {
                        *label = t.as_str().to_string();
                        named += 1;
                    }
                }
            }
        }
        eprintln!("type model: {calls} requests, {asked} columns asked, {named} named");
        write(env("AIKOQL_SEMTYPES_OUT_MODEL"), &labels);
    }

    #[test]
    fn personal_data_names_change_no_query_and_an_excluded_column_is_marked_by_its_name_only() {
        let run_with = |names: [&str; 3], exclude: &[&str]| {
            let c = ContainerInfo {
                name: "t".into(),
                fields: names
                    .iter()
                    .map(|n| FieldInfo {
                        name: n.to_string(),
                        data_type: "TEXT".into(),
                        ..Default::default()
                    })
                    .collect(),
                ..Default::default()
            };
            let a = ProfileArgs {
                source: "test".into(),
                verify_by: std::time::Instant::now() + std::time::Duration::from_secs(60),
                observed_at: 0,
                budget: ProfileBudget {
                    rows: 100,
                    bytes: 1 << 20,
                    ms: 4_000,
                },
                deadline: Instant::now() + Duration::from_secs(4),
                exclude: [(
                    "t".to_string(),
                    exclude.iter().map(|s| s.to_string()).collect(),
                )]
                .into(),
                reveal: BTreeMap::new(),
                kind: "sqlite",
                admit_reserved: BTreeMap::new(),
            };
            let mut calls = Vec::new();
            let pr = profile_containers(
                &[c],
                &BTreeMap::new(),
                &a,
                |x, y| x == y,
                |t, cols, order, _| {
                    calls.push((
                        t.name.clone(),
                        cols.iter().map(|c| c.to_string()).collect::<Vec<_>>(),
                        order.len(),
                    ));
                    Ok(Read {
                        rows: (0..20)
                            .map(|i| {
                                cols.iter()
                                    .map(|_| Some(format!("4111 1111 1111 {:04}", 1111 + i)))
                                    .collect()
                            })
                            .collect(),
                        bytes: 100,
                        stopped: None,
                        observed: BTreeMap::new(),
                        columns: None,
                    })
                },
            );
            (calls, pr)
        };
        let (named, pr) = run_with(["ssn", "email", "card_number"], &[]);
        let (plain, _) = run_with(["a", "b", "c"], &[]);
        // the same reads, column for column: a personal-data name never adds, drops or reorders one
        let renamed = |c: &[(String, Vec<String>, usize)]| {
            c.iter()
                .map(|(t, cols, o)| {
                    let cols: Vec<String> = cols
                        .iter()
                        .map(|c| match c.as_str() {
                            "ssn" => "a".to_string(),
                            "email" => "b".to_string(),
                            "card_number" => "c".to_string(),
                            other => other.to_string(),
                        })
                        .collect();
                    (t.clone(), cols, *o)
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(renamed(&named), plain);
        assert_eq!(named.len(), 1);
        let f = &pr.containers["t"].fields;
        use aikoql_ingestion::{PiiBasis, PiiClass};
        assert!(f["ssn"]
            .pii
            .as_ref()
            .unwrap()
            .iter()
            .any(|c| c.class == PiiClass::GovernmentId && c.basis == PiiBasis::Name));
        assert_eq!(pr.containers["t"].profile.pii.len(), 0);
        // excluded: never read, and marked by its name alone beside the reason it was not read
        let (calls, pr) = run_with(["ssn", "email", "card_number"], &["ssn"]);
        assert!(calls
            .iter()
            .all(|(_, cols, _)| !cols.contains(&"ssn".to_string())));
        let t = &pr.containers["t"];
        assert!(!t.fields.contains_key("ssn"));
        assert_eq!(
            t.profile.pii["ssn"]
                .iter()
                .map(|c| (c.class.clone(), c.basis.clone()))
                .collect::<Vec<_>>(),
            [(PiiClass::GovernmentId, PiiBasis::Name)]
        );
        // an excluded column whose name says nothing personal gets no entry
        let (_, pr) = run_with(["ssn", "email", "notes"], &["notes"]);
        assert!(!pr.containers["t"].profile.pii.contains_key("notes"));
    }

    #[test]
    fn a_column_that_references_another_table_is_a_key_candidate() {
        let fp = |t: &str| aikoql_ingestion::FieldProfile {
            semantic_types: Some(aikoql_ingestion::semantic_types_of(
                t,
                None,
                false,
                &[Some("17".into()), Some("4".into())],
            )),
            ..Default::default()
        };
        let mut pr = Profiles::default();
        pr.containers.insert(
            "match".into(),
            Profiled {
                profile: Default::default(),
                fields: [
                    ("home".to_string(), fp("home")),
                    ("away".to_string(), fp("away")),
                ]
                .into(),
            },
        );
        let refs = [ReferenceInfo {
            from_container: "match".into(),
            from_fields: vec!["home".into()],
            to_container: "player".into(),
            to_fields: vec!["id".into()],
            name: None,
        }];
        mark_reference_keys(&refs, &mut pr);
        let f = &pr.containers["match"].fields;
        let key = |n: &str| {
            f[n].semantic_types
                .as_ref()
                .unwrap()
                .iter()
                .any(|t| t.detector == "key")
        };
        assert!(key("home") && !key("away"));
        // a reference to a container or field that was not profiled is skipped, not an error
        let stray = [ReferenceInfo {
            from_container: "gone".into(),
            from_fields: vec!["x".into()],
            ..refs[0].clone()
        }];
        mark_reference_keys(&stray, &mut pr);
    }

    #[test]
    fn a_schemaless_read_cut_by_a_budget_names_the_fields_it_never_reached() {
        // the first document alone passed the byte budget: no document, so no field was seen
        let c = ContainerInfo {
            name: "docs".into(),
            fields: ["_id", "big", "name"]
                .iter()
                .map(|n| FieldInfo {
                    name: n.to_string(),
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        };
        let a = ProfileArgs {
            source: "test".into(),
            verify_by: std::time::Instant::now() + std::time::Duration::from_secs(60),
            observed_at: 0,
            budget: ProfileBudget {
                rows: 10,
                bytes: 100,
                ms: 4_000,
            },
            deadline: Instant::now() + Duration::from_secs(4),
            exclude: BTreeMap::new(),
            reveal: BTreeMap::new(),
            kind: "sqlite",
            admit_reserved: BTreeMap::new(),
        };
        let pr = profile_containers(
            &[c],
            &BTreeMap::new(),
            &a,
            |x, y| x == y,
            |_, _, _, _| {
                Ok(Read {
                    rows: Vec::new(),
                    bytes: 0,
                    stopped: Some("bytes"),
                    observed: BTreeMap::new(),
                    columns: Some(Vec::new()),
                })
            },
        );
        let d = &pr.containers["docs"];
        assert_eq!(d.profile.exhausted.as_deref(), Some("bytes"));
        assert!(d.fields.is_empty());
        assert_eq!(
            d.profile.unprofiled.keys().collect::<Vec<_>>(),
            ["_id", "big", "name"],
            "every field asked for is accounted for"
        );
        assert!(d
            .profile
            .unprofiled
            .values()
            .all(|w| *w == aikoql_ingestion::Unknown::Budget));
    }

    #[test]
    fn a_schemaless_read_cut_by_the_row_limit_names_the_fields_it_never_reached() {
        // `late` is in the schema but only past the tenth document: the read stopped at the row limit first
        let c = ContainerInfo {
            name: "docs".into(),
            fields: ["_id", "late", "name"]
                .iter()
                .map(|n| FieldInfo {
                    name: n.to_string(),
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        };
        let a = ProfileArgs {
            source: "test".into(),
            verify_by: std::time::Instant::now() + std::time::Duration::from_secs(60),
            observed_at: 0,
            budget: ProfileBudget {
                rows: 10,
                bytes: 1_000_000,
                ms: 4_000,
            },
            deadline: Instant::now() + Duration::from_secs(4),
            exclude: BTreeMap::new(),
            reveal: BTreeMap::new(),
            kind: "sqlite",
            admit_reserved: BTreeMap::new(),
        };
        let pr = profile_containers(
            &[c],
            &BTreeMap::new(),
            &a,
            |x, y| x == y,
            |_, _, _, _| {
                Ok(Read {
                    rows: (0..10)
                        .map(|i| vec![Some(i.to_string()), Some("n".into())])
                        .collect(),
                    bytes: 200,
                    stopped: None,
                    observed: BTreeMap::new(),
                    columns: Some(vec!["_id".into(), "name".into()]),
                })
            },
        );
        let d = &pr.containers["docs"];
        assert_eq!(d.profile.exhausted.as_deref(), Some("rows"));
        assert_eq!(d.fields.keys().collect::<Vec<_>>(), ["_id", "name"]);
        assert_eq!(
            d.profile.unprofiled.get("late"),
            Some(&aikoql_ingestion::Unknown::Budget),
            "a field the read never reached is unknown, not absent"
        );
    }

    #[test]
    fn a_container_wider_than_the_field_budget_profiles_the_first_fields_and_says_so() {
        let wide = |n: usize| ContainerInfo {
            name: "w".into(),
            fields: (0..n)
                .map(|i| FieldInfo {
                    name: format!("c{i:05}"),
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        };
        let a = ProfileArgs {
            source: "test".into(),
            verify_by: std::time::Instant::now() + std::time::Duration::from_secs(60),
            observed_at: 0,
            budget: ProfileBudget {
                rows: 10,
                bytes: 1 << 20,
                ms: 4_000,
            },
            deadline: Instant::now() + Duration::from_secs(4),
            exclude: BTreeMap::new(),
            reveal: BTreeMap::new(),
            kind: "sqlite",
            admit_reserved: BTreeMap::new(),
        };
        let one_row = |cols: &[&str], names: Option<Vec<String>>| {
            let n = names.as_ref().map_or(cols.len(), Vec::len);
            Ok(Read {
                rows: vec![vec![Some("v".into()); n]],
                bytes: n as u64,
                stopped: None,
                observed: BTreeMap::new(),
                columns: names,
            })
        };
        // a table: the columns past the budget are never asked for
        let mut asked = 0;
        let pr = profile_containers(
            &[wide(1_500)],
            &BTreeMap::new(),
            &a,
            |x, y| x == y,
            |_, cols, _, _| {
                asked = cols.len();
                one_row(cols, None)
            },
        );
        let w = &pr.containers["w"];
        assert_eq!(asked, MAX_FIELDS);
        assert_eq!(w.fields.len(), MAX_FIELDS);
        assert_eq!(w.profile.exhausted.as_deref(), Some("fields"));
        assert_eq!(
            w.profile.unprofiled.get("c01499"),
            Some(&aikoql_ingestion::Unknown::Budget)
        );
        // a schemaless reader names what it saw: only the budget's worth is kept
        let names: Vec<String> = (0..3_000).map(|i| format!("f{i:05}")).collect();
        let pr = profile_containers(
            &[wide(1)],
            &BTreeMap::new(),
            &a,
            |x, y| x == y,
            |_, cols, _, _| one_row(cols, Some(names.clone())),
        );
        let w = &pr.containers["w"];
        assert_eq!(w.fields.len(), MAX_FIELDS);
        assert_eq!(w.profile.exhausted.as_deref(), Some("fields"));
        assert_eq!(w.profile.unprofiled.len(), 3_000 - MAX_FIELDS);
    }

    #[test]
    fn seeded_fuzz_of_the_profile_loop_keeps_exclusion_privacy_and_bounds() {
        struct Rng(u64);
        impl Rng {
            fn next(&mut self) -> u64 {
                self.0 ^= self.0 << 13;
                self.0 ^= self.0 >> 7;
                self.0 ^= self.0 << 17;
                self.0
            }
            fn pick<'a>(&mut self, v: &'a [&'a str]) -> &'a str {
                v[(self.next() % v.len() as u64) as usize]
            }
        }
        let names = [
            "id", "ID", "p", "p.city", "P.City", "pX", "a\"b", "x`;\n--", "é", "漢", "", ".",
        ];
        let values = [
            "NaN",
            "inf",
            "-1e308",
            "0",
            "",
            " ",
            "\u{0}",
            "\u{202e}x",
            "🙂🙂🙂",
            "secretWORD99",
        ];
        for seed in 1..=1_000u64 {
            let mut r = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
            let fields: Vec<FieldInfo> = (0..1 + r.next() % 6)
                .map(|_| FieldInfo {
                    name: r.pick(&names).to_string(),
                    ..Default::default()
                })
                .collect();
            let c = ContainerInfo {
                name: r.pick(&["t", "T", "a\"b"]).to_string(),
                fields,
                ..Default::default()
            };
            let pick_list = |r: &mut Rng| -> Vec<String> {
                (0..r.next() % 3)
                    .map(|_| r.pick(&names).to_string())
                    .collect()
            };
            let a = ProfileArgs {
                source: "test".into(),
                verify_by: std::time::Instant::now() + std::time::Duration::from_secs(60),
                observed_at: 0,
                budget: ProfileBudget {
                    rows: 5,
                    bytes: 1 << 20,
                    ms: 1_000,
                },
                deadline: Instant::now() + Duration::from_secs(1),
                exclude: BTreeMap::from([(c.name.to_lowercase(), pick_list(&mut r))]),
                reveal: BTreeMap::from([(c.name.to_lowercase(), pick_list(&mut r))]),
                kind: "sqlite",
                admit_reserved: BTreeMap::new(),
            };
            let same: fn(&str, &str) -> bool = if seed % 2 == 0 {
                |x, y| x.eq_ignore_ascii_case(y)
            } else {
                |x, y| x == y
            };
            let rows: Vec<Vec<Option<String>>> = (0..r.next() % 6)
                .map(|_| {
                    (0..c.fields.len())
                        .map(|_| {
                            (!r.next().is_multiple_of(4))
                                .then(|| format!("{}{}", r.pick(&values), r.next() % 3))
                        })
                        .collect()
                })
                .collect();
            let keys = BTreeMap::from([(c.name.clone(), vec![c.fields[0].name.clone()])]);
            let mut asked: Vec<String> = Vec::new();
            let pr = profile_containers(
                std::slice::from_ref(&c),
                &keys,
                &a,
                same,
                |_, cols, order, _| {
                    asked.extend(cols.iter().chain(order).map(|s| s.to_string()));
                    Ok(Read {
                        rows: rows.iter().map(|row| row[..cols.len()].to_vec()).collect(),
                        bytes: 0,
                        stopped: None,
                        observed: BTreeMap::new(),
                        columns: None,
                    })
                },
            );
            let excluded = |f: &str| {
                a.exclude.iter().any(|(t, cols)| {
                    same(t, &c.name)
                        && cols.iter().any(|e| {
                            same(e, f)
                                || f.get(..e.len()).is_some_and(|h| same(h, e))
                                    && f.as_bytes().get(e.len()) == Some(&b'.')
                        })
                })
            };
            let revealed = |f: &str| {
                a.reveal
                    .iter()
                    .any(|(t, cols)| same(t, &c.name) && cols.iter().any(|e| same(e, f)))
            };
            for f in &asked {
                assert!(!excluded(f), "seed {seed}: asked for excluded {f:?}");
            }
            let p = &pr.containers[&c.name];
            assert_bounded(&pr);
            for (f, fp) in &p.fields {
                assert!(!excluded(f), "seed {seed}: kept excluded {f:?}");
                if !revealed(f) {
                    let json = serde_json::to_string(fp).unwrap();
                    assert!(
                        !json.contains("secretWORD"),
                        "seed {seed}: {f:?} leaked {json}"
                    );
                }
            }
        }
    }

    #[test]
    fn a_neo4j_catalog_it_may_not_read_is_unknown_not_none() {
        type Indexes = Result<Vec<aikoql_neo4j::SchemaIndex>, String>;
        type Constraints = Result<Vec<aikoql_neo4j::SchemaConstraint>, String>;
        let (ok, okc): (Indexes, Constraints) = (Ok(Vec::new()), Ok(Vec::new()));
        let denied = "Neo.ClientError.Security.Forbidden: Permission denied.".to_string();
        assert_eq!(
            neo4j_catalog_unknown(&ok, &okc),
            None,
            "read in full: known"
        );
        assert_eq!(
            neo4j_catalog_unknown(&Indexes::Err(denied.clone()), &okc).as_deref(),
            Some(NOT_PERMITTED)
        );
        // the uniqueness keys come from the constraints: a refused list of them is unknown too
        assert_eq!(
            neo4j_catalog_unknown(&ok, &Constraints::Err(denied)).as_deref(),
            Some(NOT_PERMITTED)
        );
        let old =
            Indexes::Err("Neo.ClientError.Statement.SyntaxError: Invalid input 'SHOW'".into());
        assert_eq!(
            neo4j_catalog_unknown(&old, &okc).as_deref(),
            Some("unsupported")
        );
        let slow = Indexes::Err("cypher request: timed out reading response".into());
        assert_eq!(
            neo4j_catalog_unknown(&slow, &okc).as_deref(),
            Some("budget")
        );
    }

    #[test]
    fn every_connector_names_a_refusal_the_same_way() {
        assert_eq!(aikoql_postgres::NOT_PERMITTED, NOT_PERMITTED);
        assert_eq!(aikoql_clickhouse::NOT_PERMITTED, NOT_PERMITTED);
    }

    #[test]
    fn excluded_column_is_never_read() {
        let field = |n: &str| FieldInfo {
            name: n.into(),
            ..Default::default()
        };
        let containers = vec![
            ContainerInfo {
                name: "Users".into(),
                fields: ["id", "email", "P", "p.city", "pX", "ssn"]
                    .map(field)
                    .to_vec(),
                ..Default::default()
            },
            ContainerInfo {
                name: "orders".into(),
                fields: ["sid", "oid", "total"].map(field).to_vec(),
                ..Default::default()
            },
        ];
        let keys = BTreeMap::from([
            ("Users".to_string(), vec!["id".to_string()]),
            (
                "orders".to_string(),
                vec!["oid".to_string(), "sid".to_string()],
            ),
        ]);
        let a = ProfileArgs {
            source: "test".into(),
            verify_by: std::time::Instant::now() + std::time::Duration::from_secs(60),
            observed_at: 0,
            budget: ProfileBudget {
                rows: 10,
                bytes: 1 << 20,
                ms: 4_000,
            },
            deadline: Instant::now() + Duration::from_secs(4),
            // names match without regard to case here; "p" covers "P" and "p.city" but not "pX"
            exclude: BTreeMap::from([(
                "users".into(),
                vec!["ID".into(), "p".into(), "SSN".into()],
            )]),
            reveal: BTreeMap::from([("users".into(), vec!["ssn".into()])]),
            kind: "sqlite",
            admit_reserved: BTreeMap::new(),
        };
        let mut asked: Vec<(String, Vec<String>, Vec<String>)> = Vec::new();
        let pr = profile_containers(
            &containers,
            &keys,
            &a,
            |x, y| x.eq_ignore_ascii_case(y),
            |c, cols, order, _| {
                asked.push((
                    c.name.clone(),
                    cols.iter().map(|s| s.to_string()).collect(),
                    order.iter().map(|s| s.to_string()).collect(),
                ));
                // a schemaless reader may name what it saw: an excluded name in its reply is dropped
                let mut names: Vec<String> = cols.iter().map(|s| s.to_string()).collect();
                if c.name == "Users" {
                    names.push("SSN".into());
                }
                Ok(Read {
                    rows: vec![vec![Some("v".into()); names.len()]],
                    bytes: 1,
                    stopped: None,
                    observed: BTreeMap::new(),
                    columns: Some(names),
                })
            },
        );
        let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        assert_eq!(
            asked,
            vec![
                // the key is excluded, so the read is not ordered by it
                ("Users".into(), s(&["email", "pX"]), vec![]),
                (
                    "orders".into(),
                    s(&["sid", "oid", "total"]),
                    s(&["oid", "sid"])
                ),
            ]
        );
        let u = &pr.containers["Users"];
        assert_eq!(u.profile.method, "first_rows");
        assert_eq!(
            u.fields.keys().collect::<Vec<_>>(),
            vec!["email", "pX"],
            "nothing excluded is kept, even revealed or named back"
        );
        for f in ["id", "P", "p.city", "ssn"] {
            assert_eq!(
                u.profile.unprofiled.get(f),
                Some(&aikoql_ingestion::Unknown::Excluded),
                "{f}"
            );
        }
    }

    /// What hostile values must never do to a profile: nothing kept is longer than the cut, and patterns
    /// are shapes only.
    fn assert_bounded(pr: &Profiles) {
        for (name, c) in &pr.containers {
            for (f, p) in &c.fields {
                let kept = p
                    .min
                    .iter()
                    .chain(p.max.iter())
                    .chain(p.quantiles.iter().flatten())
                    .chain(p.top_k.iter().flatten().map(|v| &v.value));
                for v in kept {
                    assert!(v.chars().count() <= PROFILE_CHARS, "{name}.{f}: {v:?}");
                }
                for pat in p.patterns.iter().flatten() {
                    assert!(
                        pat.value.chars().count() <= 32,
                        "{name}.{f}: {:?}",
                        pat.value
                    );
                    assert!(
                        pat.value
                            .chars()
                            .all(|ch| matches!(ch, 'A' | 'a' | '9' | '?' | ' ')
                                || ch.is_ascii_punctuation()),
                        "{name}.{f}: {:?}",
                        pat.value
                    );
                }
            }
        }
    }

    #[test]
    fn hostile_sqlite_values_are_cut_counted_and_never_numbers_when_not_finite() {
        let p = tmp_db("hostile-values");
        make(
            &p,
            "CREATE TABLE h (id INTEGER PRIMARY KEY, big TEXT, uni TEXT, bin BLOB, num REAL);
             INSERT INTO h VALUES
               (1, replace(hex(zeroblob(500000)), '0', 'x'), '🙂é漢' || char(0x202e) || 'e' || char(0x301),
                x'fffe00' || randomblob(200), 9e999),
               (2, '', char(0), x'', -9e999),
               (3, NULL, NULL, NULL, 1.5);",
        );
        let mut s = src("crm", SourceKind::Sqlite);
        s.reveal = BTreeMap::from([(
            "h".into(),
            vec!["big".into(), "uni".into(), "bin".into(), "num".into()],
        )]);
        let (_, pr) = profile_with(&s, p.to_str().unwrap()).unwrap();
        assert_bounded(&pr);
        let h = &pr.containers["h"];
        assert_eq!(
            (h.profile.method.as_str(), h.profile.rows_read),
            ("key_order", 3)
        );
        // a million characters arrive cut in the query, not read whole
        assert!(
            h.profile.bytes_read.unwrap() < 4 * 64 * 5,
            "{:?}",
            h.profile.bytes_read
        );
        assert_eq!(h.fields["big"].max.as_deref().map(str::len), Some(64));
        // infinities are not numbers to measure: no outliers, and text order for min and max
        assert!(h.fields["num"].outliers.is_none());
        assert_eq!(h.fields["uni"].samples, 3);
    }

    #[test]
    fn same_seed_same_profile() {
        let p = profile_db("det");
        let s = src("crm", SourceKind::Sqlite);
        let a = profile_with(&s, p.to_str().unwrap()).unwrap().1;
        let b = profile_with(&s, p.to_str().unwrap()).unwrap().1;
        assert_eq!(
            serde_json::to_string(&a.containers).unwrap(),
            serde_json::to_string(&b.containers).unwrap()
        );
    }

    #[test]
    fn excluded_and_revealed_columns_follow_the_config() {
        let p = profile_db("excl");
        let mut s = src("crm", SourceKind::Sqlite);
        // SQLite names match without regard to ASCII case
        s.exclude = BTreeMap::from([
            ("CUSTOMERS".into(), vec!["ssn".into(), "nope".into()]),
            ("ghost".into(), vec!["x".into()]),
        ]);
        s.reveal = BTreeMap::from([("customers".into(), vec!["tier".into(), "SSN".into()])]);
        let (meta, pr) = profile_with(&s, p.to_str().unwrap()).unwrap();
        assert!(
            meta.containers[0].fields.iter().any(|f| f.name == "SSN"),
            "the schema still names an excluded column"
        );
        let c = &pr.containers["customers"];
        assert!(!c.fields.contains_key("SSN"), "exclude wins over reveal");
        assert_eq!(
            c.profile.unprofiled.get("SSN"),
            Some(&aikoql_ingestion::Unknown::Excluded)
        );
        assert_eq!(c.fields["tier"].top_k.as_ref().unwrap()[0].value, "gold");
        assert_eq!(
            c.fields["email"].unknown.get("min"),
            Some(&aikoql_ingestion::Unknown::Privacy)
        );
        // an exclude entry that names nothing is reported: a typo there would leak a column
        assert_eq!(
            pr.unmatched_exclude,
            vec![
                ("CUSTOMERS".to_string(), "nope".to_string()),
                ("ghost".to_string(), "x".to_string())
            ]
        );
    }

    #[test]
    fn an_excluded_key_reads_first_rows_and_a_table_with_nothing_left_runs_no_query() {
        let p = profile_db("exkey");
        let mut s = src("crm", SourceKind::Sqlite);
        s.exclude = BTreeMap::from([
            ("customers".into(), vec!["id".into()]),
            ("notes".into(), vec!["body".into()]),
        ]);
        let (_, pr) = profile_with(&s, p.to_str().unwrap()).unwrap();
        assert_eq!(pr.containers["customers"].profile.method, "first_rows");
        let n = &pr.containers["notes"];
        assert_eq!(
            (
                n.profile.method.as_str(),
                n.profile.rows_read,
                n.profile.bytes_read
            ),
            ("none", 0, None)
        );
        assert!(n.fields.is_empty());
        assert_eq!(
            n.profile.unprofiled.get("body"),
            Some(&aikoql_ingestion::Unknown::Excluded)
        );
    }

    #[test]
    fn a_profile_out_of_time_keeps_the_schema_and_says_budget() {
        let p = profile_db("time");
        let (meta, pr) =
            profile_within(&src("crm", SourceKind::Sqlite), p.to_str().unwrap(), 0).unwrap();
        assert_eq!(meta.containers.len(), 2);
        assert_eq!(pr.containers.len(), 2);
        for c in pr.containers.values() {
            assert_eq!(
                (c.profile.rows_read, c.profile.exhausted.as_deref()),
                (0, Some("time"))
            );
            assert!(c.fields.is_empty());
            assert!(
                !c.profile.unprofiled.is_empty()
                    && c.profile
                        .unprofiled
                        .values()
                        .all(|u| *u == aikoql_ingestion::Unknown::Budget),
                "{:?}",
                c.profile.unprofiled
            );
        }
    }

    fn tmp_db(tag: &str) -> PathBuf {
        static N: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "aikoql-introspect-{tag}-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("db.sqlite")
    }

    fn make(path: &Path, sql: &str) {
        let c = rusqlite::Connection::open(path).unwrap();
        c.execute_batch(sql).unwrap();
    }

    fn sqlite(path: &Path, mode: Mode) -> Result<ConnectorMetadata, String> {
        introspect_with(
            &src("crm", SourceKind::Sqlite),
            path.to_str().unwrap(),
            mode,
        )
    }

    #[test]
    fn sqlite_tables_keys_references_and_uniques_are_reported() {
        let p = tmp_db("basic");
        make(
            &p,
            "CREATE TABLE customers (id INTEGER PRIMARY KEY, email TEXT NOT NULL UNIQUE, note TEXT);
             CREATE TABLE orders (id INTEGER PRIMARY KEY, customer_id INTEGER REFERENCES customers(id), total REAL);
             INSERT INTO customers VALUES (1, 'a@x', NULL);",
        );
        let m = sqlite(&p, Mode::Schema).unwrap();
        assert_eq!(
            (m.connector_type.as_str(), m.label.as_str()),
            ("sqlite", "crm")
        );
        assert!(!m.truncated);
        let names: Vec<&str> = m.containers.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, ["customers", "orders"]);
        let cust = &m.containers[0];
        let f = |n: &str| cust.fields.iter().find(|f| f.name == n).unwrap();
        assert!(f("id").is_primary_key && !f("id").nullable);
        assert!(f("email").is_unique && !f("email").nullable && f("note").nullable);
        assert_eq!(cust.unique_groups, vec![vec!["email".to_string()]]);
        assert!(cust
            .fields
            .iter()
            .all(|f| f.provenance == aikoql_ingestion::Provenance::Declared));
        assert_eq!(
            cust.row_count, None,
            "schema discovery does not scan tables"
        );
        assert_eq!(m.references.len(), 1);
        let r = &m.references[0];
        assert_eq!(
            (r.from_container.as_str(), r.to_container.as_str()),
            ("orders", "customers")
        );
        assert_eq!(
            (r.from_fields.as_slice(), r.to_fields.as_slice()),
            (&["customer_id".to_string()][..], &["id".to_string()][..])
        );
    }

    #[test]
    fn max_containers_truncates_deterministically_and_flags_it() {
        let p = tmp_db("trunc");
        make(
            &p,
            "CREATE TABLE c (x); CREATE TABLE a (x); CREATE TABLE b (x);",
        );
        let mut s = src("crm", SourceKind::Sqlite);
        s.max_containers = 2;
        let m = introspect_with(&s, p.to_str().unwrap(), Mode::Schema).unwrap();
        assert!(m.truncated);
        assert_eq!(
            m.containers
                .iter()
                .map(|c| c.name.as_str())
                .collect::<Vec<_>>(),
            ["a", "b"]
        );
        s.max_containers = 3;
        assert!(
            !introspect_with(&s, p.to_str().unwrap(), Mode::Schema)
                .unwrap()
                .truncated
        );
    }

    #[test]
    fn unusable_sources_fail_short_and_leak_neither_path_nor_secret() {
        let secret_dir = format!("very-secret-dir-{}", std::process::id());
        let missing = std::env::temp_dir().join(&secret_dir).join("nope.sqlite");
        let e = sqlite(&missing, Mode::Schema).unwrap_err();
        assert!(
            !e.contains(&secret_dir) && e.starts_with("source crm:"),
            "{e}"
        );
        assert!(
            !missing.exists() && !missing.parent().unwrap().exists(),
            "nothing created"
        );

        let garbage = tmp_db("garbage");
        std::fs::write(&garbage, b"not a database ".repeat(100)).unwrap();
        let e = sqlite(&garbage, Mode::Schema).unwrap_err();
        assert!(e.starts_with("source crm:") && e.len() < 200, "{e}");

        let dir = tmp_db("dir").parent().unwrap().to_path_buf();
        assert!(
            sqlite(&dir, Mode::Schema).is_err(),
            "a directory is not a database"
        );
    }

    #[test]
    fn discovery_leaves_the_source_file_byte_identical() {
        let p = tmp_db("ro");
        make(&p, "CREATE TABLE t (id INTEGER PRIMARY KEY, v TEXT); INSERT INTO t VALUES (1,'x'),(2,'y');");
        let before = std::fs::read(&p).unwrap();
        for mode in [Mode::Schema, Mode::Sample] {
            sqlite(&p, mode).unwrap();
        }
        assert_eq!(
            std::fs::read(&p).unwrap(),
            before,
            "introspection must not modify the source"
        );
        assert!(
            !p.with_extension("sqlite-journal").exists()
                && !p.with_extension("sqlite-wal").exists()
        );
    }

    #[test]
    fn five_thousand_tables_truncate_fast() {
        let p = tmp_db("many");
        let mut sql = String::from("BEGIN;");
        for i in 0..5_000 {
            sql.push_str(&format!(
                "CREATE TABLE t{i:05} (id INTEGER PRIMARY KEY, v TEXT);"
            ));
        }
        sql.push_str("COMMIT;");
        make(&p, &sql);
        let started = Instant::now();
        let m = sqlite(&p, Mode::Schema).unwrap();
        assert!(
            m.truncated && m.containers.len() == 500,
            "{} containers",
            m.containers.len()
        );
        assert!(
            started.elapsed() < Duration::from_secs(30),
            "{:?}",
            started.elapsed()
        );
    }

    #[test]
    fn a_2000_column_table_is_fully_reported() {
        let p = tmp_db("wide");
        let cols: Vec<String> = (0..2_000).map(|i| format!("c{i} INTEGER")).collect();
        make(&p, &format!("CREATE TABLE wide ({});", cols.join(", ")));
        let m = sqlite(&p, Mode::Schema).unwrap();
        assert_eq!(m.containers[0].fields.len(), 2_000);
    }

    #[test]
    fn hostile_names_round_trip_exactly() {
        let p = tmp_db("hostile");
        let long = "L".repeat(300);
        make(
            &p,
            &format!(
                "CREATE TABLE \"a\"\"b\" (\"x y\" INTEGER PRIMARY KEY, \"it's\" TEXT);
                 CREATE TABLE \"order\" (id INTEGER);
                 CREATE TABLE \"{long}\" (id INTEGER);
                 CREATE TABLE \"ünï\u{202e}💥\" (id INTEGER);"
            ),
        );
        let m = sqlite(&p, Mode::Schema).unwrap();
        let names: Vec<&str> = m.containers.iter().map(|c| c.name.as_str()).collect();
        for want in ["a\"b", "order", long.as_str(), "ünï\u{202e}💥"] {
            assert!(names.contains(&want), "{want:?} missing from {names:?}");
        }
        let ab = m.containers.iter().find(|c| c.name == "a\"b").unwrap();
        assert!(
            ab.fields.iter().any(|f| f.name == "x y") && ab.fields.iter().any(|f| f.name == "it's")
        );
    }

    #[test]
    fn a_locked_source_fails_within_the_timeout_not_forever() {
        let p = tmp_db("locked");
        make(&p, "CREATE TABLE t (id INTEGER PRIMARY KEY);");
        let writer = rusqlite::Connection::open(&p).unwrap();
        writer
            .execute_batch("BEGIN EXCLUSIVE; INSERT INTO t VALUES (1);")
            .unwrap();
        let mut s = src("crm", SourceKind::Sqlite);
        s.timeout_secs = 1;
        let started = Instant::now();
        let e = introspect_with(&s, p.to_str().unwrap(), Mode::Schema).unwrap_err();
        assert!(
            started.elapsed() < Duration::from_secs(4),
            "{:?}",
            started.elapsed()
        );
        assert!(e.starts_with("source crm:"), "{e}");
        writer.execute_batch("ROLLBACK").unwrap();
    }

    #[test]
    fn scrub_removes_the_connection_string_and_every_password_form() {
        let cases = [
            (
                "host=db user=app password=s3cr3t dbname=x",
                "failed: host=db user=app password=s3cr3t dbname=x refused",
            ),
            (
                "host=db user=app password=s3cr3t dbname=x",
                "bad value s3cr3t in config",
            ),
            (
                "http://neo4j:pw-123@h:7474",
                "request to http://neo4j:pw-123@h:7474 failed: pw-123",
            ),
            (
                "mongodb://u:p%40ss@h/db",
                "error for mongodb://u:p%40ss@h/db (p@ss)",
            ),
        ];
        for (conn, msg) in cases {
            let out = scrub(msg, conn);
            for secret in ["s3cr3t", "pw-123", "p%40ss", "p@ss"] {
                assert!(!out.contains(secret), "{secret:?} survived in {out:?}");
            }
            assert!(!out.contains(conn), "{out}");
        }
        assert_eq!(scrub("plain error", "host=h"), "plain error");
    }

    #[test]
    fn sources_that_are_not_wired_report_a_clear_error() {
        // a kind whose server is absent must fail like any unreachable source
        let mut s = src("pg", SourceKind::Postgres);
        s.timeout_secs = 1;
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        drop(l);
        let started = Instant::now();
        let e = introspect_with(
            &s,
            &format!("host=127.0.0.1 port={port} user=u password=topsecret dbname=d"),
            Mode::Schema,
        )
        .unwrap_err();
        assert!(
            !e.contains("topsecret") && e.starts_with("source pg:"),
            "{e}"
        );
        assert!(
            started.elapsed() < Duration::from_secs(6),
            "{:?}",
            started.elapsed()
        );
    }

    // ---- pure mappers: provider structs -> ConnectorMetadata pieces ----

    #[test]
    fn mongo_fields_are_observed_and_keep_a_profile_only_in_sample_mode() {
        let stats = vec![
            aikoql_mongodb::FieldStats {
                name: "_id".into(),
                types: vec!["ObjectId".into()],
                present: 10,
                nulls: 0,
                samples: 10,
            },
            aikoql_mongodb::FieldStats {
                name: "age".into(),
                types: vec!["Int32".into(), "Null".into()],
                present: 9,
                nulls: 2,
                samples: 10,
            },
            aikoql_mongodb::FieldStats {
                name: "addr.city".into(),
                types: vec!["String".into()],
                present: 5,
                nulls: 0,
                samples: 10,
            },
        ];
        let sample = map_mongo("people", &stats, Mode::Sample);
        let f =
            |c: &ContainerInfo, n: &str| c.fields.iter().find(|f| f.name == n).cloned().unwrap();
        assert!(f(&sample, "_id").is_primary_key && !f(&sample, "_id").nullable);
        assert!(f(&sample, "age").nullable, "a null was seen");
        assert!(
            f(&sample, "addr.city").nullable,
            "absent from half the documents"
        );
        assert!(sample
            .fields
            .iter()
            .all(|f| f.provenance == aikoql_ingestion::Provenance::Observed));
        let p = f(&sample, "age").profile.unwrap();
        assert_eq!(p.types, ["Int32", "Null"]);
        assert!((p.presence_ratio.unwrap() - 0.9).abs() < 1e-9 && p.samples == 10);
        assert_eq!(
            f(&sample, "age").data_type,
            "Int32",
            "declared type shows the non-null observed type"
        );
        let schema = map_mongo("people", &stats, Mode::Schema);
        assert!(
            schema.fields.iter().all(|f| f.profile.is_none()),
            "Schema mode keeps no ratios"
        );
        assert!(map_mongo("empty", &[], Mode::Sample).fields.is_empty());
    }

    /// A Neo4j HTTP endpoint over a fixed schema: (labels, property, types, mandatory) as
    /// `db.schema.nodeTypeProperties()` reports it. Counts the schema scans it answers.
    fn fake_neo4j(
        labels: &'static [&'static str],
        schema: &'static [(&'static [&'static str], &'static str, &'static str, bool)],
    ) -> (String, Arc<AtomicUsize>) {
        use std::io::{BufRead, BufReader, Read, Write};
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://u:p@{}", l.local_addr().unwrap());
        let scans = Arc::new(AtomicUsize::new(0));
        let seen = scans.clone();
        std::thread::spawn(move || {
            for conn in l.incoming() {
                let Ok(c) = conn else { break };
                let mut r = BufReader::new(c);
                let mut len = 0usize;
                loop {
                    let mut line = String::new();
                    if r.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                        break;
                    }
                    if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                        len = v.trim().parse().unwrap_or(0);
                    }
                }
                let mut body = vec![0u8; len];
                let _ = r.read_exact(&mut body);
                let req: serde_json::Value = serde_json::from_slice(&body).unwrap_or_default();
                let st = &req["statements"][0];
                let text = st["statement"].as_str().unwrap_or("");
                let rows: Vec<serde_json::Value> = if text.contains("db.labels") {
                    labels.iter().map(|l| serde_json::json!([l])).collect()
                } else if text.contains("nodeTypeProperties") {
                    seen.fetch_add(1, Ordering::SeqCst);
                    let wanted = |ls: &[&str]| match (
                        st["parameters"]["label"].as_str(),
                        st["parameters"]["labels"].as_array(),
                    ) {
                        (Some(one), _) => ls.contains(&one),
                        (_, Some(many)) => many
                            .iter()
                            .any(|m| m.as_str().is_some_and(|m| ls.contains(&m))),
                        _ => true,
                    };
                    let whole = text.contains("RETURN nodeLabels");
                    schema
                        .iter()
                        .filter(|(ls, ..)| wanted(ls))
                        .map(|(ls, name, ty, m)| {
                            if whole {
                                serde_json::json!([ls, name, [ty], m])
                            } else {
                                serde_json::json!([name, [ty], m])
                            }
                        })
                        .collect()
                } else {
                    Vec::new()
                };
                let out = serde_json::json!({
                    "results": [{"columns": [], "data": rows.iter().map(|r| serde_json::json!({"row": r})).collect::<Vec<_>>()}],
                    "errors": []
                })
                .to_string();
                let mut c = r.into_inner();
                let _ = write!(
                    c,
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{out}",
                    out.len()
                );
            }
        });
        (url, scans)
    }

    #[test]
    fn neo4j_reads_every_label_schema_in_one_scan() {
        // each scan reads every node in the database: one per label made a 60-label graph spend
        // the whole profile budget before a single label was read (CI run 48664358309)
        let (url, scans) = fake_neo4j(
            &["A", "B", "C"],
            &[
                (&["A"], "x", "Long", true),
                (&["A", "B"], "name", "String", false),
                (&["C"], "when", "DateTime", false),
            ],
        );
        let meta = introspect_with(&src("g", SourceKind::Neo4j), &url, Mode::Sample).unwrap();
        let fields = |c: &str| -> Vec<String> {
            meta.containers
                .iter()
                .find(|x| x.name == c)
                .unwrap()
                .fields
                .iter()
                .map(|f| f.name.clone())
                .collect()
        };
        assert_eq!(
            (fields("A"), fields("B"), fields("C")),
            (
                vec!["name".to_string(), "x".into()],
                vec!["name".to_string()],
                vec!["when".to_string()]
            )
        );
        assert_eq!(
            scans.load(Ordering::SeqCst),
            1,
            "one schema scan for all labels"
        );
    }

    #[test]
    fn neo4j_properties_map_types_and_mandatory() {
        let props = vec![
            aikoql_neo4j::LabelProp {
                name: "name".into(),
                types: vec!["String".into()],
                mandatory: true,
            },
            aikoql_neo4j::LabelProp {
                name: "age".into(),
                types: vec!["Long".into(), "String".into()],
                mandatory: false,
            },
        ];
        let c = map_neo4j("Person", &props, Mode::Sample);
        assert_eq!(c.name, "Person");
        let name = c.fields.iter().find(|f| f.name == "name").unwrap();
        let age = c.fields.iter().find(|f| f.name == "age").unwrap();
        assert!(!name.nullable && age.nullable);
        assert_eq!(age.profile.as_ref().unwrap().types, ["Long", "String"]);
        assert!(map_neo4j("Person", &props, Mode::Schema)
            .fields
            .iter()
            .all(|f| f.profile.is_none()));
    }

    /// A connector reports a statistic only when it measured it. Neo4j's schema procedure gives types and
    /// whether a property is on every node, never how many nodes were looked at, so presence and nulls are
    /// unknown with their reason, not 0.0 or 1.0 from zero samples. Mongo measures both over its sample.
    #[test]
    fn unsupported_statistic_is_unknown() {
        let props = vec![
            aikoql_neo4j::LabelProp {
                name: "name".into(),
                types: vec!["String".into()],
                mandatory: true,
            },
            aikoql_neo4j::LabelProp {
                name: "nick".into(),
                types: vec!["String".into()],
                mandatory: false,
            },
        ];
        for f in map_neo4j("Person", &props, Mode::Sample).fields {
            let p = serde_json::to_value(f.profile.as_ref().unwrap()).unwrap();
            for stat in ["presence_ratio", "null_ratio"] {
                assert!(
                    p.get(stat).is_none(),
                    "{}: {stat} was invented: {p}",
                    f.name
                );
                assert_eq!(p["unknown"][stat], "unsupported", "{}: {p}", f.name);
            }
            assert_eq!(p["samples"], 0, "{p}");
            assert_eq!(p["types"], serde_json::json!(["String"]));
        }
        let stat = |name: &str, present: u64| aikoql_mongodb::FieldStats {
            name: name.into(),
            types: vec!["String".into()],
            present,
            nulls: 0,
            samples: 4,
        };
        let stats = vec![stat("_id", 4), stat("nick", 2)];
        for f in map_mongo("people", &stats, Mode::Sample).fields {
            let p = serde_json::to_value(f.profile.as_ref().unwrap()).unwrap();
            assert!(p.get("unknown").is_none(), "{p}");
            assert_eq!(p["samples"], 4);
            let want = if f.name == "nick" { 0.5 } else { 1.0 };
            assert_eq!(p["presence_ratio"], want, "{}: {p}", f.name);
            assert_eq!(p["null_ratio"], 0.0);
        }
        for c in [
            map_neo4j("Person", &props, Mode::Schema),
            map_mongo("people", &stats, Mode::Schema),
        ] {
            assert!(c.fields.iter().all(|f| f.profile.is_none()));
        }
    }

    fn ch_table(name: &str, engine: &str, dependents: &[&str]) -> aikoql_clickhouse::TableSchema {
        aikoql_clickhouse::TableSchema {
            name: name.into(),
            engine: engine.into(),
            columns: Vec::new(),
            sorting_key: vec!["a".into(), "b".into()],
            primary_key: vec!["a".into()],
            partition_key: String::new(),
            row_count_estimate: 0,
            as_select: if engine.ends_with("View") {
                "SELECT 1".into()
            } else {
                String::new()
            },
            dependents: dependents.iter().map(|d| d.to_string()).collect(),
            skip_indexes: Vec::new(),
            skip_indexes_unknown: false,
        }
    }

    #[test]
    fn clickhouse_views_storage_properties_and_lineage_map() {
        let events = ch_table("events", "MergeTree", &["daily", "recent", "gone"]);
        let daily = ch_table("daily", "MaterializedView", &[]);
        let recent = ch_table("recent", "View", &[]);
        let c = map_clickhouse(&events);
        assert_eq!(c.kind, None);
        assert_eq!(c.properties["engine"], "MergeTree");
        assert_eq!(c.properties["sorting_key"], "a, b");
        assert!(
            !c.properties.contains_key("partition_key"),
            "empty facts are not recorded"
        );
        assert!(!c.properties.contains_key("as_select"));
        assert_eq!(
            map_clickhouse(&daily).kind.as_deref(),
            Some("materialized_view")
        );
        assert_eq!(map_clickhouse(&recent).kind.as_deref(), Some("view"));
        assert_eq!(map_clickhouse(&daily).properties["as_select"], "SELECT 1");
        // lineage: a view points at the table it reads; a dependent outside the list is dropped
        let refs = clickhouse_lineage(&[events, daily, recent]);
        let pairs: Vec<(&str, &str)> = refs
            .iter()
            .map(|r| (r.from_container.as_str(), r.to_container.as_str()))
            .collect();
        assert_eq!(pairs, [("daily", "events"), ("recent", "events")]);
        assert!(refs
            .iter()
            .all(|r| r.name.as_deref() == Some("derived_from")));
        // a very long defining query is bounded
        let mut long = ch_table("v", "View", &[]);
        long.as_select = "x".repeat(50_000);
        assert_eq!(map_clickhouse(&long).properties["as_select"].len(), 4_000);
    }

    #[test]
    fn clickhouse_tables_map_keys_and_nullability() {
        let t = aikoql_clickhouse::TableSchema {
            name: "events".into(),
            engine: "MergeTree".into(),
            columns: vec![
                aikoql_clickhouse::ColumnInfo {
                    name: "ts".into(),
                    ch_type: "DateTime".into(),
                    is_nullable: false,
                    is_low_cardinality: false,
                    in_primary_key: true,
                },
                aikoql_clickhouse::ColumnInfo {
                    name: "note".into(),
                    ch_type: "String".into(),
                    is_nullable: true,
                    is_low_cardinality: false,
                    in_primary_key: false,
                },
            ],
            sorting_key: vec!["ts".into()],
            primary_key: vec!["ts".into()],
            partition_key: String::new(),
            row_count_estimate: 42,
            as_select: String::new(),
            dependents: Vec::new(),
            skip_indexes: Vec::new(),
            skip_indexes_unknown: false,
        };
        let c = map_clickhouse(&t);
        assert_eq!(
            (c.name.as_str(), c.row_count),
            ("events", Some(42)),
            "a catalog estimate is an approximate count"
        );
        let ts = c.fields.iter().find(|f| f.name == "ts").unwrap();
        assert!(ts.is_primary_key && !ts.nullable && ts.data_type == "DateTime");
        assert!(c.fields.iter().find(|f| f.name == "note").unwrap().nullable);
    }

    #[test]
    fn neo4j_constraints_make_properties_unique_or_mandatory_and_other_labels_are_ignored() {
        let field = |n: &str| FieldInfo {
            name: n.into(),
            nullable: true,
            ..Default::default()
        };
        let mut c = ContainerInfo {
            name: "Person".into(),
            fields: vec![
                field("email"),
                field("ssn"),
                field("region"),
                field("tag"),
                field("other"),
            ],
            ..Default::default()
        };
        let k =
            |name: &str, kind: &str, label: &str, props: &[&str]| aikoql_neo4j::SchemaConstraint {
                name: name.into(),
                kind: kind.into(),
                labels: vec![label.into()],
                properties: props.iter().map(|p| p.to_string()).collect(),
            };
        let idx =
            |name: &str, label: &str, props: &[&str], unique: bool| aikoql_neo4j::SchemaIndex {
                name: name.into(),
                kind: "RANGE".into(),
                labels: vec![label.into()],
                properties: props.iter().map(|p| p.to_string()).collect(),
                unique,
            };
        apply_neo4j_schema(
            &mut c,
            &[
                idx("p_email", "Person", &["email"], true),
                idx("p_region_tag", "Person", &["region", "tag"], false),
                idx("elsewhere", "Company", &["other"], false),
                idx("token_like", "Person", &[], false),
            ],
            &[
                k("u_email", "UNIQUENESS", "Person", &["email"]),
                k("key_pair", "NODE_KEY", "Person", &["region", "tag"]),
                k("ex_ssn", "NODE_PROPERTY_EXISTENCE", "Person", &["ssn"]),
                k("u_other", "UNIQUENESS", "Company", &["other"]),
            ],
        );
        let f = |n: &str| c.fields.iter().find(|f| f.name == n).unwrap();
        assert!(
            f("email").is_unique && f("email").nullable,
            "unique, not mandatory"
        );
        assert!(
            !f("ssn").nullable && !f("ssn").is_unique,
            "existence makes it mandatory only"
        );
        assert!(
            !f("region").nullable && !f("tag").nullable,
            "a node key is mandatory"
        );
        assert!(
            !f("region").is_unique,
            "a composite key member is not unique alone"
        );
        assert!(
            f("other").nullable && !f("other").is_unique,
            "another label's constraint"
        );
        assert_eq!(
            c.unique_groups,
            [
                vec!["email".to_string()],
                vec!["region".to_string(), "tag".to_string()]
            ]
        );
        let names: Vec<&str> = c.indexes.iter().map(|i| i.name.as_str()).collect();
        assert_eq!(
            names,
            ["p_email", "p_region_tag"],
            "other labels and property-less indexes are dropped"
        );
        assert_eq!(c.indexes[0].method.as_deref(), Some("range"));
        assert!(c.indexes[0].unique && !c.indexes[1].unique);
    }

    #[test]
    fn postgres_tables_map_schema_uniques_and_composite_fks() {
        let t = aikoql_postgres::TableSchema {
            name: "child".into(),
            schema: "hr".into(),
            columns: vec![
                aikoql_postgres::ColumnInfo {
                    name: "id".into(),
                    pg_type: "integer".into(),
                    is_nullable: false,
                    is_primary_key: true,
                },
                aikoql_postgres::ColumnInfo {
                    name: "code".into(),
                    pg_type: "text".into(),
                    is_nullable: true,
                    is_primary_key: false,
                },
                aikoql_postgres::ColumnInfo {
                    name: "x".into(),
                    pg_type: "integer".into(),
                    is_nullable: true,
                    is_primary_key: false,
                },
            ],
            primary_keys: vec!["id".into()],
            row_count_estimate: -1,
            unique_groups: vec![vec!["code".into()], vec!["x".into(), "id".into()]],
            indexes: vec![aikoql_postgres::IndexDef {
                name: "child_code_part".into(),
                columns: vec!["code".into()],
                unique: true,
                method: "btree".into(),
                predicate: Some("(code IS NOT NULL)".into()),
                plain: true,
            }],
            checks: vec![aikoql_postgres::CheckDef {
                name: "x_pos".into(),
                expression: "x > 0".into(),
            }],
        };
        let c = map_postgres(&t);
        assert_eq!(
            c.indexes,
            [aikoql_ingestion::IndexInfo {
                name: "child_code_part".into(),
                columns: vec!["code".into()],
                unique: true,
                method: Some("btree".into()),
                predicate: Some("(code IS NOT NULL)".into()),
            }]
        );
        assert_eq!(
            c.checks,
            [aikoql_ingestion::CheckInfo {
                name: "x_pos".into(),
                expression: "x > 0".into()
            }]
        );
        assert_eq!(c.schema.as_deref(), Some("hr"));
        assert_eq!(
            c.row_count, None,
            "-1 (never analyzed) is unknown, not a count"
        );
        assert!(
            c.fields
                .iter()
                .find(|f| f.name == "code")
                .unwrap()
                .is_unique,
            "single-column unique"
        );
        assert!(
            !c.fields.iter().find(|f| f.name == "x").unwrap().is_unique,
            "a member of a composite group is not unique alone"
        );
        assert_eq!(c.unique_groups.len(), 2);
        let fks = vec![
            aikoql_postgres::ForeignKeyInfo {
                constraint_name: "child_parent_fk".into(),
                child_table: "child".into(),
                child_column: "pa".into(),
                parent_table: "parent".into(),
                parent_column: "a".into(),
                child_columns: vec!["pa".into(), "pb".into()],
                parent_columns: vec!["a".into(), "b".into()],
                child_schema: "public".into(),
                parent_schema: "public".into(),
            },
            aikoql_postgres::ForeignKeyInfo {
                constraint_name: "to_elsewhere".into(),
                child_table: "child".into(),
                child_column: "z".into(),
                parent_table: "not_included".into(),
                parent_column: "id".into(),
                child_columns: vec!["z".into()],
                parent_columns: vec!["id".into()],
                child_schema: "public".into(),
                parent_schema: "public".into(),
            },
        ];
        let included: HashSet<String> = ["child", "parent"].iter().map(|s| s.to_string()).collect();
        let refs = map_pg_fks(&fks, &included);
        assert_eq!(
            refs.len(),
            1,
            "a reference outside the included containers is dropped"
        );
        assert_eq!(refs[0].from_fields, ["pa", "pb"]);
        assert_eq!(refs[0].to_fields, ["a", "b"]);
        assert_eq!(refs[0].name.as_deref(), Some("child_parent_fk"));
    }

    // ---- live (env-gated): seeded here, introspected through the production path ----

    fn live(var: &str) -> Option<String> {
        std::env::var(var).ok().filter(|v| !v.trim().is_empty())
    }

    /// A fresh database `db` set up by `setup` (run as its owner; `{role}` names the role), and a login
    /// role `role` with only what `setup` grants it. The role's DSN, and a reset that drops both.
    fn pg_role_db(admin: &str, db: &str, role: &str, setup: &str) -> (String, impl Fn() + use<>) {
        let (admin_s, db_s, role_s) = (admin.to_string(), db.to_string(), role.to_string());
        // one statement each: DROP DATABASE cannot run inside the transaction a batch opens
        let reset = move || {
            let mut c = postgres::Client::connect(&admin_s, postgres::NoTls).unwrap();
            for q in [
                // FORCE: an abandoned call may still hold a connection
                format!("DROP DATABASE IF EXISTS {db_s} WITH (FORCE)"),
                format!("DROP ROLE IF EXISTS {role_s}"),
            ] {
                c.batch_execute(&q).unwrap();
            }
        };
        reset();
        let mut c = postgres::Client::connect(admin, postgres::NoTls).unwrap();
        c.batch_execute(&format!("CREATE DATABASE {db}")).unwrap();
        c.batch_execute(&format!("CREATE ROLE {role} LOGIN PASSWORD 'role-only'"))
            .unwrap();
        let in_db = |user: &str| {
            let mut kept: Vec<String> = admin
                .split_whitespace()
                .filter(|kv| {
                    !["user=", "password=", "dbname="]
                        .iter()
                        .any(|k| kv.starts_with(k))
                })
                .map(String::from)
                .collect();
            kept.push(format!("user={user} password=role-only dbname={db}"));
            kept.join(" ")
        };
        let owner = admin.replace("dbname=knowledge", &format!("dbname={db}"));
        postgres::Client::connect(&owner, postgres::NoTls)
            .unwrap()
            // ANALYZE now: autovacuum would otherwise move reltuples (the row-count estimate) between two
            // reads that a test compares
            .batch_execute(&format!("{}; ANALYZE;", setup.replace("{role}", role)))
            .unwrap();
        (in_db(role), reset)
    }

    /// (status, reason, method) of the checked link from `from`.
    fn checked(pr: &Profiles, from: &str) -> (&'static str, Option<String>, String) {
        let r = pr.links.as_ref().expect("a profile run checks its links");
        let l = r
            .verified
            .links
            .iter()
            .chain(&r.verified.rejected)
            .find(|l| l.from == from)
            .unwrap_or_else(|| panic!("no link from {from}: {:?}", r.verified));
        let d = l.detail.as_ref().unwrap();
        (d.status.as_str(), d.reason.clone(), d.method.clone())
    }

    /// Orders point at customer keys past the 100 a profile reads; returns point at no order.
    fn assert_links_checked_by_the_engine(pr: &Profiles, source: &str, key: &str) {
        let from = |t: &str, c: &str| format!("{source}.{t}.{c}");
        assert_eq!(
            checked(pr, &from("orders", "customer_id")),
            ("verified", None, "probe".to_string()),
            "{:?}",
            pr.links
        );
        assert_eq!(
            checked(pr, &from("returns", "order_id")),
            (
                "rejected",
                Some("dangling".to_string()),
                "probe".to_string()
            )
        );
        let r = pr.links.as_ref().unwrap();
        let l = r
            .verified
            .links
            .iter()
            .find(|l| l.from == from("orders", "customer_id"))
            .unwrap();
        assert_eq!(l.to, from("customers", key));
        assert!(pr.kept.is_empty(), "the read rows are dropped once checked");
        assert!(!format!("{:?}", pr.links).contains("zz_canary"));
    }

    /// Same-named tables in different schemas are different containers, each read from its own
    /// schema: its own columns, key, uniques, indexes and checks. A table outside `public` is named
    /// `schema:table`, whatever its schema's case or characters; discovering again changes nothing.
    #[test]
    fn live_postgres_same_named_tables_in_two_schemas_are_two_containers() {
        let Some(admin) = live("AIKOQL_TEST_PG_DSN") else {
            return;
        };
        let mut c = postgres::Client::connect(&admin, postgres::NoTls).unwrap();
        c.batch_execute("DROP DATABASE IF EXISTS src_schemas_pg WITH (FORCE)")
            .unwrap();
        c.batch_execute("CREATE DATABASE src_schemas_pg").unwrap();
        let dsn = admin.replace("dbname=knowledge", "dbname=src_schemas_pg");
        postgres::Client::connect(&dsn, postgres::NoTls)
            .unwrap()
            .batch_execute(
                r#"CREATE TABLE orders (id INT PRIMARY KEY, total NUMERIC NOT NULL, CHECK (total >= 0));
                 CREATE INDEX orders_total ON orders (total);
                 CREATE SCHEMA archive;
                 CREATE TABLE archive.orders (ref TEXT PRIMARY KEY, closed DATE, UNIQUE (closed));
                 CREATE SCHEMA "Sa.le's";
                 CREATE TABLE "Sa.le's".orders (k BIGINT PRIMARY KEY);
                 ANALYZE;"#,
            )
            .unwrap();
        let pg = src("pg", SourceKind::Postgres);
        let meta = introspect_with(&pg, &dsn, Mode::Schema).unwrap();
        let mut names: Vec<&str> = meta.containers.iter().map(|c| c.name.as_str()).collect();
        names.sort_unstable();
        assert_eq!(names, ["Sa.le's:orders", "archive:orders", "orders"]);
        let get = |n: &str| meta.containers.iter().find(|c| c.name == n).unwrap();
        let fields = |n: &str| -> Vec<(String, bool)> {
            let mut f: Vec<_> = get(n)
                .fields
                .iter()
                .map(|f| (f.name.clone(), f.is_primary_key))
                .collect();
            f.sort();
            f
        };
        let s = |x: &str, pk: bool| (x.to_string(), pk);
        assert_eq!(fields("orders"), [s("id", true), s("total", false)]);
        assert_eq!(
            fields("archive:orders"),
            [s("closed", false), s("ref", true)]
        );
        assert_eq!(fields("Sa.le's:orders"), [s("k", true)]);
        assert_eq!(get("orders").schema.as_deref(), Some("public"));
        assert_eq!(get("archive:orders").schema.as_deref(), Some("archive"));
        assert_eq!(get("Sa.le's:orders").schema.as_deref(), Some("Sa.le's"));
        assert_eq!(get("orders").checks.len(), 1);
        let indexes =
            |n: &str| -> Vec<&str> { get(n).indexes.iter().map(|i| i.name.as_str()).collect() };
        assert_eq!(indexes("orders"), ["orders_total"]);
        assert_eq!(indexes("archive:orders"), ["orders_closed_key"]);
        assert!(get("archive:orders").checks.is_empty());
        assert_eq!(
            get("archive:orders").unique_groups,
            [vec!["closed".to_string()]]
        );
        assert!(get("orders").unique_groups.is_empty());
        let again = introspect_with(&pg, &dsn, Mode::Schema).unwrap();
        assert_eq!(again.fingerprint(), meta.fingerprint());
        c.batch_execute("DROP DATABASE IF EXISTS src_schemas_pg WITH (FORCE)")
            .unwrap();
    }

    #[test]
    fn live_postgres_a_profile_run_checks_its_links_by_the_engine() {
        let Some(admin) = live("AIKOQL_TEST_PG_DSN") else {
            return;
        };
        let mut c = postgres::Client::connect(&admin, postgres::NoTls).unwrap();
        c.batch_execute("DROP DATABASE IF EXISTS src_links_pg WITH (FORCE)")
            .unwrap();
        c.batch_execute("CREATE DATABASE src_links_pg").unwrap();
        let dsn = admin.replace("dbname=knowledge", "dbname=src_links_pg");
        postgres::Client::connect(&dsn, postgres::NoTls)
            .unwrap()
            .batch_execute(
                "CREATE TABLE customers (customer_id INT PRIMARY KEY, name TEXT);
                 CREATE TABLE orders (order_id INT PRIMARY KEY, customer_id INT, note TEXT);
                 CREATE TABLE returns (return_id INT PRIMARY KEY, order_id INT);
                 INSERT INTO customers SELECT i, 'c' || i FROM generate_series(1, 1000) i;
                 INSERT INTO orders SELECT i, 399 + i, 'zz_canary_' || i FROM generate_series(1, 300) i;
                 INSERT INTO returns SELECT i, 900000 + i FROM generate_series(1, 5) i;
                 ANALYZE;",
            )
            .unwrap();
        let (_, pr) = profile_with(&src("pg", SourceKind::Postgres), &dsn).unwrap();
        assert_links_checked_by_the_engine(&pr, "pg", "customer_id");
    }

    #[test]
    fn live_clickhouse_a_profile_run_checks_its_links_by_the_engine() {
        let Some(url) = live("AIKOQL_TEST_CLICKHOUSE_URL") else {
            return;
        };
        let (scheme, rest) = url.split_once("://").unwrap();
        let (ui, host) = rest.rsplit_once('@').unwrap();
        let (u, pw) = ui.split_once(':').unwrap();
        for sql in [
            "DROP DATABASE IF EXISTS src_links_ch",
            "CREATE DATABASE src_links_ch",
            "CREATE TABLE src_links_ch.customers (customer_id UInt64, name String) ENGINE = ReplacingMergeTree ORDER BY customer_id",
            "CREATE TABLE src_links_ch.orders (order_id UInt64, customer_id UInt64, region_id UInt64, note String) ENGINE = ReplacingMergeTree ORDER BY order_id",
            // a plain sort key enforces nothing: never a parent
            "CREATE TABLE src_links_ch.regions (region_id UInt64) ENGINE = MergeTree ORDER BY region_id",
            "INSERT INTO src_links_ch.regions SELECT number FROM numbers(10)",
            "CREATE TABLE src_links_ch.returns (return_id UInt64, order_id UInt64) ENGINE = MergeTree ORDER BY return_id",
            "INSERT INTO src_links_ch.customers SELECT number + 1, concat('c', toString(number + 1)) FROM numbers(1000)",
            "INSERT INTO src_links_ch.orders SELECT number + 1, number + 400, number % 10, concat('zz_canary_', toString(number)) FROM numbers(300)",
            "INSERT INTO src_links_ch.returns SELECT number + 1, number + 900001 FROM numbers(5)",
        ] {
            ureq::post(&format!("{scheme}://{host}/"))
                .set("X-ClickHouse-User", u)
                .set("X-ClickHouse-Key", pw)
                .send_string(sql)
                .unwrap();
        }
        let mut s = src("ch", SourceKind::Clickhouse);
        s.database = Some("src_links_ch".into());
        let (_, pr) = profile_with(&s, &url).unwrap();
        assert_links_checked_by_the_engine(&pr, "ch", "customer_id");
        let r = pr.links.as_ref().unwrap();
        assert!(
            !r.considered.iter().any(|(f, _)| f == "ch.orders.region_id"),
            "{:?}",
            r.considered
        );
    }

    #[test]
    fn live_mongo_a_profile_run_checks_its_links_by_the_engine() {
        use mongodb::bson::{doc, Document};
        let Some(uri) = live("AIKOQL_TEST_MONGO_URI") else {
            return;
        };
        tokio::runtime::Runtime::new().unwrap().block_on(async {
            let client = mongodb::Client::with_uri_str(&uri).await.unwrap();
            let db = client.database("src_links_mongo");
            db.drop().await.unwrap();
            let put = |name: &str, docs: Vec<Document>| {
                let c = db.collection::<Document>(name);
                async move { c.insert_many(docs).await.unwrap() }
            };
            put("customers", (1..=1000i64).map(|i| doc! {"_id": i, "name": format!("c{i}")}).collect()).await;
            put(
                "orders",
                (1..=300i64)
                    .map(|i| doc! {"_id": i, "customer_id": 399 + i, "note": format!("zz_canary_{i}")})
                    .collect(),
            )
            .await;
            put("returns", (1..=5i64).map(|i| doc! {"_id": i, "order_id": 900000 + i}).collect()).await;
        });
        let mut s = src("m", SourceKind::Mongodb);
        s.database = Some("src_links_mongo".into());
        let (_, pr) = profile_with(&s, &uri).unwrap();
        assert_links_checked_by_the_engine(&pr, "m", "_id");
    }

    #[test]
    fn live_neo4j_a_profile_run_keeps_no_row_and_asks_the_engine_nothing() {
        let (Some(uri), Some(user), Some(pass)) = (
            live("AIKOQL_TEST_NEO4J_URI"),
            live("AIKOQL_TEST_NEO4J_USER"),
            live("AIKOQL_TEST_NEO4J_PASSWORD"),
        ) else {
            return;
        };
        let auth = format!(
            "Basic {}",
            aikoql_neo4j::base64_encode(&format!("{user}:{pass}"))
        );
        let body = serde_json::json!({"statements": [
            {"statement": "MATCH (n:LinkCustomer) DETACH DELETE n"},
            {"statement": "UNWIND range(1, 50) AS i CREATE (:LinkCustomer {customer_id: i, note: 'zz_canary_' + i})"},
        ]});
        ureq::post(&format!("{}/db/neo4j/tx/commit", uri.trim_end_matches('/')))
            .set("Authorization", &auth)
            .send_json(&body)
            .unwrap();
        let conn = uri.replacen("://", &format!("://{user}:{pass}@"), 1);
        let (_, pr) = profile_with(&src("g", SourceKind::Neo4j), &conn).unwrap();
        let r = pr.links.as_ref().expect("a profile run checks its links");
        assert_eq!(r.verified.probes, 0, "Neo4j is never asked");
        assert!(pr.kept.is_empty(), "the read rows are dropped once checked");
        assert!(!format!("{:?}", pr.links).contains("zz_canary"));
    }

    #[test]
    fn live_postgres_an_excluded_column_the_role_cannot_read_is_never_asked_for() {
        let Some(admin) = live("AIKOQL_TEST_PG_DSN") else {
            return;
        };
        // the role may read id and name; "SSN" is only referenceable, so it is visible but unreadable
        let (reader, reset) = pg_role_db(
            &admin,
            "src_excl_pg",
            "src_excl_reader",
            r#"CREATE SCHEMA hr;
               CREATE TABLE hr.staff (id INT PRIMARY KEY, name TEXT, "SSN" TEXT);
               INSERT INTO hr.staff SELECT i, 'n' || (i % 7), 'ssn-' || i FROM generate_series(1, 500) i;
               GRANT USAGE ON SCHEMA hr TO {role};
               GRANT SELECT (id, name) ON hr.staff TO {role};
               GRANT REFERENCES ("SSN") ON hr.staff TO {role};"#,
        );
        let mut s = src("pg", SourceKind::Postgres);
        s.exclude = BTreeMap::from([("hr:staff".into(), vec!["SSN".into()])]);
        let (meta, pr) = profile_with(&s, &reader).unwrap();
        assert!(
            meta.containers[0].fields.iter().any(|f| f.name == "SSN"),
            "the schema still names the excluded column"
        );
        assert_eq!(
            serde_json::to_string(&meta).unwrap(),
            serde_json::to_string(&introspect_with(&s, &reader, Mode::Sample).unwrap()).unwrap()
        );
        // a denied read would surface only as an unprofiled table, so the read itself must have happened
        let staff = &pr.containers["hr:staff"];
        assert_eq!(
            (staff.profile.method.as_str(), staff.profile.rows_read),
            ("key_order", 100)
        );
        assert_eq!(staff.fields["name"].samples, 100);
        assert_eq!(
            staff.profile.unprofiled.get("SSN"),
            Some(&aikoql_ingestion::Unknown::Excluded)
        );
        // without the exclusion the same role is refused: the grant is what proves the column was not read
        s.exclude.clear();
        let (_, open) = profile_with(&s, &reader).unwrap();
        let staff = &open.containers["hr:staff"].profile;
        assert_eq!((staff.method.as_str(), staff.rows_read), ("none", 0));
        assert_eq!(
            staff.unprofiled.get("name"),
            Some(&aikoql_ingestion::Unknown::NotPermitted),
            "a refused read says so"
        );
        reset();
    }

    #[test]
    fn live_postgres_a_cancelled_profile_stops_its_source_query() {
        let Some(admin) = live("AIKOQL_TEST_PG_DSN") else {
            return;
        };
        let (dsn, reset) = pg_role_db(
            &admin,
            "src_cancel_pg",
            "src_cancel_reader",
            "CREATE TABLE t (id INT PRIMARY KEY, v TEXT);
             INSERT INTO t SELECT i, 'v' || i FROM generate_series(1, 1000) i;
             GRANT SELECT ON t TO {role};",
        );
        let owner = admin.replace("dbname=knowledge", "dbname=src_cancel_pg");
        // another session holds the table, so the profile's read waits on the lock; dropping the
        // client (a panic included) ends the session and frees it
        let mut locker = postgres::Client::connect(&owner, postgres::NoTls).unwrap();
        locker
            .batch_execute("BEGIN; LOCK TABLE t IN ACCESS EXCLUSIVE MODE")
            .unwrap();
        let mut watch = postgres::Client::connect(&admin, postgres::NoTls).unwrap();
        let waiting = |watch: &mut postgres::Client| -> i64 {
            watch
                .query_one(
                    "SELECT count(*) FROM pg_stat_activity WHERE datname = 'src_cancel_pg' \
                     AND state = 'active' AND query LIKE 'SELECT left(%'",
                    &[],
                )
                .unwrap()
                .get(0)
        };
        let s = src("pg", SourceKind::Postgres);
        let gate = std::sync::Arc::new(Gate::new(2));
        let started = Instant::now();
        let g = gate.clone();
        let caller = std::thread::spawn(move || {
            g.run(Duration::from_millis(200), move || {
                profile_within(&s, &dsn, 2_000).map(|_| ())
            })
        });
        // the run is really blocked at the source before it is given up
        let seen = Instant::now() + Duration::from_secs(2);
        while waiting(&mut watch) == 0 && Instant::now() < seen {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(waiting(&mut watch), 1, "the sample is waiting on the lock");
        let e = caller.join().unwrap().unwrap_err();
        assert!(e.starts_with("timed out"), "{e}");
        assert_eq!(gate.stuck(), 1);
        // given up, the read still ends at the source within its own time share, lock still held
        let bound = started + Duration::from_millis(2_000 + 1_000);
        while (waiting(&mut watch) > 0 || gate.stuck() > 0) && Instant::now() < bound {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(waiting(&mut watch), 0, "the source query still runs");
        assert_eq!(gate.stuck(), 0, "the abandoned call came home");
        locker.batch_execute("ROLLBACK").unwrap();
        drop(locker);
        reset();
    }

    #[test]
    fn live_postgres_a_select_only_role_still_sees_the_keys() {
        let Some(admin) = live("AIKOQL_TEST_PG_DSN") else {
            return;
        };
        // the usual discovery role: it may read, and owns nothing
        let (dsn, reset) = pg_role_db(
            &admin,
            "src_keys_pg",
            "src_keys_reader",
            "CREATE SCHEMA hr;
             CREATE TABLE hr.pairs (b INT, a INT, note TEXT, PRIMARY KEY (a, b));
             INSERT INTO hr.pairs SELECT 20001 - i, i, 'x' FROM generate_series(1, 20000) i;
             GRANT USAGE ON SCHEMA hr TO {role};
             GRANT SELECT ON hr.pairs TO {role};",
        );
        let mut s = src("pg", SourceKind::Postgres);
        s.reveal = BTreeMap::from([("hr:pairs".into(), vec!["a".into()])]);
        let (meta, pr) = profile_with(&s, &dsn).unwrap();
        let keys: Vec<&str> = meta.containers[0]
            .fields
            .iter()
            .filter(|f| f.is_primary_key)
            .map(|f| f.name.as_str())
            .collect();
        assert_eq!(keys, ["b", "a"], "both key columns, in column order");
        let pairs = &pr.containers["hr:pairs"];
        assert_eq!(pairs.profile.method, "key_order");
        // key order (a, b): a = 1..=100
        assert_eq!(pairs.fields["a"].max.as_deref(), Some("100"));
        reset();
    }

    #[test]
    fn live_postgres_hostile_values_are_cut_counted_and_never_numbers_when_not_finite() {
        let Some(admin) = live("AIKOQL_TEST_PG_DSN") else {
            return;
        };
        let (dsn, reset) = pg_role_db(
            &admin,
            "src_hostile_pg",
            "src_hostile_reader",
            r#"CREATE TABLE h (id INT PRIMARY KEY, f FLOAT8, n NUMERIC, ts TIMESTAMPTZ, big TEXT,
                               bin BYTEA, doc JSONB, uni TEXT, arr INT[]);
               INSERT INTO h VALUES
                 (1, 'NaN', 'NaN', 'infinity', repeat('x', 1000000), '\xfffe00'::bytea,
                  (SELECT (repeat('{"a":', 100) || '1' || repeat('}', 100))::jsonb),
                  '🙂é漢' || chr(8238) || 'e' || chr(769), ARRAY[1, NULL, 3]),
                 (2, 'Infinity', 'Infinity', '-infinity', '', '\x'::bytea, 'null'::jsonb, chr(1), '{}'),
                 (3, '-Infinity', '-Infinity', NULL, NULL, NULL, NULL, NULL, NULL);
               GRANT SELECT ON h TO {role};"#,
        );
        let mut s = src("pg", SourceKind::Postgres);
        s.reveal = BTreeMap::from([(
            "h".into(),
            ["f", "n", "ts", "big", "bin", "doc", "uni", "arr"]
                .map(String::from)
                .to_vec(),
        )]);
        let (_, pr) = profile_with(&s, &dsn).unwrap();
        assert_bounded(&pr);
        let h = &pr.containers["h"];
        assert_eq!(
            (h.profile.method.as_str(), h.profile.rows_read),
            ("key_order", 3)
        );
        assert!(
            h.profile.bytes_read.unwrap() < 9 * 64 * 3 * 4,
            "{:?}",
            h.profile.bytes_read
        );
        for f in ["f", "n"] {
            assert!(
                h.fields[f].outliers.is_none(),
                "{f}: not finite, not a number"
            );
        }
        assert_eq!(h.fields["doc"].samples, 3);
        reset();
    }

    #[test]
    fn live_postgres_no_select_privilege_still_discovers_the_schema() {
        let Some(admin) = live("AIKOQL_TEST_PG_DSN") else {
            return;
        };
        // every column is visible (REFERENCES) and none is readable (no SELECT anywhere)
        let (reader, reset) = pg_role_db(
            &admin,
            "src_nosel_pg",
            "src_nosel_reader",
            r#"CREATE TABLE staff (id INT PRIMARY KEY, name TEXT);
               INSERT INTO staff SELECT i, 'n' || i FROM generate_series(1, 50) i;
               GRANT REFERENCES (id, name) ON staff TO {role};"#,
        );
        let s = src("pg", SourceKind::Postgres);
        let (meta, pr) = profile_with(&s, &reader).unwrap();
        let names: Vec<&str> = meta.containers[0]
            .fields
            .iter()
            .map(|f| f.name.as_str())
            .collect();
        assert_eq!(names, ["id", "name"]);
        assert_eq!(
            serde_json::to_string(&meta).unwrap(),
            serde_json::to_string(&introspect_with(&s, &reader, Mode::Sample).unwrap()).unwrap()
        );
        let staff = &pr.containers["staff"];
        assert_eq!(
            (
                staff.profile.method.as_str(),
                staff.profile.rows_read,
                staff.profile.exhausted.as_deref()
            ),
            ("none", 0, None)
        );
        assert!(staff.fields.is_empty());
        for f in ["id", "name"] {
            assert_eq!(
                staff.profile.unprofiled.get(f),
                Some(&aikoql_ingestion::Unknown::NotPermitted),
                "{f}"
            );
        }
        reset();
    }

    #[test]
    fn live_postgres_profile_mode_reads_within_budget_and_matches_names_exactly() {
        let Some(admin) = live("AIKOQL_TEST_PG_DSN") else {
            return;
        };
        let mut c = postgres::Client::connect(&admin, postgres::NoTls).unwrap();
        c.batch_execute("DROP DATABASE IF EXISTS src_profile_pg")
            .unwrap();
        c.batch_execute("CREATE DATABASE src_profile_pg").unwrap();
        let private = admin.replace("dbname=knowledge", "dbname=src_profile_pg");
        postgres::Client::connect(&private, postgres::NoTls)
            .unwrap()
            .batch_execute(
                r#"CREATE SCHEMA hr;
                   CREATE TABLE hr.staff (id INT PRIMARY KEY, name TEXT, "SSN" TEXT);
                   INSERT INTO hr.staff SELECT i, 'n' || (i % 7), 'ssn-' || i FROM generate_series(1, 500) i;
                   CREATE TABLE notes (body TEXT); INSERT INTO notes VALUES ('a'), ('b');
                   CREATE VIEW staff_v AS SELECT name FROM hr.staff;
                   CREATE TABLE pairs (b INT, a INT, PRIMARY KEY (a, b));
                   INSERT INTO pairs SELECT 20001 - i, i FROM generate_series(1, 20000) i;
                   ANALYZE;"#,
            )
            .unwrap();
        let mut s = src("pg", SourceKind::Postgres);
        // quoted Postgres names keep their case: "ssn" is not the column "SSN"
        s.exclude = BTreeMap::from([("hr:staff".into(), vec!["SSN".into(), "ssn".into()])]);
        s.reveal = BTreeMap::from([
            ("hr:staff".into(), vec!["name".into()]),
            ("pairs".into(), vec!["a".into()]),
        ]);
        let (meta, pr) = profile_with(&s, &private).unwrap();
        // a composite key reads in key order (a, b), not column order (b, a)
        assert_eq!(
            pr.containers["pairs"].fields["a"].max.as_deref(),
            Some("100")
        );
        assert_eq!(
            serde_json::to_string(&meta).unwrap(),
            serde_json::to_string(&introspect_with(&s, &private, Mode::Sample).unwrap()).unwrap()
        );
        let staff = &pr.containers["hr:staff"];
        assert_eq!(
            (
                staff.profile.method.as_str(),
                staff.profile.rows_read,
                staff.profile.exhausted.as_deref()
            ),
            ("key_order", 100, Some("rows"))
        );
        assert_eq!(
            staff.profile.unprofiled.get("SSN"),
            Some(&aikoql_ingestion::Unknown::Excluded)
        );
        assert!(!staff.fields.contains_key("SSN"));
        assert_eq!(staff.fields["name"].distinct, Some(7));
        assert!(staff.fields["name"].top_k.is_some(), "revealed");
        assert_eq!(
            pr.unmatched_exclude,
            vec![("hr:staff".to_string(), "ssn".to_string())]
        );
        let notes = &pr.containers["notes"].profile;
        assert_eq!((notes.method.as_str(), notes.rows_read), ("first_rows", 2));
        // a view runs a query of its own: it keeps its schema and is not sampled
        let view = &pr.containers["staff_v"].profile;
        assert_eq!((view.method.as_str(), view.rows_read), ("none", 0));
        assert_eq!(
            view.unprofiled.get("name"),
            Some(&aikoql_ingestion::Unknown::Unsupported)
        );
        let (_, late) = profile_within(&s, &private, 0).unwrap();
        assert!(late
            .containers
            .values()
            .all(|c| c.profile.rows_read == 0 && c.profile.exhausted.as_deref() == Some("time")));
    }

    #[test]
    fn live_postgres_reports_composite_keys_uniques_schema_and_is_read_only() {
        let Some(dsn) = live("AIKOQL_TEST_PG_DSN") else {
            return;
        };
        let admin = dsn.clone();
        let mut c = postgres::Client::connect(&admin, postgres::NoTls).unwrap();
        c.batch_execute("DROP DATABASE IF EXISTS src_t7_pg")
            .unwrap();
        c.batch_execute("CREATE DATABASE src_t7_pg").unwrap();
        let private = admin.replace("dbname=knowledge", "dbname=src_t7_pg");
        let mut p = postgres::Client::connect(&private, postgres::NoTls).unwrap();
        p.batch_execute(
            "CREATE TABLE parent (a INT, b INT, PRIMARY KEY (a, b));
             CREATE TABLE child (id INT PRIMARY KEY, pa INT, pb INT, code TEXT UNIQUE,
               FOREIGN KEY (pa, pb) REFERENCES parent (a, b));
             CREATE SCHEMA hr; CREATE TABLE hr.staff (id INT PRIMARY KEY);
             INSERT INTO parent VALUES (1,1);",
        )
        .unwrap();
        let m = introspect_with(&src("pg", SourceKind::Postgres), &private, Mode::Schema).unwrap();
        let child = m.containers.iter().find(|c| c.name == "child").unwrap();
        assert_eq!(child.schema.as_deref(), Some("public"));
        assert!(
            child
                .fields
                .iter()
                .find(|f| f.name == "code")
                .unwrap()
                .is_unique
        );
        assert_eq!(
            m.containers
                .iter()
                .find(|c| c.name == "hr:staff")
                .unwrap()
                .schema
                .as_deref(),
            Some("hr")
        );
        let fk = m
            .references
            .iter()
            .find(|r| r.from_container == "child")
            .unwrap();
        assert_eq!(fk.from_fields, ["pa", "pb"]);
        // the data was not touched
        let rows = p.query("SELECT count(*) FROM parent", &[]).unwrap();
        assert_eq!(rows[0].get::<_, i64>(0), 1);
    }

    #[test]
    fn live_mongo_profiles_the_fields_of_the_documents_it_read() {
        use mongodb::bson::{doc, Document};
        let Some(uri) = live("AIKOQL_TEST_MONGO_URI") else {
            return;
        };
        // "rare" is in 2 of 10000 documents, both among the first by _id: a random schema sample of 100
        // almost never sees it, the profile's own documents always do
        let docs: Vec<Document> = (0..10_000i64)
            .map(|i| {
                let mut d = doc! {"_id": i, "v": i % 3};
                if i < 2 {
                    d.insert("rare", "r");
                }
                d
            })
            .collect();
        tokio::runtime::Runtime::new().unwrap().block_on(async {
            let client = mongodb::Client::with_uri_str(&uri).await.unwrap();
            let db = client.database("src_profile_mongo_sparse");
            db.drop().await.unwrap();
            for chunk in docs.chunks(5_000) {
                db.collection::<Document>("c")
                    .insert_many(chunk.to_vec())
                    .await
                    .unwrap();
            }
        });
        let mut s = src("m", SourceKind::Mongodb);
        s.database = Some("src_profile_mongo_sparse".into());
        let runs: Vec<String> = (0..3)
            .map(|_| serde_json::to_string(&profile_with(&s, &uri).unwrap().1).unwrap())
            .collect();
        assert!(
            runs.iter().all(|r| *r == runs[0]),
            "the profile changed between runs"
        );
        let (_, pr) = profile_with(&s, &uri).unwrap();
        let rare = &pr.containers["c"].fields["rare"];
        assert_eq!((rare.presence_ratio, rare.samples), (Some(0.02), 100));
    }

    #[test]
    fn live_mongo_hostile_documents_are_cut_counted_and_never_numbers_when_not_finite() {
        use mongodb::bson::{doc, spec::BinarySubtype, Binary, Bson, Document};
        let Some(uri) = live("AIKOQL_TEST_MONGO_URI") else {
            return;
        };
        let mut deep = doc! {"leaf": 1};
        for _ in 0..90 {
            deep = doc! {"a": deep};
        }
        let wide: Document = (0..3_000)
            .map(|i| (format!("k{i}"), Bson::Int32(i)))
            .collect();
        let docs = vec![
            doc! {"_id": 1, "f": f64::NAN, "big": "x".repeat(1_000_000),
            "bin": Binary { subtype: BinarySubtype::Generic, bytes: vec![0xff, 0xfe, 0, 0xc3] },
            "uni": "🙂é漢\u{202e}e\u{301}", "deep": deep, "a.b": "dotted"},
            doc! {"_id": 2, "f": f64::INFINITY, "big": "", "uni": "\u{1}", "wide": wide},
            doc! {"_id": 3, "f": f64::NEG_INFINITY, "big": Bson::Null},
        ];
        let name = format!("src_hostile_mongo_{}", std::process::id());
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let client = mongodb::Client::with_uri_str(&uri).await.unwrap();
            let db = client.database(&name);
            db.drop().await.unwrap();
            db.collection::<Document>("h")
                .insert_many(docs)
                .await
                .unwrap();
        });
        let mut s = src("m", SourceKind::Mongodb);
        s.database = Some(name.clone());
        s.reveal = BTreeMap::from([(
            "h".into(),
            ["f", "big", "bin", "uni", "deep", "a.b"]
                .map(String::from)
                .to_vec(),
        )]);
        let (meta, pr) = profile_with(&s, &uri).unwrap();
        // the schema pass keeps the first fields by name, and says its list was cut
        let hc = meta.containers.iter().find(|c| c.name == "h").unwrap();
        assert_eq!(hc.fields.len(), MAX_FIELDS);
        assert!(hc.fields_truncated && meta.truncated);
        assert!(hc.fields.iter().any(|f| f.name == "_id"));
        assert_bounded(&pr);
        let h = &pr.containers["h"];
        assert_eq!(
            (h.profile.method.as_str(), h.profile.rows_read),
            ("key_order", 3)
        );
        // 3000 tiny fields in one document: the field budget keeps the record smaller than what was read
        assert_eq!(h.fields.len(), MAX_FIELDS);
        assert_eq!(h.profile.exhausted.as_deref(), Some("fields"));
        let size = serde_json::to_string(h).unwrap().len() as u64;
        assert!(size < h.profile.bytes_read.unwrap(), "{size} bytes stored");
        // nesting past the walker's depth is one opaque field, not a deeper path
        assert!(
            h.fields.keys().all(|k| k.split('.').count() <= 66),
            "a path past the depth cap"
        );
        assert!(h.fields["f"].outliers.is_none(), "not finite, not a number");
        rt.block_on(async {
            let client = mongodb::Client::with_uri_str(&uri).await.unwrap();
            client.database(&name).drop().await.unwrap();
        });
    }

    #[test]
    fn live_mongo_profile_mode_keeps_presence_and_never_reads_excluded_paths() {
        use mongodb::bson::{doc, Document};
        let Some(uri) = live("AIKOQL_TEST_MONGO_URI") else {
            return;
        };
        let docs: Vec<Document> = (0..500i64)
            .map(|i| {
                let mut d = doc! {
                    "_id": i,
                    "name": format!("n{}", i % 7),
                    "ssn": format!("CANARY-{i}"),
                    "p": {"secret": format!("CANARY-p{i}"), "city": "Oslo"},
                };
                if i % 2 == 0 {
                    d.insert("nick", format!("k{i}"));
                }
                d
            })
            .collect();
        tokio::runtime::Runtime::new().unwrap().block_on(async {
            let client = mongodb::Client::with_uri_str(&uri).await.unwrap();
            let db = client.database("src_profile_mongo");
            db.drop().await.unwrap();
            db.collection::<Document>("people")
                .insert_many(docs)
                .await
                .unwrap();
        });
        let mut s = src("m", SourceKind::Mongodb);
        s.database = Some("src_profile_mongo".into());
        s.sample_limit = 100;
        // Mongo names are case-sensitive; a parent path covers its children
        s.exclude = BTreeMap::from([(
            "people".into(),
            vec!["ssn".into(), "p.secret".into(), "SSN".into()],
        )]);
        // "p" is revealed: its raw value would show "p.secret" if the server had sent it
        s.reveal = BTreeMap::from([("people".into(), vec!["name".into(), "p".into()])]);
        let (_, pr) = profile_with(&s, &uri).unwrap();
        let people = &pr.containers["people"];
        assert_eq!(
            people.fields["p"].top_k.as_ref().unwrap()[0].value,
            r#"{"city":"Oslo"}"#
        );
        assert_eq!(
            (
                people.profile.method.as_str(),
                people.profile.rows_read,
                people.profile.exhausted.as_deref()
            ),
            ("key_order", 100, Some("rows"))
        );
        for hidden in ["ssn", "p.secret"] {
            assert_eq!(
                people.profile.unprofiled.get(hidden),
                Some(&aikoql_ingestion::Unknown::Excluded),
                "{hidden}"
            );
        }
        let json = serde_json::to_string(&pr).unwrap();
        assert!(
            !json.contains("CANARY"),
            "an excluded value reached the profile"
        );
        // missing is not null: half the documents have no nick, none has a null one
        let nick = &people.fields["nick"];
        assert_eq!(
            (nick.presence_ratio, nick.null_ratio, nick.samples),
            (Some(0.5), Some(0.0), 100)
        );
        assert_eq!(nick.distinct, Some(50));
        assert_eq!(nick.types, ["String"]);
        assert_eq!(people.fields["name"].distinct, Some(7));
        assert!(people.fields["name"].top_k.is_some(), "revealed");
        assert_eq!(people.fields["p.city"].distinct, Some(1));
        assert_eq!(
            pr.unmatched_exclude,
            vec![("people".to_string(), "SSN".to_string())]
        );
        let again = profile_with(&s, &uri).unwrap().1;
        assert_eq!(
            serde_json::to_string(&again).unwrap(),
            json,
            "same seed, same profile"
        );
    }

    #[test]
    fn live_clickhouse_profile_mode_reads_within_budget_and_matches_names_exactly() {
        let Some(url) = live("AIKOQL_TEST_CLICKHOUSE_URL") else {
            return;
        };
        let (scheme, rest) = url.split_once("://").unwrap();
        let (ui, host) = rest.rsplit_once('@').unwrap();
        let (u, pw) = ui.split_once(':').unwrap();
        for sql in [
            "DROP DATABASE IF EXISTS src_profile_ch",
            "CREATE DATABASE src_profile_ch",
            "CREATE TABLE src_profile_ch.staff (id UInt64, name String, SSN String) ENGINE = MergeTree ORDER BY id",
            "INSERT INTO src_profile_ch.staff SELECT number + 1, concat('n', toString(number % 7)), concat('ssn-', toString(number)) FROM numbers(500)",
            "CREATE TABLE src_profile_ch.notes (body String) ENGINE = MergeTree ORDER BY tuple()",
            "INSERT INTO src_profile_ch.notes VALUES ('a'), ('b')",
        ] {
            ureq::post(&format!("{scheme}://{host}/"))
                .set("X-ClickHouse-User", u)
                .set("X-ClickHouse-Key", pw)
                .send_string(sql)
                .unwrap();
        }
        let mut s = src("ch", SourceKind::Clickhouse);
        s.database = Some("src_profile_ch".into());
        // ClickHouse names are case-sensitive: "ssn" is not the column "SSN"
        s.exclude = BTreeMap::from([("staff".into(), vec!["SSN".into(), "ssn".into()])]);
        s.reveal = BTreeMap::from([("staff".into(), vec!["name".into()])]);
        let (meta, pr) = profile_with(&s, &url).unwrap();
        assert_eq!(
            serde_json::to_string(&meta).unwrap(),
            serde_json::to_string(&introspect_with(&s, &url, Mode::Sample).unwrap()).unwrap()
        );
        let staff = &pr.containers["staff"];
        assert_eq!(
            (
                staff.profile.method.as_str(),
                staff.profile.rows_read,
                staff.profile.exhausted.as_deref()
            ),
            ("key_order", 100, Some("rows"))
        );
        assert_eq!(
            staff.profile.unprofiled.get("SSN"),
            Some(&aikoql_ingestion::Unknown::Excluded)
        );
        assert_eq!(staff.fields["name"].distinct, Some(7));
        assert_eq!(staff.fields["id"].min.as_deref(), None, "not revealed");
        assert_eq!(
            pr.unmatched_exclude,
            vec![("staff".to_string(), "ssn".to_string())]
        );
        let notes = &pr.containers["notes"].profile;
        assert_eq!((notes.method.as_str(), notes.rows_read), ("first_rows", 2));
    }

    #[test]
    fn live_clickhouse_the_query_log_shows_an_excluded_column_was_never_read() {
        let Some(url) = live("AIKOQL_TEST_CLICKHOUSE_URL") else {
            return;
        };
        let (scheme, rest) = url.split_once("://").unwrap();
        let (ui, host) = rest.rsplit_once('@').unwrap();
        let (u, pw) = ui.split_once(':').unwrap();
        let ch = |sql: &str| {
            ureq::post(&format!("{scheme}://{host}/"))
                .set("X-ClickHouse-User", u)
                .set("X-ClickHouse-Key", pw)
                .send_string(sql)
                .unwrap()
                .into_string()
                .unwrap()
        };
        // a database of this run only, so the log rows of earlier runs do not count
        let db = format!("src_excl_ch_{}", std::process::id());
        for sql in [
            format!("DROP DATABASE IF EXISTS {db}"),
            format!("CREATE DATABASE {db}"),
            format!("CREATE TABLE {db}.staff (id UInt64, name String, SSN String) ENGINE = MergeTree ORDER BY id"),
            format!("INSERT INTO {db}.staff SELECT number + 1, concat('n', toString(number % 7)), concat('ssn-', toString(number)) FROM numbers(500)"),
        ] {
            ch(&sql);
        }
        let mut s = src("ch", SourceKind::Clickhouse);
        s.database = Some(db.clone());
        s.exclude = BTreeMap::from([("staff".into(), vec!["SSN".into()])]);
        let (_, pr) = profile_with(&s, &url).unwrap();
        let staff = &pr.containers["staff"];
        assert_eq!(
            (staff.profile.method.as_str(), staff.profile.rows_read),
            ("key_order", 100)
        );
        ch("SYSTEM FLUSH LOGS");
        // the server's own record of the columns each finished read of this database touched
        let read = ch(&format!(
            "SELECT arrayStringConcat(columns, ',') FROM system.query_log \
             WHERE type = 'QueryFinish' AND query_kind = 'Select' AND has(databases, '{db}') FORMAT TSV"
        ));
        let rows: Vec<&str> = read.lines().collect();
        assert!(
            rows.iter().any(|r| r.contains(&format!("{db}.staff.name"))),
            "the profile read is in the log: {rows:?}"
        );
        assert!(
            rows.iter().all(|r| !r.contains(&format!("{db}.staff.SSN"))),
            "SSN was read: {rows:?}"
        );
        ch(&format!("DROP DATABASE IF EXISTS {db}"));
    }

    #[test]
    fn live_clickhouse_a_show_only_user_still_discovers_with_indexes_unknown() {
        let Some(url) = live("AIKOQL_TEST_CLICKHOUSE_URL") else {
            return;
        };
        let (scheme, rest) = url.split_once("://").unwrap();
        let (ui, host) = rest.rsplit_once('@').unwrap();
        let (u, pw) = ui.split_once(':').unwrap();
        let ch = |sql: &str| {
            ureq::post(&format!("{scheme}://{host}/"))
                .set("X-ClickHouse-User", u)
                .set("X-ClickHouse-Key", pw)
                .send_string(sql)
                .map_err(|e| e.to_string())
        };
        let (db, user) = (
            format!("src_show_ch_{}", std::process::id()),
            format!("src_show_{}", std::process::id()),
        );
        if ch(&format!("DROP USER IF EXISTS {user}")).is_err() {
            eprintln!("skipped: the test user cannot manage users (set CLICKHOUSE_DEFAULT_ACCESS_MANAGEMENT=1)");
            return;
        }
        for sql in [
            format!("DROP DATABASE IF EXISTS {db}"),
            format!("CREATE DATABASE {db}"),
            format!("CREATE TABLE {db}.staff (id UInt64, name String, INDEX idx_name name TYPE bloom_filter GRANULARITY 4) ENGINE = MergeTree ORDER BY id"),
            format!("CREATE USER {user} IDENTIFIED BY 'show-only-pw'"),
            format!("GRANT SHOW ON {db}.* TO {user}"),
        ] {
            ch(&sql).unwrap();
        }
        let mut s = src("ch", SourceKind::Clickhouse);
        s.database = Some(db.clone());
        let shown = format!("{scheme}://{user}:show-only-pw@{host}");
        let meta = introspect_with(&s, &shown, Mode::Schema);
        let full = introspect_with(&s, &url, Mode::Schema);
        let _ = ch(&format!("DROP USER IF EXISTS {user}"));
        let _ = ch(&format!("DROP DATABASE IF EXISTS {db}"));
        let meta = meta.unwrap();
        let staff = meta.containers.iter().find(|c| c.name == "staff").unwrap();
        assert_eq!(staff.fields.len(), 2);
        assert_eq!(
            (staff.indexes.len(), staff.indexes_unknown.as_deref()),
            (0, Some(aikoql_clickhouse::NOT_PERMITTED))
        );
        let full = full.unwrap();
        let staff = full.containers.iter().find(|c| c.name == "staff").unwrap();
        assert_eq!(
            (staff.indexes.len(), staff.indexes_unknown.as_deref()),
            (1, None)
        );
        assert_ne!(meta.fingerprint(), full.fingerprint());
    }

    #[test]
    fn live_clickhouse_hostile_values_are_cut_counted_and_never_numbers_when_not_finite() {
        let Some(url) = live("AIKOQL_TEST_CLICKHOUSE_URL") else {
            return;
        };
        let (scheme, rest) = url.split_once("://").unwrap();
        let (ui, host) = rest.rsplit_once('@').unwrap();
        let (u, pw) = ui.split_once(':').unwrap();
        let ch = |sql: &str| {
            ureq::post(&format!("{scheme}://{host}/"))
                .set("X-ClickHouse-User", u)
                .set("X-ClickHouse-Key", pw)
                .send_string(sql)
                .unwrap();
        };
        let db = format!("src_hostile_ch_{}", std::process::id());
        for sql in [
            format!("DROP DATABASE IF EXISTS {db}"),
            format!("CREATE DATABASE {db}"),
            format!(
                "CREATE TABLE {db}.h (id UInt64, f Float64, big String, bin String, uni String, \
                 arr Array(Nullable(String)), m Map(String, String), d Date32) ENGINE = MergeTree ORDER BY id"
            ),
            format!(
                "INSERT INTO {db}.h VALUES \
                 (1, nan, repeat('x', 1000000), unhex('FFFE00C3'), concat('🙂é漢', char(226, 128, 174), 'é'), \
                  ['a', NULL], map('k', 'v'), '2299-12-31'), \
                 (2, inf, '', '', char(1), [], map(), '1900-01-01'), \
                 (3, -inf, 'x', unhex('80'), '', [NULL], map('', ''), '1970-01-01')"
            ),
        ] {
            ch(&sql);
        }
        let mut s = src("ch", SourceKind::Clickhouse);
        s.database = Some(db.clone());
        s.reveal = BTreeMap::from([(
            "h".into(),
            ["f", "big", "bin", "uni", "arr", "m", "d"]
                .map(String::from)
                .to_vec(),
        )]);
        let (_, pr) = profile_with(&s, &url).unwrap();
        assert_bounded(&pr);
        let h = &pr.containers["h"];
        assert_eq!(
            (h.profile.method.as_str(), h.profile.rows_read),
            ("key_order", 3)
        );
        assert!(
            h.profile.bytes_read.unwrap() < 8 * 64 * 3 * 4,
            "{:?}",
            h.profile.bytes_read
        );
        assert!(h.fields["f"].outliers.is_none(), "not finite, not a number");
        assert_eq!(
            h.fields["bin"].samples, 3,
            "bytes that are not UTF-8 are still read"
        );
        ch(&format!("DROP DATABASE IF EXISTS {db}"));
    }

    #[test]
    fn live_clickhouse_reports_keys_and_wrapped_types() {
        let (Some(url), Some(db)) = (
            live("AIKOQL_TEST_CLICKHOUSE_URL"),
            live("AIKOQL_TEST_CLICKHOUSE_DB"),
        ) else {
            return;
        };
        let (scheme, rest) = url.split_once("://").unwrap();
        let (ui, host) = rest.rsplit_once('@').unwrap();
        let (u, pw) = ui.split_once(':').unwrap();
        for sql in [
            "DROP TABLE IF EXISTS t7_events",
            "CREATE TABLE t7_events (ts DateTime, note Nullable(String)) ENGINE = MergeTree ORDER BY ts",
        ] {
            ureq::post(&format!("{scheme}://{host}/")).query("database", &db).set("X-ClickHouse-User", u).set("X-ClickHouse-Key", pw).send_string(sql).unwrap();
        }
        let mut s = src("ch", SourceKind::Clickhouse);
        s.database = Some(db);
        let m = introspect_with(&s, &url, Mode::Schema).unwrap();
        let ev = m.containers.iter().find(|c| c.name == "t7_events").unwrap();
        assert!(
            ev.fields
                .iter()
                .find(|f| f.name == "note")
                .unwrap()
                .nullable
        );
        assert!(
            ev.fields
                .iter()
                .find(|f| f.name == "ts")
                .unwrap()
                .is_primary_key
        );
    }

    #[test]
    fn live_neo4j_hostile_properties_are_cut_counted_and_never_numbers_when_not_finite() {
        let (Some(uri), Some(user), Some(pass)) = (
            live("AIKOQL_TEST_NEO4J_URI"),
            live("AIKOQL_TEST_NEO4J_USER"),
            live("AIKOQL_TEST_NEO4J_PASSWORD"),
        ) else {
            return;
        };
        let auth = format!(
            "Basic {}",
            aikoql_neo4j::base64_encode(&format!("{user}:{pass}"))
        );
        let lbl = format!("HostileProps_{}", std::process::id());
        // the endpoint answers 200 with the errors in the body
        let tx = |statement: String| {
            let r: serde_json::Value =
                ureq::post(&format!("{}/db/neo4j/tx/commit", uri.trim_end_matches('/')))
                    .set("Authorization", &auth)
                    .send_json(serde_json::json!({"statements": [{"statement": statement}]}))
                    .unwrap()
                    .into_json()
                    .unwrap();
            assert_eq!(r["errors"], serde_json::json!([]), "{statement}");
        };
        tx(format!("MATCH (n:`{lbl}`) DETACH DELETE n"));
        tx(format!(
            "CREATE (:`{lbl}` {{f: 0.0 / 0.0, big: reduce(s = '', i IN range(1, 20) | s + s + 'x'), \
               uni: '🙂é漢\\u202eé', list: [1, 2, 3], when: datetime('2299-12-31T00:00:00Z')}}), \
             (:`{lbl}` {{f: 1.0 / 0.0, big: '', uni: '\\u0001'}}), \
             (:`{lbl}` {{f: -1.0 / 0.0}})"
        ));
        let conn = uri.replacen("://", &format!("://{user}:{pass}@"), 1);
        let mut s = src("g", SourceKind::Neo4j);
        // a cap, not a pin: CI's cold, shared Neo4j can take seconds before this label's turn
        s.timeout_secs = 30;
        s.reveal = BTreeMap::from([(
            lbl.clone(),
            ["f", "big", "uni", "list", "when"]
                .map(String::from)
                .to_vec(),
        )]);
        let result = profile_with(&s, &conn);
        tx(format!("MATCH (n:`{lbl}`) DETACH DELETE n"));
        let (_, pr) = result.unwrap();
        let mine = Profiles {
            containers: pr
                .containers
                .into_iter()
                .filter(|(k, _)| *k == lbl)
                .collect(),
            ..Default::default()
        };
        assert_bounded(&mine);
        let h = &mine.containers[&lbl];
        assert_eq!(
            (h.profile.method.as_str(), h.profile.rows_read),
            ("first_rows", 3),
            "exhausted {:?}, unprofiled {:?}",
            h.profile.exhausted,
            h.profile.unprofiled
        );
        assert!(h.fields["f"].outliers.is_none(), "not finite, not a number");
    }

    #[test]
    fn live_neo4j_profile_mode_measures_presence_and_never_names_excluded_properties() {
        let (Some(uri), Some(user), Some(pass)) = (
            live("AIKOQL_TEST_NEO4J_URI"),
            live("AIKOQL_TEST_NEO4J_USER"),
            live("AIKOQL_TEST_NEO4J_PASSWORD"),
        ) else {
            return;
        };
        let auth = format!(
            "Basic {}",
            aikoql_neo4j::base64_encode(&format!("{user}:{pass}"))
        );
        let body = serde_json::json!({"statements": [
            {"statement": "MATCH (n:ProfPerson) DETACH DELETE n"},
            {"statement": "UNWIND range(0, 299) AS i CREATE (p:ProfPerson {name: 'n' + (i % 7), ssn: 'CANARY-' + i}) \
                           FOREACH (_ IN CASE WHEN i % 2 = 0 THEN [1] ELSE [] END | SET p.nick = 'k' + i)"},
        ]});
        ureq::post(&format!("{}/db/neo4j/tx/commit", uri.trim_end_matches('/')))
            .set("Authorization", &auth)
            .send_json(&body)
            .unwrap();
        let conn = uri.replacen("://", &format!("://{user}:{pass}@"), 1);
        let mut s = src("g", SourceKind::Neo4j);
        // a cap, not a pin: CI's cold, shared Neo4j can take seconds before this label's turn
        s.timeout_secs = 30;
        s.exclude = BTreeMap::from([("ProfPerson".into(), vec!["ssn".into()])]);
        s.reveal = BTreeMap::from([("ProfPerson".into(), vec!["name".into()])]);
        let (meta, pr) = profile_with(&s, &conn).unwrap();
        // only this test's label: other live tests create labels in the same database meanwhile
        let mine = |m: &ConnectorMetadata| {
            let c = m
                .containers
                .iter()
                .find(|c| c.name == "ProfPerson")
                .unwrap();
            serde_json::to_string(c).unwrap()
        };
        assert_eq!(
            mine(&meta),
            mine(&introspect_with(&s, &conn, Mode::Sample).unwrap())
        );
        let p = &pr.containers["ProfPerson"];
        assert_eq!(
            (p.profile.method.as_str(), p.profile.rows_read),
            ("first_rows", 100),
            "exhausted {:?}, unprofiled {:?}",
            p.profile.exhausted,
            p.profile.unprofiled
        );
        assert_eq!(
            p.profile.unprofiled.get("ssn"),
            Some(&aikoql_ingestion::Unknown::Excluded)
        );
        assert!(!serde_json::to_string(&pr).unwrap().contains("CANARY"));
        // a measured presence replaces sample mode's unknown; Neo4j stores no nulls
        let nick = &p.fields["nick"];
        assert_eq!((nick.null_ratio, nick.samples), (Some(0.0), 100));
        assert!(nick.presence_ratio.is_some_and(|r| r > 0.0 && r < 1.0));
        assert!(!nick.unknown.contains_key("presence_ratio"));
        assert_eq!(nick.types, ["String"]);
        assert_eq!(p.fields["name"].distinct, Some(7));
        assert!(p.fields["name"].top_k.is_some(), "revealed");
        ureq::post(&format!("{}/db/neo4j/tx/commit", uri.trim_end_matches('/')))
            .set("Authorization", &auth)
            .send_json(serde_json::json!({"statements": [
                {"statement": "MATCH (n:ProfPerson) DETACH DELETE n"}
            ]}))
            .unwrap();
    }

    #[test]
    fn live_neo4j_reports_label_properties_and_relationship_patterns() {
        let (Some(uri), Some(user), Some(pass)) = (
            live("AIKOQL_TEST_NEO4J_URI"),
            live("AIKOQL_TEST_NEO4J_USER"),
            live("AIKOQL_TEST_NEO4J_PASSWORD"),
        ) else {
            return;
        };
        let auth = format!(
            "Basic {}",
            aikoql_neo4j::base64_encode(&format!("{user}:{pass}"))
        );
        let body = serde_json::json!({"statements": [
            {"statement": "MATCH (n:T7Person) DETACH DELETE n"},
            {"statement": "CREATE (:T7Person {name:'a'})-[:T7_KNOWS]->(:T7Person {name:'b', age:3})"},
        ]});
        ureq::post(&format!("{}/db/neo4j/tx/commit", uri.trim_end_matches('/')))
            .set("Authorization", &auth)
            .send_json(&body)
            .unwrap();
        let conn = uri.replacen("://", &format!("://{user}:{pass}@"), 1);
        let m = introspect_with(&src("g", SourceKind::Neo4j), &conn, Mode::Sample);
        // the nodes go before any assertion: left behind, they show up in every later discovery of this server
        ureq::post(&format!("{}/db/neo4j/tx/commit", uri.trim_end_matches('/')))
            .set("Authorization", &auth)
            .send_json(serde_json::json!({"statements": [
                {"statement": "MATCH (n:T7Person) DETACH DELETE n"}
            ]}))
            .unwrap();
        let m = m.unwrap();
        let person = m.containers.iter().find(|c| c.name == "T7Person").unwrap();
        assert!(
            !person
                .fields
                .iter()
                .find(|f| f.name == "name")
                .unwrap()
                .nullable
        );
        assert!(
            person
                .fields
                .iter()
                .find(|f| f.name == "age")
                .unwrap()
                .nullable
        );
        assert!(m.references.iter().any(|r| r.from_container == "T7Person"
            && r.to_container == "T7Person"
            && r.name.as_deref() == Some("T7_KNOWS")));
    }

    // ---- Gate: a call that never returns must not hang the request ----

    #[test]
    fn gate_returns_a_fast_result_and_a_fast_error_untouched() {
        let g = Gate::new(4);
        assert_eq!(g.run(Duration::from_secs(2), || Ok(41 + 1)), Ok(42));
        assert_eq!(
            g.run(Duration::from_secs(2), || -> Result<u8, String> {
                Err("boom".into())
            }),
            Err("boom".to_string())
        );
        assert_eq!(g.stuck(), 0);
    }

    #[test]
    fn gate_gives_up_on_a_stuck_call_counts_it_and_uncounts_it_when_it_finally_returns() {
        let g = std::sync::Arc::new(Gate::new(4));
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let started = Instant::now();
        let r = g.run(Duration::from_millis(200), move || {
            let _ = release_rx.recv(); // blocks until released: a silent server
            Ok(())
        });
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "{:?}",
            started.elapsed()
        );
        assert!(r.unwrap_err().contains("timed out"));
        assert_eq!(g.stuck(), 1);
        release_tx.send(()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while g.stuck() != 0 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(g.stuck(), 0, "a finished straggler is no longer counted");
    }

    #[test]
    fn gate_refuses_new_calls_while_too_many_are_stuck() {
        let g = Gate::new(2);
        let mut releases = Vec::new();
        for _ in 0..2 {
            let (tx, rx) = std::sync::mpsc::channel::<()>();
            releases.push(tx);
            assert!(g
                .run(Duration::from_millis(100), move || {
                    let _ = rx.recv();
                    Ok(())
                })
                .is_err());
        }
        assert_eq!(g.stuck(), 2);
        let started = Instant::now();
        let e = g.run(Duration::from_secs(5), || Ok(())).unwrap_err();
        assert!(
            started.elapsed() < Duration::from_millis(500),
            "refusal must be immediate"
        );
        assert!(e.contains("unresponsive"), "{e}");
        for tx in releases {
            tx.send(()).unwrap();
        }
    }

    /// Round after round of timeouts fills the gate; once the stragglers come home it serves
    /// calls again, and the count never drifts.
    #[test]
    fn gate_recovers_after_repeated_timeouts() {
        let g = Gate::new(3);
        for round in 0..5 {
            let mut releases = Vec::new();
            for _ in 0..3 {
                let (tx, rx) = std::sync::mpsc::channel::<()>();
                releases.push(tx);
                let e = g
                    .run(Duration::from_millis(20), move || {
                        let _ = rx.recv();
                        Ok(())
                    })
                    .unwrap_err();
                assert!(e.contains("timed out"), "round {round}: {e}");
            }
            assert_eq!(g.stuck(), 3, "round {round}");
            assert!(
                g.run(Duration::from_secs(5), || Ok(())).is_err(),
                "round {round}: full"
            );
            for tx in releases {
                tx.send(()).unwrap();
            }
            let bound = Instant::now() + Duration::from_secs(30);
            while g.stuck() != 0 && Instant::now() < bound {
                std::thread::yield_now();
            }
            assert_eq!(g.stuck(), 0, "round {round}: every straggler uncounted");
            assert_eq!(g.run(Duration::from_secs(5), move || Ok(round)), Ok(round));
        }
    }

    #[test]
    fn gate_survives_a_panicking_call() {
        let g = Gate::new(4);
        // generous on purpose: with RUST_BACKTRACE=1 (CI) Windows spent ~48s resolving the
        // panic's backtrace, and a short limit would report "timed out" instead of the panic
        let e = g
            .run(Duration::from_secs(600), || -> Result<u8, String> {
                panic!("driver bug")
            })
            .unwrap_err();
        assert!(e.contains("failed"), "{e}");
        assert_eq!(g.stuck(), 0);
    }

    #[test]
    fn gate_finishing_just_at_the_deadline_never_leaks_a_count() {
        let g = std::sync::Arc::new(Gate::new(64));
        for i in 0..40u64 {
            let _ = g.run(Duration::from_millis(5), move || {
                std::thread::sleep(Duration::from_millis(3 + i % 6));
                Ok(())
            });
        }
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(g.stuck(), 0, "racing finishes must not strand the counter");
    }
}

#[cfg(test)]
mod code_list_cut_tests {
    use super::*;
    use crate::sources::testkit::{make, tmp_db};

    fn src(name: &str, reveal: bool) -> SourceConfig {
        let mut s = SourceConfig {
            name: name.into(),
            kind: SourceKind::Sqlite,
            url_env: "PATH".into(),
            url_file: None,
            registered: false,
            database: None,
            tenant: None,
            sample_limit: 100,
            max_containers: 500,
            timeout_secs: 3,
            import_max_rows: 100_000,
            profile_max_bytes: 1 << 20,
            exclude: Default::default(),
            reveal: Default::default(),
            admit_reserved: Default::default(),
        };
        if reveal {
            s.reveal = BTreeMap::from([("codes".into(), vec!["v".into()])]);
        }
        s
    }

    /// PR 12: the sampler cuts values to 64 chars — a revealed column holding one at the cut
    /// marks its code list TooLarge (never a truncated list), and an unrevealed column keeps its
    /// privacy reason and learns nothing.
    #[test]
    fn a_value_at_the_cut_marks_the_code_list_and_unrevealed_keeps_privacy() {
        let p = tmp_db("codelist-cut");
        make(
            &p,
            &format!(
                "CREATE TABLE codes (v TEXT);
                 INSERT INTO codes VALUES ('ok1'), ('ok2'), ('{}');",
                "x".repeat(70)
            ),
        );
        // revealed: the long value reaches the cut, so the code list is refused with the reason
        let (_, pr) = profile_with(&src("crm", true), p.to_str().unwrap()).unwrap();
        let fp = &pr.containers["codes"].fields["v"];
        assert_eq!(fp.code_list, None);
        assert_eq!(
            fp.unknown.get("code_list"),
            Some(&aikoql_ingestion::Unknown::TooLarge),
            "{fp:?}"
        );
        // unrevealed: the privacy reason stands, and no length fact leaks
        let p2 = tmp_db("codelist-cut-hidden");
        make(
            &p2,
            &format!(
                "CREATE TABLE codes (v TEXT);
                 INSERT INTO codes VALUES ('ok1'), ('ok2'), ('{}');",
                "x".repeat(70)
            ),
        );
        let (_, pr) = profile_with(&src("crm", false), p2.to_str().unwrap()).unwrap();
        let fp = &pr.containers["codes"].fields["v"];
        assert_eq!(fp.code_list, None);
        assert_eq!(
            fp.unknown.get("code_list"),
            Some(&aikoql_ingestion::Unknown::Privacy),
            "{fp:?}"
        );
    }

    #[test]
    fn p10a_probe_stats_distinguishes_all_outcomes() {
        use aikoql_ingestion::KeyProbe;
        let path = tmp_db("p10a-probe-stats");
        make(
            &path,
            "CREATE TABLE parent (id INTEGER PRIMARY KEY, dup TEXT);
             INSERT INTO parent VALUES (1, 'x'), (2, 'x');
             CREATE TABLE child (pid INTEGER);
             INSERT INTO child VALUES (1), (2);",
        );
        let mut conn = aikoql_sqlite::SqliteConnector::open(path.to_str().unwrap()).unwrap();
        let mut stats = ProbeStats::default();
        {
            let mut probe = TrackedSqliteProbe {
                c: &mut conn,
                stats: &mut stats,
            };
            assert_eq!(probe.unique_key("parent", "id", 1_000), Some(true));
            assert_eq!(probe.unique_key("parent", "dup", 1_000), Some(false));
            assert!(matches!(
                probe.probe("parent", &["id".into()], &[vec!["1".into()]], 1_000),
                aikoql_ingestion::Probed::Found(1)
            ));
            let multi = aikoql_ingestion::LinkCandidate {
                child: "child".into(),
                child_cols: vec!["a".into(), "b".into()],
                parent: "parent".into(),
                parent_cols: vec!["x".into(), "y".into()],
                predicate: "parent".into(),
                rule: "composite_names",
                score: 1.0,
            };
            assert_eq!(probe.full_relationship(&multi, 1_000), None);
        }
        // Also verify timeout vs provider error classification without collapsing them.
        stats.record_bool(&Err("timed out".into()), 10);
        stats.record_bool(&Err("connection lost".into()), 20);
        stats.record_counts(&Ok(None), 5);
        stats.record_counts(&Ok(Some((2, 2))), 7);

        assert_eq!(stats.calls, 8);
        assert_eq!(stats.verified, 3);
        assert_eq!(stats.disproved, 1);
        assert_eq!(stats.unknown_budget, 2);
        assert_eq!(stats.unsupported, 1);
        assert_eq!(stats.provider_error, 1);
    }
}
