//! ClickHouse schema discovery over the HTTP interface.
//!
//! Strictly read-only: every request carries `readonly=1`, only `system.tables`
//! and `system.columns` are queried, user text (database name) travels as an HTTP
//! query *parameter* (`param_db` + `{db:String}`), never spliced into SQL, and
//! credentials go in headers, never in a URL, a log line or an error.

use std::collections::HashMap;
use std::time::Duration;

/// Largest reply body accepted from the server.
pub const MAX_BODY: usize = 8 * 1024 * 1024;

#[derive(Clone, Debug, PartialEq)]
pub struct ColumnInfo {
    pub name: String,
    /// The declared type with `Nullable`/`LowCardinality` wrappers removed.
    pub ch_type: String,
    pub is_nullable: bool,
    pub is_low_cardinality: bool,
    pub in_primary_key: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct TableSchema {
    pub name: String,
    pub engine: String,
    pub columns: Vec<ColumnInfo>,
    pub sorting_key: Vec<String>,
    pub primary_key: Vec<String>,
    pub partition_key: String,
    pub row_count_estimate: u64,
    /// A view's defining query (`SELECT ...`); empty for a plain table.
    pub as_select: String,
    /// Tables / views that read from this one (materialized views, views).
    pub dependents: Vec<String>,
    /// Data-skipping indexes.
    pub skip_indexes: Vec<SkipIndex>,
    /// The user may not read `system.data_skipping_indices`: `skip_indexes` is unknown, not empty.
    pub skip_indexes_unknown: bool,
}

/// A data-skipping index: `INDEX name expr TYPE kind GRANULARITY n`.
#[derive(Clone, Debug, PartialEq)]
pub struct SkipIndex {
    pub name: String,
    pub expr: String,
    pub kind: String,
    pub granularity: u64,
}

/// A bounded sample of a few columns, every value as ClickHouse's text form (`None` is NULL).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Sample {
    pub rows: Vec<Vec<Option<String>>>,
    /// Bytes of the values kept.
    pub bytes: u64,
    /// What ended the read early: `"bytes"`, `"time"` or `"scan"` (the server's cap on rows read).
    pub stopped: Option<&'static str>,
    /// The rows came in key order (a key was named), not first rows.
    pub ordered: bool,
    /// Rows the server read for the sample (`X-ClickHouse-Summary`).
    pub server_reads: Option<u64>,
}

/// What a key probe found.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Probe {
    /// How many of the tuples asked about the key holds; `None` when the time ran out first.
    pub found: Option<u64>,
    /// Rows the server read for the probe (`X-ClickHouse-Summary`).
    pub server_reads: Option<u64>,
}

pub struct ClickHouseConnector {
    base: String,
    database: String,
    user: Option<String>,
    password: Option<String>,
    agent: ureq::Agent,
    limit: Duration,
    version: String,
}

/// Did this error come from the deadline? Decided by the underlying `io::Error`
/// kind: a timeout kind (Unix: WouldBlock, Windows: TimedOut) is one at any speed,
/// while any other kind (refused, reset, …) is definitely not — Windows reports a
/// refused connection only after ~2s, which must not read as a timeout. Only
/// when no I/O error is visible does using up the whole budget mean a timeout.
fn is_timeout(err: &(dyn std::error::Error + 'static), elapsed: Duration, limit: Duration) -> bool {
    let mut saw_io = false;
    let mut cur = Some(err);
    while let Some(e) = cur {
        if let Some(io) = e.downcast_ref::<std::io::Error>() {
            if matches!(
                io.kind(),
                std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
            ) {
                return true;
            }
            saw_io = true;
        }
        cur = e.source();
    }
    !saw_io && elapsed >= limit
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

/// `(base url without credentials, user, password)`. Never echoes the input.
fn split_url(url: &str) -> Result<(String, Option<String>, Option<String>), String> {
    let invalid = || "invalid ClickHouse URL".to_string();
    let (scheme, rest) = url.split_once("://").ok_or_else(invalid)?;
    if scheme != "http" && scheme != "https" {
        return Err(invalid());
    }
    let (authority, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, ""),
    };
    let (userinfo, host) = match authority.rfind('@') {
        Some(i) => (Some(&authority[..i]), &authority[i + 1..]),
        None => (None, authority),
    };
    if host.is_empty() {
        return Err(invalid());
    }
    let (user, pass) = match userinfo {
        None => (None, None),
        Some(ui) => match ui.split_once(':') {
            Some((u, p)) => (Some(percent_decode(u)), Some(percent_decode(p))),
            None => (Some(percent_decode(ui)), None),
        },
    };
    Ok((
        format!("{scheme}://{host}{}", path.trim_end_matches('/')),
        user,
        pass,
    ))
}

fn str_field(v: &serde_json::Value, key: &str) -> String {
    v.get(key)
        .and_then(|x| x.as_str())
        .unwrap_or_default()
        .to_string()
}

/// An `Array(String)` column (absent or null is empty).
fn str_array(v: &serde_json::Value, key: &str) -> Vec<String> {
    v.get(key)
        .and_then(|x| x.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|s| s.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default()
}

/// A UInt64 that ClickHouse may send as a JSON number, a quoted string or null.
fn u64_field(v: &serde_json::Value, key: &str) -> u64 {
    match v.get(key) {
        Some(serde_json::Value::Number(n)) => n.as_u64().unwrap_or(0),
        Some(serde_json::Value::String(s))
            if !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()) =>
        {
            s.parse().unwrap_or(u64::MAX)
        }
        _ => 0,
    }
}

/// Split a key expression list on top-level commas (`toDate(ts), id`).
fn split_key(expr: &str) -> Vec<String> {
    let (mut out, mut depth, mut cur) = (Vec::new(), 0i32, String::new());
    for c in expr.chars() {
        match c {
            '(' | '[' => depth += 1,
            ')' | ']' => depth -= 1,
            ',' if depth <= 0 => {
                out.push(cur.trim().to_string());
                cur.clear();
                continue;
            }
            _ => {}
        }
        cur.push(c);
    }
    if !cur.trim().is_empty() {
        out.push(cur.trim().to_string());
    }
    out.retain(|k| !k.is_empty());
    out
}

fn unwrap_type(declared: &str) -> (String, bool, bool) {
    let (mut t, mut nullable, mut low) = (declared.trim(), false, false);
    loop {
        if let Some(inner) = t
            .strip_prefix("LowCardinality(")
            .and_then(|x| x.strip_suffix(')'))
        {
            low = true;
            t = inner.trim();
        } else if let Some(inner) = t
            .strip_prefix("Nullable(")
            .and_then(|x| x.strip_suffix(')'))
        {
            nullable = true;
            t = inner.trim();
        } else {
            return (t.to_string(), nullable, low);
        }
    }
}

/// A request that failed: the message, and the server's exception code when it sent one.
struct Failed {
    exception: Option<String>,
    msg: String,
}

impl From<String> for Failed {
    fn from(msg: String) -> Failed {
        Failed {
            exception: None,
            msg,
        }
    }
}

impl From<Failed> for String {
    fn from(f: Failed) -> String {
        f.msg
    }
}

/// The whole error of a statement the server refused for lack of privilege (exception code 497,
/// ACCESS_DENIED); compared by equality, so no table name or server text can pass for it.
pub const NOT_PERMITTED: &str = "not permitted";

impl ClickHouseConnector {
    /// Connect (one `SELECT version()`); `url` may carry `user:password@`.
    pub fn connect_with_timeout(
        url: &str,
        database: &str,
        timeout_ms: Option<u64>,
    ) -> Result<Self, String> {
        let (base, user, password) = split_url(url)?;
        let limit = Duration::from_millis(timeout_ms.unwrap_or(15_000).max(1));
        let agent = ureq::AgentBuilder::new()
            .timeout_connect(limit.min(Duration::from_secs(30))) // ureq's `timeout` leaves the connect at 30 s
            .timeout(limit)
            .redirects(0)
            .build();
        let mut c = ClickHouseConnector {
            base,
            database: database.to_string(),
            user,
            password,
            agent,
            limit,
            version: String::new(),
        };
        let rows = c.query("SELECT version()", &[])?;
        c.version = rows
            .first()
            .and_then(|r| r.get("version()"))
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .chars()
            .filter(|ch| ch.is_ascii_graphic())
            .take(64)
            .collect();
        Ok(c)
    }

    pub fn version(&self) -> &str {
        &self.version
    }

    /// Send one read-only statement and return the open reply.
    fn send(
        &self,
        sql: &str,
        params: &[(&str, &str)],
        extra: &[(&str, &str)],
    ) -> Result<ureq::Response, Failed> {
        let started = std::time::Instant::now();
        let mut req = self
            .agent
            .post(&format!("{}/", self.base))
            .query("readonly", "1")
            .query("default_format", "JSONEachRow");
        // a caller's own time limit replaces the connection's, never sits beside it
        if !extra.iter().any(|(k, _)| *k == "max_execution_time") {
            req = req.query(
                "max_execution_time",
                &(self.limit.as_secs().max(1)).to_string(),
            );
        }
        for (k, v) in extra {
            req = req.query(k, v);
        }
        for (k, v) in params {
            req = req.query(&format!("param_{k}"), &param_text(v));
        }
        if let Some(u) = &self.user {
            req = req.set("X-ClickHouse-User", u);
        }
        if let Some(p) = &self.password {
            req = req.set("X-ClickHouse-Key", p);
        }
        let resp = match req.send_string(sql) {
            Ok(r) => r,
            Err(ureq::Error::Status(code, r)) => {
                let exception = r.header("X-ClickHouse-Exception-Code").map(String::from);
                let body = r.into_string().unwrap_or_default();
                return Err(Failed {
                    exception,
                    msg: format!("clickhouse returned HTTP {code}: {}", self.scrub(&body)),
                });
            }
            Err(ureq::Error::Transport(t)) => {
                // a connect that never completed (refused, or no answer within the limit) is an unreachable host; "timed out" is a server that stalled
                return Err(Failed::from(
                    if t.kind() != ureq::ErrorKind::ConnectionFailed
                        && is_timeout(&t, started.elapsed(), self.limit)
                    {
                        "clickhouse timed out".to_string()
                    } else {
                        "clickhouse unreachable".to_string()
                    },
                ));
            }
        };
        if resp.status() >= 300 {
            return Err(Failed::from(format!(
                "clickhouse sent an unexpected redirect (HTTP {})",
                resp.status()
            )));
        }
        Ok(resp)
    }

    /// Run one read-only statement; `params` become `param_<name>` query
    /// parameters bound to `{name:Type}` placeholders in `sql`.
    fn query(&self, sql: &str, params: &[(&str, &str)]) -> Result<Vec<serde_json::Value>, String> {
        self.query_failed(sql, params).map_err(String::from)
    }

    /// `query`, keeping the server's exception code of a refused statement.
    fn query_failed(
        &self,
        sql: &str,
        params: &[(&str, &str)],
    ) -> Result<Vec<serde_json::Value>, Failed> {
        let started = std::time::Instant::now();
        let resp = self.send(sql, params, &[])?;
        use std::io::Read;
        let mut body = Vec::new();
        resp.into_reader()
            .take(MAX_BODY as u64 + 1)
            .read_to_end(&mut body)
            .map_err(|e| {
                if is_timeout(&e, started.elapsed(), self.limit) {
                    "clickhouse timed out".to_string()
                } else {
                    "clickhouse unreachable".to_string()
                }
            })?;
        if body.len() > MAX_BODY {
            return Err(Failed::from("clickhouse reply too large".to_string()));
        }
        let text =
            String::from_utf8(body).map_err(|_| "clickhouse reply was not UTF-8".to_string())?;
        text.lines()
            .filter(|l| !l.trim().is_empty())
            .map(|l| {
                serde_json::from_str(l).map_err(|_| "clickhouse reply was not JSON".to_string())
            })
            .collect::<Result<_, String>>()
            .map_err(Failed::from)
    }

    /// Up to `max_rows` rows of a table as objects, in sorting-key order; the
    /// flag says the table had more.
    ///
    /// One `SELECT`, so the rows are one consistent snapshot as of the query's
    /// start (ClickHouse reads a fixed set of parts), streamed line by line:
    /// memory is bounded by `max_rows`, a row by `MAX_BODY`, the whole reply
    /// by `MAX_IMPORT_BYTES`. A reply cut short is an error, never a smaller table.
    pub fn import_table_limited(
        &self,
        t: &TableSchema,
        tenant: Option<&str>,
        max_rows: u64,
    ) -> Result<(Vec<KnowledgeObject>, bool), String> {
        if t.columns.is_empty() {
            return Err(format!("table {} has no columns", t.name));
        }
        let started = std::time::Instant::now();
        let sql = import_sql(t, max_rows);
        let params = [("db", self.database.as_str()), ("t", t.name.as_str())];
        // nan / inf and decimals as exact strings: a JSON number is parsed as an f64
        // and would round a Decimal(38, 10)
        let settings = [
            ("output_format_json_quote_denormals", "1"),
            ("output_format_json_quote_decimals", "1"),
        ];
        let resp = self.send(&sql, &params, &settings)?;
        use std::io::{BufRead, Read};
        let mut reader = std::io::BufReader::new(resp.into_reader().take(MAX_IMPORT_BYTES + 1));
        let types: BTreeMap<&str, &str> = t
            .columns
            .iter()
            .map(|c| (c.name.as_str(), c.ch_type.as_str()))
            .collect();
        // a replacing engine's identity is its key; any other row is its content
        let key_cols: Vec<&str> = if reads_final(&t.engine) {
            t.sorting_key
                .iter()
                .map(String::as_str)
                .filter(|k| types.contains_key(k))
                .collect()
        } else {
            Vec::new()
        };
        let (mut objects, mut total, mut line) = (Vec::new(), 0u64, Vec::new());
        let mut content_seen: HashMap<String, usize> = HashMap::new();
        loop {
            line.clear();
            let n = (&mut reader)
                .take(MAX_BODY as u64 + 1)
                .read_until(b'\n', &mut line)
                .map_err(|e| {
                    if is_timeout(&e, started.elapsed(), self.limit) {
                        "clickhouse timed out".to_string()
                    } else {
                        "clickhouse unreachable".to_string()
                    }
                })?;
            if n == 0 {
                break;
            }
            total += n as u64;
            if total > MAX_IMPORT_BYTES || (n > MAX_BODY && !line.ends_with(b"\n")) {
                return Err("clickhouse import reply too large; lower the row cap".into());
            }
            if line.iter().all(u8::is_ascii_whitespace) {
                continue;
            }
            let row: serde_json::Value = serde_json::from_slice(&line)
                .map_err(|_| "clickhouse reply was not JSON".to_string())?;
            let Some(obj) = row.as_object() else {
                return Err("clickhouse reply was not JSON".into());
            };
            let identity = if key_cols.is_empty() {
                content_identity(row.to_string(), &mut content_seen)
            } else {
                key_cols
                    .iter()
                    .map(|k| obj.get(*k).map_or_else(String::new, |v| v.to_string()))
                    .collect::<Vec<_>>()
                    .join("\u{1f}")
            };
            let mut props = PropertyMap::new();
            for (name, ty) in &types {
                if let Some(cell) = obj.get(*name) {
                    props.insert((*name).to_string(), value_from_json(cell, ty));
                }
            }
            objects.push(KnowledgeObject {
                koid: row_koid(&t.name, &identity),
                version: 0,
                commit_ts: 0,
                metadata: Metadata {
                    type_name: t.name.clone(),
                    tenant: tenant.map(String::from),
                    schema_version: 1,
                    tags: vec!["imported".into(), "source:clickhouse".into()],
                },
                properties: props,
                semantic: None,
                relationships: vec![],
                event_refs: vec![],
                security: SecurityDescriptor {
                    // must equal the runner subject, or every commit is ACCESS_DENIED
                    owner: "clickhouse-importer".into(),
                    acl: vec![],
                    classification: None,
                },
                lifecycle: Lifecycle {
                    state: LifecycleState::Draft,
                    origin: Origin::Human,
                },
                extensions: ExtensionMap::new(),
            });
        }
        let truncated = objects.len() as u64 > max_rows;
        objects.truncate(usize::try_from(max_rows).unwrap_or(usize::MAX));
        Ok((objects, truncated))
    }

    /// Execute a parameterized, read-only federated query against ClickHouse without
    /// importing rows into the kernel (P1-1). Validates every column against `t.columns`,
    /// binds every literal as a typed ClickHouse parameter `{pN:Type}`, and caps rows.
    #[allow(clippy::too_many_arguments)]
    pub fn query_table_federated(
        &self,
        t: &TableSchema,
        physical_type: &str,
        columns: Option<&[String]>,
        predicates: &[aikoql_kernel::ir::Predicate],
        sort: &[aikoql_kernel::ir::SortKey],
        limit: u64,
        offset: u64,
        tenant: Option<&str>,
    ) -> Result<(Vec<KnowledgeObject>, bool), String> {
        use aikoql_kernel::ir::{PredOp, Predicate};
        use std::io::{BufRead, Read};
        let stored_engine = t.engine.ends_with("MergeTree")
            || matches!(
                t.engine.as_str(),
                "Memory" | "Log" | "TinyLog" | "StripeLog"
            );
        if !stored_engine {
            return Err(format!(
                "federated pushdown: clickhouse engine '{}' is not a stored table",
                t.engine
            ));
        }
        let col_map: HashMap<&str, &ColumnInfo> =
            t.columns.iter().map(|c| (c.name.as_str(), c)).collect();
        let requested_names: Option<std::collections::BTreeSet<&str>> = columns
            .filter(|l| !l.is_empty())
            .map(|l| l.iter().map(String::as_str).collect());
        let selected: Vec<&ColumnInfo> = match columns {
            None => t.columns.iter().collect(),
            Some([]) => t.columns.iter().collect(),
            Some(list) => {
                let mut seen = std::collections::BTreeSet::new();
                let mut out = Vec::new();
                for name in list {
                    let c = col_map.get(name.as_str()).ok_or_else(|| {
                        format!(
                            "federated pushdown: column '{}' not found in table '{}'",
                            name, t.name
                        )
                    })?;
                    if seen.insert(c.name.as_str()) {
                        out.push(*c);
                    }
                }
                // Always include sorting_key columns for stable row KOIDs on replacing engines.
                for sk in &t.sorting_key {
                    if let Some(c) = col_map.get(sk.as_str()) {
                        if seen.insert(c.name.as_str()) {
                            out.push(*c);
                        }
                    }
                }
                out
            }
        };

        let mut params: Vec<(String, String)> = vec![
            ("db".into(), self.database.clone()),
            ("t".into(), t.name.clone()),
        ];
        fn compile_pred(
            p: &Predicate,
            col_map: &HashMap<&str, &ColumnInfo>,
            params: &mut Vec<(String, String)>,
        ) -> Result<String, String> {
            match p {
                Predicate::And(a, b) => Ok(format!(
                    "({} AND {})",
                    compile_pred(a, col_map, params)?,
                    compile_pred(b, col_map, params)?
                )),
                Predicate::Or(a, b) => Ok(format!(
                    "({} OR {})",
                    compile_pred(a, col_map, params)?,
                    compile_pred(b, col_map, params)?
                )),
                Predicate::Cmp {
                    property,
                    op,
                    value,
                } => {
                    if !col_map.contains_key(property.as_str()) {
                        return Err(format!(
                            "federated pushdown: filter column '{}' not found in table",
                            property
                        ));
                    }
                    let col = quote_ident(property);
                    if matches!(value, Value::Null) {
                        return match op {
                            PredOp::Eq => Ok(format!("{col} IS NULL")),
                            PredOp::Neq => Ok(format!("{col} IS NOT NULL")),
                            _ => Err(
                                "federated pushdown: unsupported ordering comparison on NULL"
                                    .into(),
                            ),
                        };
                    }
                    let sql_op = match op {
                        PredOp::Eq => "=",
                        PredOp::Neq => "!=",
                        PredOp::Gt => ">",
                        PredOp::Lt => "<",
                        PredOp::Gte => ">=",
                        PredOp::Lte => "<=",
                    };
                    let idx = params.len();
                    let pname = format!("p{idx}");
                    let (ch_ty, pval) = match value {
                        Value::Bool(b) => ("Bool", if *b { "true" } else { "false" }.to_string()),
                        Value::Int(i) => ("Int64", i.to_string()),
                        Value::Float(f) if f.is_finite() => ("Float64", f.to_string()),
                        Value::Text(s) => ("String", s.clone()),
                        other => {
                            return Err(format!(
                                "federated pushdown: unsupported literal value kind ({})",
                                std::any::type_name_of_val(other)
                            ))
                        }
                    };
                    params.push((pname.clone(), pval));
                    Ok(format!("{col} {sql_op} {{{pname}:{ch_ty}}}"))
                }
            }
        }
        let mut where_parts = Vec::new();
        for p in predicates {
            where_parts.push(compile_pred(p, &col_map, &mut params)?);
        }
        let mut order_parts = Vec::new();
        for sk in sort {
            if !col_map.contains_key(sk.field.as_str()) {
                return Err(format!(
                    "federated pushdown: sort column '{}' not found in table '{}'",
                    sk.field, t.name
                ));
            }
            let dir = if sk.desc { "DESC" } else { "ASC" };
            order_parts.push(format!("{} {dir}", quote_ident(&sk.field)));
        }
        let col_sql: Vec<String> = selected.iter().map(|c| quote_ident(&c.name)).collect();
        let final_kw = if reads_final(&t.engine) { " FINAL" } else { "" };
        let mut sql = format!(
            "SELECT {} FROM {{db:Identifier}}.{{t:Identifier}}{final_kw}",
            col_sql.join(", ")
        );
        if !where_parts.is_empty() {
            sql.push_str(" WHERE ");
            sql.push_str(&where_parts.join(" AND "));
        }
        if !order_parts.is_empty() {
            sql.push_str(" ORDER BY ");
            sql.push_str(&order_parts.join(", "));
        }
        let fetch_limit = limit.saturating_add(1).min(i64::MAX as u64);
        sql.push_str(&format!(" LIMIT {fetch_limit}"));
        if offset > 0 {
            sql.push_str(&format!(" OFFSET {}", offset.min(i64::MAX as u64)));
        }

        let param_refs: Vec<(&str, &str)> = params
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        let extra = [
            ("output_format_json_quote_denormals", "1"),
            ("output_format_json_quote_decimals", "1"),
        ];
        let started = std::time::Instant::now();
        let resp = self.send(&sql, &param_refs, &extra).map_err(|e| e.msg)?;
        let mut reader = std::io::BufReader::new(resp.into_reader());
        let all_plain_keys = !t.sorting_key.is_empty()
            && t.sorting_key
                .iter()
                .all(|k| col_map.contains_key(k.as_str()) && selected.iter().any(|c| c.name == *k));
        let key_cols: Vec<&str> = if reads_final(&t.engine) && all_plain_keys {
            t.sorting_key.iter().map(String::as_str).collect()
        } else {
            Vec::new()
        };
        let (mut objects, mut total, mut line) = (Vec::new(), 0u64, Vec::new());
        let mut content_seen: HashMap<String, usize> = HashMap::new();
        loop {
            line.clear();
            let n = (&mut reader)
                .take(MAX_BODY as u64 + 1)
                .read_until(b'\n', &mut line)
                .map_err(|e| {
                    if is_timeout(&e, started.elapsed(), self.limit) {
                        "clickhouse timed out".to_string()
                    } else {
                        "clickhouse unreachable".to_string()
                    }
                })?;
            if n == 0 {
                break;
            }
            total += n as u64;
            if total > MAX_IMPORT_BYTES || (n > MAX_BODY && !line.ends_with(b"\n")) {
                return Err("clickhouse federated reply too large; lower the row cap".into());
            }
            if line.iter().all(u8::is_ascii_whitespace) {
                continue;
            }
            let row: serde_json::Value = serde_json::from_slice(&line)
                .map_err(|_| "clickhouse reply was not JSON".to_string())?;
            let Some(obj) = row.as_object() else {
                return Err("clickhouse reply was not JSON".into());
            };
            let identity = if key_cols.is_empty() {
                content_identity(row.to_string(), &mut content_seen)
            } else {
                key_cols
                    .iter()
                    .map(|k| obj.get(*k).map_or_else(String::new, |v| v.to_string()))
                    .collect::<Vec<_>>()
                    .join("\u{1f}")
            };
            let mut props = PropertyMap::new();
            for c in &selected {
                if let Some(cell) = obj.get(&c.name) {
                    props.insert(c.name.clone(), value_from_json(cell, &c.ch_type));
                }
            }
            if let Some(req) = &requested_names {
                props.retain(|k, _| req.contains(k.as_str()));
            }
            objects.push(KnowledgeObject {
                koid: row_koid(physical_type, &identity),
                version: 0,
                commit_ts: 0,
                metadata: Metadata {
                    type_name: physical_type.to_string(),
                    tenant: tenant.map(String::from),
                    schema_version: 1,
                    tags: vec!["federated".into(), "source:clickhouse".into()],
                },
                properties: props,
                semantic: None,
                relationships: vec![],
                event_refs: vec![],
                security: SecurityDescriptor {
                    owner: "clickhouse-federated".into(),
                    acl: vec![],
                    classification: None,
                },
                lifecycle: Lifecycle {
                    state: LifecycleState::Active,
                    origin: Origin::Human,
                },
                extensions: ExtensionMap::new(),
            });
        }
        let truncated = objects.len() as u64 > limit;
        objects.truncate(usize::try_from(limit).unwrap_or(usize::MAX));
        Ok((objects, truncated))
    }

    /// How many of `tuples` (each a value per column of `key`, as a sample read it back) the key of
    /// `table` holds, as ClickHouse compares them. Each value is a query parameter cast to its key
    /// column's own type, so the primary index answers. A value the type cannot hold, or two that cast
    /// to one value, fail the probe, since the count would be a guess. The time limit throws rather
    /// than breaking, so a spent budget is `found: None`, never a partial count.
    pub fn count_present(
        &self,
        table: &str,
        key: &[&str],
        tuples: &[Vec<String>],
        max_ms: u64,
    ) -> Result<Probe, String> {
        use std::io::Read;
        // values travel as URL parameters: a few hundred per request keeps the URL small
        const PER_REQUEST: usize = 200;
        const TIMEOUT_EXCEEDED: &str = "159";
        if key.is_empty() {
            return Err(format!("probe {table}: no key"));
        }
        if tuples.iter().any(|t| t.len() != key.len()) {
            return Err(format!("probe {table}: a tuple does not match the key"));
        }
        if tuples.is_empty() {
            return Ok(Probe {
                found: Some(0),
                server_reads: Some(0),
            });
        }
        let started = std::time::Instant::now();
        let params = [("db", self.database.as_str()), ("t", table)];
        let engine = self
            .query(
                "SELECT engine FROM system.tables WHERE database = {db:String} AND name = {t:String}",
                &params,
            )?
            .first()
            .and_then(|r| r.get("engine")?.as_str().map(String::from))
            .ok_or_else(|| format!("probe {table}: no such table"))?;
        let stored = engine.ends_with("MergeTree")
            || matches!(engine.as_str(), "Memory" | "Log" | "TinyLog" | "StripeLog");
        if !stored {
            return Err(format!(
                "probe {table}: not a stored table (engine {engine})"
            ));
        }
        let columns = self.query(
            "SELECT name, type FROM system.columns WHERE database = {db:String} AND table = {t:String}",
            &params,
        )?;
        let types: Vec<String> = key
            .iter()
            .map(|k| {
                columns
                    .iter()
                    .find(|c| c.get("name").and_then(|n| n.as_str()) == Some(*k))
                    .and_then(|c| c.get("type")?.as_str().map(String::from))
                    .ok_or_else(|| format!("probe {table}: no such key column"))
            })
            .collect::<Result<_, _>>()?;
        let keys: Vec<String> = key.iter().map(|k| quote_ident(k)).collect();
        let final_ = if reads_final(&engine) { " FINAL" } else { "" };
        let unknown = Probe {
            found: None,
            server_reads: None,
        };
        let (mut found, mut reads) = (0u64, Some(0u64));
        for chunk in tuples.chunks(PER_REQUEST) {
            let left = u128::from(max_ms).saturating_sub(started.elapsed().as_millis());
            if left == 0 {
                return Ok(unknown);
            }
            let mut owned: Vec<(String, String)> = types
                .iter()
                .enumerate()
                .map(|(j, ty)| (format!("ty{j}"), ty.clone()))
                .collect();
            let rows: Vec<String> = chunk
                .iter()
                .enumerate()
                .map(|(i, t)| {
                    let cells: Vec<String> = t
                        .iter()
                        .enumerate()
                        .map(|(j, v)| {
                            owned.push((format!("p{i}_{j}"), v.clone()));
                            format!("CAST({{p{i}_{j}:String}}, {{ty{j}:String}})")
                        })
                        .collect();
                    if cells.len() == 1 {
                        cells[0].clone()
                    } else {
                        format!("tuple({})", cells.join(", "))
                    }
                })
                .collect();
            let values = format!("[{}]", rows.join(", "));
            let (wanted, asked) = if key.len() == 1 {
                (keys[0].clone(), format!("SELECT arrayJoin({values})"))
            } else {
                let parts: Vec<String> = (1..=key.len()).map(|j| format!("v.{j}")).collect();
                (
                    format!("({})", keys.join(", ")),
                    format!(
                        "SELECT {} FROM (SELECT arrayJoin({values}) AS v)",
                        parts.join(", ")
                    ),
                )
            };
            let sql = format!(
                "SELECT (SELECT uniqExact(v) FROM (SELECT arrayJoin({values}) AS v)) AS asked,
                        (SELECT count() FROM (SELECT DISTINCT {} FROM {{db:Identifier}}.{{t:Identifier}}{final_}
                                              WHERE {wanted} IN ({asked}))) AS found
                 FORMAT JSONEachRow",
                keys.join(", ")
            );
            owned.extend(params.iter().map(|(k, v)| (k.to_string(), v.to_string())));
            let refs: Vec<(&str, &str)> = owned
                .iter()
                .map(|(k, v)| (k.as_str(), v.as_str()))
                .collect();
            let secs = format!("{:.3}", (left.max(1) as f64) / 1000.0);
            let settings = [
                ("max_execution_time", secs.as_str()),
                ("timeout_overflow_mode", "throw"),
                ("output_format_json_quote_64bit_integers", "0"),
                ("wait_end_of_query", "1"),
            ];
            let resp = match self.send(&sql, &refs, &settings) {
                Ok(r) => r,
                Err(e) if e.exception.as_deref() == Some(TIMEOUT_EXCEEDED) => return Ok(unknown),
                Err(e) if e.msg == "clickhouse timed out" => return Ok(unknown),
                Err(e) if e.exception.as_deref() == Some("497") => {
                    return Err(NOT_PERMITTED.to_string())
                }
                Err(e) => return Err(format!("probe {table}: {}", e.msg)),
            };
            let read = resp
                .header("X-ClickHouse-Summary")
                .and_then(|h| serde_json::from_str::<serde_json::Value>(h).ok())
                .and_then(|v| v.get("read_rows")?.as_str()?.parse::<u64>().ok());
            reads = reads.zip(read).map(|(a, b)| a + b);
            let mut body = String::new();
            resp.into_reader()
                .take(MAX_BODY as u64)
                .read_to_string(&mut body)
                .map_err(|_| "clickhouse unreachable".to_string())?;
            let row: serde_json::Value = serde_json::from_str(body.trim())
                .map_err(|_| "clickhouse reply was not JSON".to_string())?;
            let n = |k: &str| row.get(k).and_then(serde_json::Value::as_u64);
            let (Some(a), Some(f)) = (n("asked"), n("found")) else {
                return Err("clickhouse reply was not JSON".to_string());
            };
            if a != chunk.len() as u64 {
                return Err(format!(
                    "probe {table}: two values are one value of the key's type"
                ));
            }
            found += f;
        }
        Ok(Probe {
            found: Some(found),
            server_reads: reads,
        })
    }

    /// At most `limit` rows of `columns`, ordered by `order_by` when it names a key, else first rows (one
    /// thread, so the same parts give the same rows). Values are cut to `max_chars` characters in the
    /// statement. The server bounds its own work: time, rows scanned and result bytes `break` into a
    /// partial result. The client stops at a row that would take the kept rows past `max_bytes` (each cell
    /// charged at least a byte).
    /// The server's `read_rows` comes back as `server_reads`.
    #[allow(clippy::too_many_arguments)]
    pub fn sample_rows(
        &self,
        table: &str,
        columns: &[&str],
        order_by: &[&str],
        limit: u64,
        max_chars: usize,
        max_bytes: u64,
        max_ms: u64,
    ) -> Result<Sample, String> {
        use std::io::{BufRead, Read};
        if columns.is_empty() {
            return Err(format!("sample {table}: no columns"));
        }
        let started = std::time::Instant::now();
        // bytes that are not UTF-8 are written as Postgres writes bytea (`\x` and hex), never replaced
        let hex_bytes = max_chars.saturating_sub(2) / 2;
        let cols: Vec<String> = columns
            .iter()
            .map(|c| {
                let v = format!("toString({})", quote_ident(c));
                format!(
                    "if(isValidUTF8({v}), substringUTF8({v}, 1, {max_chars}), \
                     concat('\\\\x', lower(hex(substring({v}, 1, {hex_bytes})))))"
                )
            })
            .collect();
        let order = if order_by.is_empty() {
            String::new()
        } else {
            let keys: Vec<String> = order_by.iter().map(|k| quote_ident(k)).collect();
            format!(" ORDER BY {}", keys.join(", "))
        };
        let sql = format!(
            "SELECT {} FROM {{db:Identifier}}.{{t:Identifier}}{order} LIMIT {limit} FORMAT JSONCompactEachRow",
            cols.join(", ")
        );
        // a part's granules hold 8192 rows: an in-order read of a few rows still touches whole granules
        let scan = limit.saturating_mul(16).max(1 << 20);
        let (scan_s, secs, result) = (
            scan.to_string(),
            format!("{:.3}", (max_ms.max(1) as f64) / 1000.0),
            max_bytes
                .saturating_mul(2)
                .saturating_add(1 << 16)
                .to_string(),
        );
        let settings = [
            ("max_execution_time", secs.as_str()),
            ("timeout_overflow_mode", "break"),
            ("max_rows_to_read", scan_s.as_str()),
            ("read_overflow_mode", "break"),
            ("max_result_bytes", result.as_str()),
            ("result_overflow_mode", "break"),
            ("max_threads", "1"),
            ("output_format_json_quote_denormals", "1"),
            // a String may hold any bytes; unchecked, they reach the JSON as is and the reply cannot be read
            ("output_format_json_validate_utf8", "1"),
            // the summary header then carries the final read_rows
            ("wait_end_of_query", "1"),
        ];
        let params = [("db", self.database.as_str()), ("t", table)];
        // only stored rows: an integration engine calls out to another system, a queue consumes messages,
        // a view or dictionary runs work of its own
        let engine = self
            .query(
                "SELECT engine FROM system.tables WHERE database = {db:String} AND name = {t:String}",
                &params,
            )?
            .first()
            .and_then(|r| r.get("engine")?.as_str().map(String::from))
            .ok_or_else(|| format!("sample {table}: no such table"))?;
        let stored = engine.ends_with("MergeTree")
            || matches!(engine.as_str(), "Memory" | "Log" | "TinyLog" | "StripeLog");
        if !stored {
            return Err(format!(
                "sample {table}: not a stored table (engine {engine})"
            ));
        }
        // ACCESS_DENIED becomes the whole marker here only: other callers keep the server's text, which
        // names the missing grant
        let resp = self.send(&sql, &params, &settings).map_err(|e| {
            if e.exception.as_deref() == Some("497") {
                NOT_PERMITTED.to_string()
            } else {
                e.msg
            }
        })?;
        let server_reads = resp
            .header("X-ClickHouse-Summary")
            .and_then(|h| serde_json::from_str::<serde_json::Value>(h).ok())
            .and_then(|v| v.get("read_rows")?.as_str()?.parse::<u64>().ok());
        let mut s = Sample {
            ordered: !order_by.is_empty(),
            server_reads,
            ..Default::default()
        };
        let mut reader = std::io::BufReader::new(resp.into_reader().take(MAX_IMPORT_BYTES + 1));
        let (mut charged, mut line) = (0u64, Vec::new());
        loop {
            line.clear();
            let n = (&mut reader)
                .take(MAX_BODY as u64 + 1)
                .read_until(b'\n', &mut line)
                .map_err(|e| {
                    if is_timeout(&e, started.elapsed(), self.limit) {
                        "clickhouse timed out".to_string()
                    } else {
                        "clickhouse unreachable".to_string()
                    }
                })?;
            if n == 0 {
                break;
            }
            if n > MAX_BODY && !line.ends_with(b"\n") {
                return Err("clickhouse sample row too large".into());
            }
            if line.iter().all(u8::is_ascii_whitespace) {
                continue;
            }
            let row: Vec<Option<String>> = serde_json::from_slice(&line)
                .map_err(|_| "clickhouse reply was not JSON".to_string())?;
            let cost = row
                .iter()
                .map(|v| v.as_ref().map_or(1, |v| (v.len() as u64).max(1)))
                .sum::<u64>();
            // a row is kept whole or not at all: one that would pass the budget ends the read
            if charged.saturating_add(cost) > max_bytes {
                s.stopped = Some("bytes");
                break;
            }
            charged += cost;
            s.bytes += row.iter().flatten().map(|v| v.len() as u64).sum::<u64>();
            s.rows.push(row);
        }
        if s.stopped.is_none() {
            if started.elapsed().as_millis() >= u128::from(max_ms) {
                s.stopped = Some("time");
            } else if s.server_reads.is_some_and(|r| r >= scan) {
                s.stopped = Some("scan");
            }
        }
        Ok(s)
    }

    /// A server message made safe to show: control characters out, the
    /// password (if any) redacted, length bounded.
    fn scrub(&self, msg: &str) -> String {
        let mut m: String = msg.chars().filter(|c| !c.is_control()).take(160).collect();
        if let Some(p) = self.password.as_deref().filter(|p| !p.is_empty()) {
            m = m.replace(p, "***");
        }
        m
    }

    /// Up to `max_tables + 1` tables (the extra row tells the caller the list
    /// was cut) with their columns and keys.
    pub fn introspect_all(&self, max_tables: usize) -> Result<Vec<TableSchema>, String> {
        self.introspect(max_tables, None)
    }

    /// One table (or view) by name.
    pub fn introspect_table(&self, name: &str) -> Result<TableSchema, String> {
        self.introspect(1, Some(name))?
            .into_iter()
            .next()
            .ok_or_else(|| format!("no table named {} in the database", self.scrub(name)))
    }

    fn introspect(
        &self,
        max_tables: usize,
        only: Option<&str>,
    ) -> Result<Vec<TableSchema>, String> {
        let n = (max_tables + 1).to_string();
        let mut params = vec![("db", self.database.as_str()), ("n", n.as_str())];
        let filter = match only {
            Some(name) => {
                params.push(("only", name));
                " AND name = {only:String}"
            }
            None => "",
        };
        let tables = self.query(
            &format!(
                "SELECT name, engine, sorting_key, primary_key, partition_key, total_rows, \
                        as_select, dependencies_table \
                 FROM system.tables WHERE database = {{db:String}} AND NOT is_temporary \
                   AND NOT startsWith(name, '.inner'){filter} \
                 ORDER BY name LIMIT {{n:UInt32}}"
            ),
            &params,
        )?;
        let columns = self.query(
            &format!(
                "SELECT table, name, type, is_in_primary_key FROM system.columns \
                 WHERE database = {{db:String}} AND table IN \
                   (SELECT name FROM system.tables WHERE database = {{db:String}} AND NOT is_temporary \
                      AND NOT startsWith(name, '.inner'){filter} ORDER BY name LIMIT {{n:UInt32}}) \
                 ORDER BY table, position"
            ),
            &params,
        )?;
        // a user may see the tables but not this catalog: the indexes are then unknown, never none
        let (skips, skips_unknown) = match self.query_failed(
            "SELECT table, name, type, expr, granularity FROM system.data_skipping_indices \
             WHERE database = {db:String} ORDER BY table, name LIMIT 100000",
            &params,
        ) {
            Ok(rows) => (rows, false),
            Err(e) if e.exception.as_deref() == Some("497") => (Vec::new(), true),
            Err(e) => return Err(e.msg),
        };
        let mut out: Vec<TableSchema> = tables
            .iter()
            .take(max_tables + 1)
            .map(|t| TableSchema {
                name: str_field(t, "name"),
                engine: str_field(t, "engine"),
                columns: Vec::new(),
                sorting_key: split_key(&str_field(t, "sorting_key")),
                primary_key: split_key(&str_field(t, "primary_key")),
                partition_key: str_field(t, "partition_key"),
                row_count_estimate: u64_field(t, "total_rows"),
                as_select: str_field(t, "as_select"),
                dependents: str_array(t, "dependencies_table"),
                skip_indexes: Vec::new(),
                skip_indexes_unknown: skips_unknown,
            })
            .collect();
        for s in &skips {
            let table = str_field(s, "table");
            if let Some(t) = out.iter_mut().find(|t| t.name == table) {
                t.skip_indexes.push(SkipIndex {
                    name: str_field(s, "name"),
                    expr: str_field(s, "expr"),
                    kind: str_field(s, "type"),
                    granularity: u64_field(s, "granularity"),
                });
            }
        }
        for c in &columns {
            let table = str_field(c, "table");
            let Some(t) = out.iter_mut().find(|t| t.name == table) else {
                continue;
            };
            let (ch_type, is_nullable, is_low_cardinality) = unwrap_type(&str_field(c, "type"));
            t.columns.push(ColumnInfo {
                name: str_field(c, "name"),
                ch_type,
                is_nullable,
                is_low_cardinality,
                in_primary_key: u64_field(c, "is_in_primary_key") != 0,
            });
        }
        Ok(out)
    }
}

// ---------------------------------------------------------------------------
// Row import
// ---------------------------------------------------------------------------

use aikoql_kernel::{
    ExtensionMap, KnowledgeObject, Lifecycle, LifecycleState, Metadata, Origin, PropertyMap,
    SecurityDescriptor, Value, KOID,
};
use std::collections::BTreeMap;

/// Largest import reply read in total; each row is also bounded by `MAX_BODY`.
pub const MAX_IMPORT_BYTES: u64 = 256 * 1024 * 1024;

/// The part of `ty` inside `Name( ... )`.
fn type_args<'a>(ty: &'a str, name: &str) -> Option<&'a str> {
    ty.trim()
        .strip_prefix(name)?
        .strip_prefix('(')?
        .strip_suffix(')')
}

/// `name Type` -> (Some(name), Type); a bare type (even `Decimal(10, 5)`) -> (None, type).
fn tuple_part(part: &str) -> (Option<&str>, &str) {
    match part.split_once(' ') {
        Some((head, rest))
            if !head.is_empty()
                && !head.contains('(')
                && head.chars().all(|c| c.is_alphanumeric() || c == '_') =>
        {
            (Some(head), rest.trim())
        }
        _ => (None, part.trim()),
    }
}

/// A string cell: integers beyond what a 64-bit signed holds, big decimals and
/// non-finite floats stay exact text rather than being rounded or lost.
fn string_cell(s: &str, base: &str) -> Value {
    if base.starts_with("Int") || base.starts_with("UInt") {
        return s
            .parse::<i64>()
            .map_or_else(|_| Value::Text(s.to_string()), Value::Int);
    }
    if base.starts_with("Float") {
        return match s.parse::<f64>() {
            Ok(f) if f.is_finite() && !s.eq_ignore_ascii_case("nan") => Value::Float(f),
            _ => Value::Text(s.to_string()),
        };
    }
    if base.starts_with("Decimal") {
        let significant = s
            .chars()
            .filter(char::is_ascii_digit)
            .skip_while(|c| *c == '0')
            .count();
        if significant <= 15 {
            if let Ok(f) = s.parse::<f64>() {
                return Value::Float(f);
            }
        }
    }
    Value::Text(s.to_string())
}

/// A cell as an aikoql value, read by its declared ClickHouse type.
fn value_from_json(v: &serde_json::Value, ch_type: &str) -> Value {
    use serde_json::Value as J;
    let (base, _, _) = unwrap_type(ch_type);
    match v {
        J::Null => Value::Null,
        J::Bool(b) => Value::Bool(*b),
        J::Number(n) => n
            .as_i64()
            .map(Value::Int)
            // a UInt64 above i64::MAX: exact text, not a rounded float
            .or_else(|| n.as_u64().map(|u| Value::Text(u.to_string())))
            .unwrap_or_else(|| Value::Float(n.as_f64().unwrap_or(0.0))),
        J::String(s) => string_cell(s, &base),
        J::Array(items) => {
            if let Some(inner) = type_args(&base, "Array") {
                Value::List(items.iter().map(|i| value_from_json(i, inner)).collect())
            } else if let Some(parts) = type_args(&base, "Tuple") {
                let parts = split_key(parts);
                Value::List(
                    items
                        .iter()
                        .enumerate()
                        .map(|(i, item)| {
                            let ty = parts.get(i).map_or("String", |p| tuple_part(p).1);
                            value_from_json(item, ty)
                        })
                        .collect(),
                )
            } else {
                Value::List(items.iter().map(|i| value_from_json(i, "String")).collect())
            }
        }
        J::Object(m) => {
            let value_type = type_args(&base, "Map")
                .and_then(|kv| split_key(kv).into_iter().nth(1))
                .unwrap_or_else(|| "String".to_string());
            let named: BTreeMap<String, String> = type_args(&base, "Tuple")
                .map(|parts| {
                    split_key(parts)
                        .iter()
                        .filter_map(|p| match tuple_part(p) {
                            (Some(n), t) => Some((n.to_string(), t.to_string())),
                            _ => None,
                        })
                        .collect()
                })
                .unwrap_or_default();
            Value::Map(
                m.iter()
                    .map(|(k, item)| {
                        let ty = named.get(k).unwrap_or(&value_type);
                        (k.clone(), value_from_json(item, ty))
                    })
                    .collect(),
            )
        }
    }
}

/// A deterministic 128-bit identity for one row of a table: two independent
/// FNV-1a passes, so a collision needs ~2^64 rows, not ~2^32.
fn row_koid(table: &str, identity: &str) -> KOID {
    fn fnv(seed: u64, parts: [&[u8]; 3]) -> u64 {
        let mut h = seed;
        for p in parts {
            for b in p {
                h ^= u64::from(*b);
                h = h.wrapping_mul(0x0000_0100_0000_01b3);
            }
        }
        h
    }
    let parts = [table.as_bytes(), &[0u8][..], identity.as_bytes()];
    let (hi, lo) = (
        fnv(0xcbf2_9ce4_8422_2325, parts),
        fnv(0x84222325_cbf29ce4, parts),
    );
    let mut koid = [0u8; 16];
    koid[..8].copy_from_slice(&hi.to_be_bytes());
    koid[8..].copy_from_slice(&lo.to_be_bytes());
    KOID(koid)
}

/// A column name as a quoted ClickHouse identifier.
/// A value as a query parameter carries it: the server reads parameters in its escaped text format,
/// so a backslash or a control character must be escaped to arrive as itself.
fn param_text(v: &str) -> String {
    let mut out = String::with_capacity(v.len());
    for ch in v.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\t' => out.push_str("\\t"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\0' => out.push_str("\\0"),
            c => out.push(c),
        }
    }
    out
}

fn quote_ident(name: &str) -> String {
    format!("`{}`", name.replace('\\', "\\\\").replace('`', "``"))
}

/// The engines whose logical rows are the latest versions: read them `FINAL`.
fn reads_final(engine: &str) -> bool {
    engine.contains("Replacing") || engine.contains("Collapsing")
}

/// The import statement for a table: `limit` rows at most (one more is asked
/// for, to learn whether the table had more), in sorting-key order so a cut is
/// repeatable. The table is bound as an `Identifier` parameter.
fn import_sql(t: &TableSchema, limit: u64) -> String {
    let cols: Vec<String> = t.columns.iter().map(|c| quote_ident(&c.name)).collect();
    let mut sql = format!(
        "SELECT {} FROM {{db:Identifier}}.{{t:Identifier}}",
        cols.join(", ")
    );
    if reads_final(&t.engine) {
        sql.push_str(" FINAL");
    }
    if !t.sorting_key.is_empty() {
        sql.push_str(&format!(" ORDER BY {}", t.sorting_key.join(", ")));
    }
    sql.push_str(&format!(" LIMIT {}", limit.saturating_add(1)));
    sql
}

/// Content-keyed rows get an occurrence suffix so identical source rows stay
/// individually addressable instead of collapsing to one KOID.
fn content_identity(content: String, seen: &mut HashMap<String, usize>) -> String {
    let n = seen.entry(content.clone()).or_insert(0);
    *n += 1;
    if *n == 1 {
        content
    } else {
        format!("{content}\u{1f}{}", *n)
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_parameter_arrives_as_itself() {
        assert_eq!(param_text("plain 'x'"), "plain 'x'");
        assert_eq!(param_text("a\\b\tc\nd\re\0"), "a\\\\b\\tc\\nd\\re\\0");
    }

    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};
    use std::time::Instant;

    struct Reply {
        status: u16,
        body: Vec<u8>,
        before: Duration,
        /// (bytes per chunk, pause) to drip the body slowly.
        drip: Option<(usize, Duration)>,
        location: Option<String>,
        /// Sent as `X-ClickHouse-Exception-Code`, as the server does with an error.
        code: Option<u16>,
    }

    impl Reply {
        fn ok(body: &str) -> Self {
            Reply {
                status: 200,
                body: body.as_bytes().to_vec(),
                before: Duration::ZERO,
                drip: None,
                location: None,
                code: None,
            }
        }
        fn raw(status: u16, body: Vec<u8>) -> Self {
            Reply {
                status,
                body,
                before: Duration::ZERO,
                drip: None,
                location: None,
                code: None,
            }
        }
    }

    /// Routes by SQL text: `version()`, `system.tables`, `system.columns`.
    type Router = Box<dyn Fn(&str) -> Reply + Send>;

    fn serve(router: Router) -> (String, Arc<Mutex<Vec<String>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let url = format!("http://{}", listener.local_addr().expect("addr"));
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = seen.clone();
        std::thread::spawn(move || {
            for conn in listener.incoming() {
                let Ok(mut s) = conn else { continue };
                let mut buf = Vec::new();
                let mut chunk = [0u8; 4096];
                let end = loop {
                    let Ok(n) = s.read(&mut chunk) else {
                        break None;
                    };
                    if n == 0 {
                        break None;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                    if let Some(p) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        break Some(p + 4);
                    }
                };
                let Some(end) = end else { continue };
                let head = String::from_utf8_lossy(&buf[..end]).to_string();
                let want = head
                    .lines()
                    .find_map(|l| {
                        l.to_ascii_lowercase()
                            .strip_prefix("content-length:")
                            .map(|v| v.trim().parse::<usize>().unwrap_or(0))
                    })
                    .unwrap_or(0);
                while buf.len() < end + want {
                    let Ok(n) = s.read(&mut chunk) else { break };
                    if n == 0 {
                        break;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                }
                let request = String::from_utf8_lossy(&buf).to_string();
                let sql = String::from_utf8_lossy(&buf[end..]).to_string();
                log.lock().unwrap().push(request); // justified: Mutex poison is unrecoverable
                let r = router(&sql);
                std::thread::sleep(r.before);
                let mut head = format!(
                    "HTTP/1.1 {} X\r\nContent-Length: {}\r\nConnection: close\r\n",
                    r.status,
                    r.body.len()
                );
                if let Some(l) = &r.location {
                    head.push_str(&format!("Location: {l}\r\n"));
                }
                if let Some(c) = r.code {
                    head.push_str(&format!("X-ClickHouse-Exception-Code: {c}\r\n"));
                }
                head.push_str("\r\n");
                let _ = s.write_all(head.as_bytes());
                match r.drip {
                    None => {
                        let _ = s.write_all(&r.body);
                    }
                    Some((n, pause)) => {
                        for c in r.body.chunks(n) {
                            if s.write_all(c).is_err() {
                                break;
                            }
                            let _ = s.flush();
                            std::thread::sleep(pause);
                        }
                    }
                }
            }
        });
        (url, seen)
    }

    fn rows(lines: &[&str]) -> String {
        lines.join("\n") + "\n"
    }

    fn happy() -> Router {
        Box::new(|sql| {
            if sql.contains("version()") {
                Reply::ok(&rows(&[r#"{"version()":"24.8.4.13"}"#]))
            } else if sql.contains("system.tables") && !sql.contains("system.columns") {
                Reply::ok(&rows(&[
                    r#"{"name":"events","engine":"MergeTree","sorting_key":"toDate(ts), user_id","primary_key":"toDate(ts)","partition_key":"toYYYYMM(ts)","total_rows":"1234","as_select":"","dependencies_table":["daily"]}"#,
                    r#"{"name":"users","engine":"MergeTree","sorting_key":"id","primary_key":"id","partition_key":"","total_rows":null}"#,
                    r#"{"name":"daily","engine":"MaterializedView","sorting_key":"","primary_key":"","partition_key":"","total_rows":null,"as_select":"SELECT toDate(ts) AS d FROM events","dependencies_table":[]}"#,
                ]))
            } else if sql.contains("system.data_skipping_indices") {
                Reply::ok(&rows(&[
                    r#"{"table":"events","name":"idx_note","type":"bloom_filter","expr":"note","granularity":"4"}"#,
                ]))
            } else if sql.contains("system.columns") {
                Reply::ok(&rows(&[
                    r#"{"table":"events","name":"ts","type":"DateTime","is_in_primary_key":1}"#,
                    r#"{"table":"events","name":"user_id","type":"UInt64","is_in_primary_key":0}"#,
                    r#"{"table":"events","name":"note","type":"Nullable(String)","is_in_primary_key":0}"#,
                    r#"{"table":"events","name":"kind","type":"LowCardinality(String)","is_in_primary_key":0}"#,
                    r#"{"table":"events","name":"tag","type":"LowCardinality(Nullable(String))","is_in_primary_key":0}"#,
                    r#"{"table":"users","name":"id","type":"UInt64","is_in_primary_key":1}"#,
                ]))
            } else {
                Reply::raw(400, b"unexpected query".to_vec())
            }
        })
    }

    fn connect(url: &str) -> Result<ClickHouseConnector, String> {
        ClickHouseConnector::connect_with_timeout(url, "analytics", Some(3_000))
    }

    /// A server that refuses the sample statement itself, as `refuse` says; every catalog query is answered.
    fn refusing(refuse: fn() -> Reply) -> Router {
        let catalog = happy();
        Box::new(move |sql| {
            if sql.contains("system.") || sql.contains("version()") {
                catalog(sql)
            } else {
                refuse()
            }
        })
    }

    #[test]
    fn a_refused_sample_is_not_permitted_and_only_the_code_says_so() {
        // the reply of a 24.8 server to a user holding SHOW but not SELECT on the table
        let (url, _) = serve(refusing(|| {
            Reply {
            code: Some(497),
            ..Reply::raw(500, b"Code: 497. DB::Exception: peek: Not enough privileges. To execute this query, it's necessary to have the grant SELECT(name) ON d.t. (ACCESS_DENIED) (version 24.8.14.39 (official build))".to_vec())
        }
        }));
        let c = connect(&url).unwrap();
        let e = c
            .sample_rows("events", &["note"], &[], 10, 64, 1 << 20, 1_000)
            .unwrap_err();
        assert_eq!(e, NOT_PERMITTED);
        // text that reads like a refusal, under another code, is an ordinary failure
        let (url, _) = serve(refusing(|| Reply {
            code: Some(60),
            ..Reply::raw(500, b"not permitted".to_vec())
        }));
        let e = connect(&url)
            .unwrap()
            .sample_rows("events", &["note"], &[], 10, 64, 1 << 20, 1_000)
            .unwrap_err();
        assert_ne!(e, NOT_PERMITTED);
        assert!(e.starts_with("clickhouse returned HTTP 500"), "{e}");
        // a refused catalog query keeps the server's text (cut to 160 characters), not the marker
        let (url, _) = serve(Box::new(|sql| {
            if sql.contains("system.columns") {
                Reply {
                    code: Some(497),
                    ..Reply::raw(500, b"Code: 497. DB::Exception: peek: Not enough privileges. To execute this query, it's necessary to have the grant SELECT(name) ON system.columns.".to_vec())
                }
            } else {
                happy()(sql)
            }
        }));
        let e = connect(&url).unwrap().introspect_all(100).unwrap_err();
        assert!(e.contains("Not enough privileges"), "{e}");
    }

    #[test]
    fn refused_skip_indexes_are_unknown_and_the_rest_is_still_discovered() {
        // a user with SHOW on the tables but no SELECT on system.data_skipping_indices
        let deny = |code: u16| -> Router {
            Box::new(move |sql| {
                if sql.contains("system.data_skipping_indices") {
                    Reply {
                        code: Some(code),
                        ..Reply::raw(500, b"Code: 497. DB::Exception: peek: Not enough privileges. (ACCESS_DENIED)".to_vec())
                    }
                } else {
                    happy()(sql)
                }
            })
        };
        let (url, _) = serve(deny(497));
        let t = connect(&url).unwrap().introspect_all(100).unwrap();
        assert_eq!(t.len(), 3);
        assert!(t
            .iter()
            .all(|t| t.skip_indexes_unknown && t.skip_indexes.is_empty()));
        assert_eq!(
            t.iter().find(|t| t.name == "events").unwrap().columns.len(),
            5
        );
        // any other failure of that query still fails the discovery
        let (url, _) = serve(deny(60));
        assert!(connect(&url).unwrap().introspect_all(100).is_err());
        // and a user who may read them sees them as known
        let (url, _) = serve(happy());
        let t = connect(&url).unwrap().introspect_all(100).unwrap();
        assert!(t.iter().all(|t| !t.skip_indexes_unknown));
    }

    #[test]
    fn introspect_all_parses_system_tables_and_columns() {
        let (url, _) = serve(happy());
        let c = connect(&url).unwrap();
        assert_eq!(c.version(), "24.8.4.13");
        let t = c.introspect_all(100).unwrap();
        assert_eq!(t.len(), 3);
        let ev = t.iter().find(|t| t.name == "events").unwrap();
        assert_eq!(ev.dependents, ["daily"]);
        assert_eq!(
            ev.skip_indexes,
            [SkipIndex {
                name: "idx_note".into(),
                expr: "note".into(),
                kind: "bloom_filter".into(),
                granularity: 4
            }]
        );
        let mv = t.iter().find(|t| t.name == "daily").unwrap();
        assert_eq!(
            (mv.engine.as_str(), mv.as_select.as_str()),
            ("MaterializedView", "SELECT toDate(ts) AS d FROM events")
        );
        assert!(mv.dependents.is_empty() && mv.skip_indexes.is_empty());
        assert_eq!(ev.engine, "MergeTree");
        assert_eq!(
            ev.sorting_key,
            ["toDate(ts)", "user_id"],
            "top-level comma split keeps function calls whole"
        );
        assert_eq!(ev.primary_key, ["toDate(ts)"]);
        assert_eq!(ev.partition_key, "toYYYYMM(ts)");
        assert_eq!(ev.row_count_estimate, 1234);
        let col = |n: &str| ev.columns.iter().find(|c| c.name == n).unwrap();
        assert!(col("ts").in_primary_key && !col("user_id").in_primary_key);
        assert_eq!(
            (
                col("note").ch_type.as_str(),
                col("note").is_nullable,
                col("note").is_low_cardinality
            ),
            ("String", true, false)
        );
        assert_eq!(
            (
                col("kind").ch_type.as_str(),
                col("kind").is_nullable,
                col("kind").is_low_cardinality
            ),
            ("String", false, true)
        );
        assert_eq!(
            (col("tag").is_nullable, col("tag").is_low_cardinality),
            (true, true)
        );
        assert_eq!(
            t.iter()
                .find(|t| t.name == "users")
                .unwrap()
                .row_count_estimate,
            0,
            "NULL total_rows is 0"
        );
    }

    #[test]
    fn requests_are_readonly_parameterised_and_credentials_travel_in_headers() {
        let hostile = "x' OR 1=1; DROP TABLE t --";
        let (url, seen) = serve(happy());
        let with_creds = url.replace("http://", "http://alice:s3cr3t-pw@");
        let c =
            ClickHouseConnector::connect_with_timeout(&with_creds, hostile, Some(3_000)).unwrap();
        c.introspect_all(10).unwrap();
        let seen = seen.lock().unwrap();
        assert!(seen.len() >= 3);
        for req in seen.iter() {
            let line = req.lines().next().unwrap();
            assert!(line.contains("readonly=1"), "{line}");
            assert!(
                !line.contains("s3cr3t-pw") && !line.contains("alice"),
                "credentials leaked into the URL: {line}"
            );
            let lower = req.to_ascii_lowercase();
            assert!(
                lower.contains("x-clickhouse-user: alice")
                    && lower.contains("x-clickhouse-key: s3cr3t-pw"),
                "{req}"
            );
            let body = req.split("\r\n\r\n").nth(1).unwrap_or("");
            assert!(
                !body.contains("DROP TABLE") && !body.contains("1=1"),
                "user text reached the SQL: {body}"
            );
            for verb in [
                "INSERT", "CREATE", "DROP", "ALTER", "TRUNCATE", "DELETE", "OPTIMIZE",
            ] {
                assert!(
                    !body.to_ascii_uppercase().contains(verb),
                    "write verb {verb} in: {body}"
                );
            }
        }
        assert!(
            seen.iter()
                .skip(1)
                .all(|r| r.lines().next().unwrap().contains("param_db=x%27")),
            "the database name must travel as an encoded parameter: {:?}",
            seen.iter()
                .map(|r| r.lines().next().unwrap().to_string())
                .collect::<Vec<_>>()
        );
    }

    /// A host that never answers the connect is unreachable, not "timed out" (that is a server that accepted and then stalled). Windows reports a refused connection only
    /// after ~2 s, past a 1 s connect limit, which made a refusal read as a timeout there; a blackholed address shows the same on every OS.
    #[test]
    fn a_connect_that_never_completes_is_unreachable() {
        let started = std::time::Instant::now();
        let e =
            ClickHouseConnector::connect_with_timeout("http://10.255.255.1:8123", "d", Some(500))
                .err()
                .unwrap();
        assert!(
            e.contains("unreachable"),
            "{e} after {:?}",
            started.elapsed()
        );
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "the connect limit holds"
        );
    }

    #[test]
    fn errors_never_contain_the_password_or_the_host() {
        let (url, _) = serve(Box::new(|_| Reply::raw(500, b"Code: 999. boom".to_vec())));
        let with_creds = url.replace("http://", "http://alice:s3cr3t-pw@");
        let e = ClickHouseConnector::connect_with_timeout(&with_creds, "d", Some(2_000))
            .err()
            .unwrap();
        assert!(!e.contains("s3cr3t-pw") && !e.contains("127.0.0.1"), "{e}");
        assert!(e.contains("500"), "{e}");
        let dead = {
            let l = TcpListener::bind("127.0.0.1:0").unwrap();
            format!("http://alice:s3cr3t-pw@{}", l.local_addr().unwrap())
        };
        let e = ClickHouseConnector::connect_with_timeout(&dead, "d", Some(1_000))
            .err()
            .unwrap();
        assert!(!e.contains("s3cr3t-pw") && !e.contains("127.0.0.1"), "{e}");
        assert!(e.to_lowercase().contains("unreachable"), "{e}");
    }

    #[test]
    fn hostile_replies_are_short_errors_or_bounded_results_never_a_panic() {
        let routes: Vec<(&str, Vec<u8>)> = vec![
            ("empty", Vec::new()),
            ("truncated json", br#"{"name":"events","eng"#.to_vec()),
            ("not json", b"<html>nope</html>".to_vec()),
            ("non-utf8", vec![0xff, 0xfe, 0x00, b'\n', 0x80]),
            ("deep nesting", format!("{}1{}\n", "[".repeat(50_000), "]".repeat(50_000)).into_bytes()),
            ("huge number", br#"{"name":"t","engine":"MergeTree","sorting_key":"","primary_key":"","partition_key":"","total_rows":"99999999999999999999999999"}"#.to_vec()),
            ("wrong types", br#"{"name":5,"engine":null,"sorting_key":[],"total_rows":{"a":1}}"#.to_vec()),
            ("nul in names", b"{\"name\":\"a\\u0000b\",\"engine\":\"E\",\"sorting_key\":\"\",\"primary_key\":\"\",\"partition_key\":\"\",\"total_rows\":\"1\"}\n".to_vec()),
        ];
        for (what, body) in routes {
            let b = body.clone();
            let (url, _) = serve(Box::new(move |sql| {
                if sql.contains("version()") {
                    Reply::ok(&rows(&[r#"{"version()":"24.8"}"#]))
                } else {
                    Reply::raw(200, b.clone())
                }
            }));
            let started = Instant::now();
            if let Ok(c) = connect(&url) {
                let _ = c.introspect_all(50); // Ok(bounded) or Err(short); must not panic
            }
            assert!(
                started.elapsed() < Duration::from_secs(5),
                "{what}: took {:?}",
                started.elapsed()
            );
        }
    }

    #[test]
    fn oversized_bodies_are_rejected() {
        let big = vec![b'x'; MAX_BODY + 10];
        let (url, _) = serve(Box::new(move |sql| {
            if sql.contains("version()") {
                Reply::ok(&rows(&[r#"{"version()":"24.8"}"#]))
            } else {
                Reply::raw(200, big.clone())
            }
        }));
        let c = connect(&url).unwrap();
        let e = c.introspect_all(10).expect_err("too large");
        assert!(e.contains("too large"), "{e}");
    }

    #[test]
    fn thousands_of_tables_are_capped_by_max_tables() {
        let (url, seen) = serve(Box::new(|sql| {
            if sql.contains("version()") {
                Reply::ok(&rows(&[r#"{"version()":"24.8"}"#]))
            } else if sql.contains("system.columns") {
                Reply::ok("")
            } else {
                let lines: Vec<String> = (0..5_000)
                    .map(|i| format!(r#"{{"name":"t{i}","engine":"Log","sorting_key":"","primary_key":"","partition_key":"","total_rows":"1"}}"#))
                    .collect();
                Reply::ok(&(lines.join("\n") + "\n"))
            }
        }));
        let c = connect(&url).unwrap();
        let t = c.introspect_all(100).unwrap();
        assert!(t.len() <= 101, "got {}", t.len());
        let all = seen.lock().unwrap().join("\n");
        assert!(
            all.contains("LIMIT"),
            "the cap must also be sent to the server"
        );
    }

    #[test]
    fn a_slow_drip_body_times_out_instead_of_hanging() {
        let (url, _) = serve(Box::new(|sql| {
            if sql.contains("version()") {
                Reply::ok(&rows(&[r#"{"version()":"24.8"}"#]))
            } else {
                Reply {
                    status: 200,
                    body: vec![b'x'; 200],
                    before: Duration::ZERO,
                    drip: Some((1, Duration::from_millis(100))),
                    location: None,
                    code: None,
                }
            }
        }));
        let c = ClickHouseConnector::connect_with_timeout(&url, "d", Some(1_000)).unwrap();
        let t = Instant::now();
        let e = c.introspect_all(10).expect_err("timeout");
        assert!(t.elapsed() < Duration::from_secs(4), "{:?}", t.elapsed());
        assert!(e.contains("timed out"), "{e}");
    }

    #[test]
    fn redirects_auth_failures_and_server_errors_are_reported_not_followed() {
        for (status, want) in [
            (401u16, "401"),
            (403, "403"),
            (500, "500"),
            (302, "redirect"),
        ] {
            let (url, seen) = serve(Box::new(move |_| {
                let mut r = Reply::raw(status, b"nope".to_vec());
                if status == 302 {
                    r.location = Some("http://127.0.0.1:1/elsewhere".into());
                }
                r
            }));
            let e = connect(&url).err().unwrap_or_default();
            assert!(e.contains(want), "{status}: {e}");
            assert_eq!(
                seen.lock().unwrap().len(),
                1,
                "{status}: must not retry or follow"
            );
        }
    }

    #[derive(Debug)]
    struct Wrapped(std::io::Error);
    impl std::fmt::Display for Wrapped {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            write!(f, "wrapped")
        }
    }
    impl std::error::Error for Wrapped {
        fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
            Some(&self.0)
        }
    }

    #[test]
    fn a_refusal_is_never_a_timeout_however_long_it_took() {
        use std::io::{Error, ErrorKind};
        let (slow, quick, limit) = (
            Duration::from_secs(3),
            Duration::from_millis(5),
            Duration::from_secs(1),
        );
        // Windows reports a refused connection only after ~2s: still "unreachable"
        for kind in [
            ErrorKind::ConnectionRefused,
            ErrorKind::ConnectionReset,
            ErrorKind::AddrNotAvailable,
        ] {
            assert!(
                !is_timeout(&Wrapped(Error::from(kind)), slow, limit),
                "{kind:?} after {slow:?}"
            );
        }
        // the timeout kinds are timeouts at any speed (Unix: WouldBlock, Windows: TimedOut)
        for kind in [ErrorKind::TimedOut, ErrorKind::WouldBlock] {
            assert!(
                is_timeout(&Wrapped(Error::from(kind)), quick, limit),
                "{kind:?}"
            );
        }
        // no I/O error to read: only then does using up the whole budget mean a timeout
        let opaque = std::fmt::Error;
        assert!(is_timeout(&opaque, slow, limit));
        assert!(!is_timeout(&opaque, quick, limit));
    }

    fn j(s: &str) -> serde_json::Value {
        serde_json::from_str(s).unwrap()
    }

    #[test]
    fn cells_are_read_by_their_declared_type_without_losing_a_digit() {
        use std::collections::BTreeMap;
        let t = |s: &str| Value::Text(s.to_string());
        for (json, ty, want) in [
            (r#""5""#, "UInt64", Value::Int(5)),
            (
                r#""18446744073709551615""#,
                "UInt64",
                t("18446744073709551615"),
            ),
            (r#""-9223372036854775808""#, "Int64", Value::Int(i64::MIN)),
            (
                r#""170141183460469231731687303715884105727""#,
                "Int128",
                t("170141183460469231731687303715884105727"),
            ),
            ("7", "UInt8", Value::Int(7)),
            ("-7", "Int32", Value::Int(-7)),
            ("0.1", "Float64", Value::Float(0.1)),
            (r#""nan""#, "Float32", t("nan")),
            (r#""-inf""#, "Float64", t("-inf")),
            ("null", "String", Value::Null),
            ("true", "Bool", Value::Bool(true)),
            (r#""12345.67000""#, "Decimal(10, 5)", Value::Float(12345.67)),
            (
                r#""123456789012345678901234.5""#,
                "Decimal(38, 1)",
                t("123456789012345678901234.5"),
            ),
            (r#""h\u00e9llo \u2713""#, "String", t("héllo ✓")),
            (
                r#""2026-01-02 03:04:05""#,
                "DateTime",
                t("2026-01-02 03:04:05"),
            ),
            (r#""2026-01-02""#, "Date", t("2026-01-02")),
            (
                r#""123e4567-e89b-12d3-a456-426614174000""#,
                "UUID",
                t("123e4567-e89b-12d3-a456-426614174000"),
            ),
            (
                r#"["1","2"]"#,
                "Array(UInt64)",
                Value::List(vec![Value::Int(1), Value::Int(2)]),
            ),
            (
                r#"["a",null]"#,
                "Array(Nullable(String))",
                Value::List(vec![t("a"), Value::Null]),
            ),
            (
                r#"{"a":1}"#,
                "Map(String, UInt8)",
                Value::Map(BTreeMap::from([("a".to_string(), Value::Int(1))])),
            ),
            (
                r#"[1,"x"]"#,
                "Tuple(UInt8, String)",
                Value::List(vec![Value::Int(1), t("x")]),
            ),
            (
                r#"{"a":1,"b":"x"}"#,
                "Tuple(a UInt8, b String)",
                Value::Map(BTreeMap::from([
                    ("a".to_string(), Value::Int(1)),
                    ("b".to_string(), t("x")),
                ])),
            ),
            (
                r#"[["1"],["2","3"]]"#,
                "Array(Array(UInt64))",
                Value::List(vec![
                    Value::List(vec![Value::Int(1)]),
                    Value::List(vec![Value::Int(2), Value::Int(3)]),
                ]),
            ),
        ] {
            assert_eq!(value_from_json(&j(json), ty), want, "{json} as {ty}");
        }
    }

    #[test]
    fn a_row_identity_is_deterministic_wide_and_content_sensitive() {
        let a = row_koid("events", r#"{"id":"1","kind":"x"}"#);
        assert_eq!(a, row_koid("events", r#"{"id":"1","kind":"x"}"#));
        assert_ne!(a, row_koid("events", r#"{"id":"1","kind":"y"}"#));
        assert_ne!(
            a,
            row_koid("other", r#"{"id":"1","kind":"x"}"#),
            "the table is part of identity"
        );
        assert_ne!(
            a.0[8..],
            [0u8; 8],
            "128 bits are used, not 64 padded with zeros"
        );
    }

    fn table(engine: &str, sorting: &[&str], cols: &[&str]) -> TableSchema {
        TableSchema {
            name: "t".into(),
            engine: engine.into(),
            columns: cols
                .iter()
                .map(|c| ColumnInfo {
                    name: c.to_string(),
                    ch_type: "String".into(),
                    is_nullable: false,
                    is_low_cardinality: false,
                    in_primary_key: false,
                })
                .collect(),
            sorting_key: sorting.iter().map(|s| s.to_string()).collect(),
            primary_key: Vec::new(),
            partition_key: String::new(),
            row_count_estimate: 0,
            as_select: String::new(),
            dependents: Vec::new(),
            skip_indexes: Vec::new(),
            skip_indexes_unknown: false,
        }
    }

    #[test]
    fn the_import_statement_is_bounded_ordered_and_quotes_every_identifier() {
        let sql = import_sql(
            &table("MergeTree", &["toDate(ts)", "id"], &["id", "a`b", "x\\y"]),
            10,
        );
        assert!(sql.contains("FROM {db:Identifier}.{t:Identifier}"), "{sql}");
        assert!(sql.contains("`a``b`") && sql.contains("`x\\\\y`"), "{sql}");
        assert!(sql.contains("ORDER BY toDate(ts), id"), "{sql}");
        assert!(
            sql.ends_with("LIMIT 11"),
            "one extra row proves truncation: {sql}"
        );
        assert!(!sql.contains("FINAL"), "{sql}");
        // the logical rows of a replacing engine are its latest versions
        assert!(import_sql(&table("ReplacingMergeTree", &["id"], &["id"]), 1).contains(" FINAL"));
        assert!(import_sql(&table("CollapsingMergeTree", &["id"], &["id"]), 1).contains(" FINAL"));
        assert!(!import_sql(&table("SummingMergeTree", &["id"], &["id"]), 1).contains("FINAL"));
        // no sorting key: no ORDER BY clause
        assert!(!import_sql(&table("Log", &[], &["id"]), 1).contains("ORDER BY"));
        // the extra-row arithmetic cannot overflow
        assert!(import_sql(&table("Log", &[], &["id"]), u64::MAX).contains("LIMIT"));
    }

    fn import_router(reply: impl Fn() -> Reply + Send + 'static) -> Router {
        Box::new(move |sql| {
            if sql.contains("version()") {
                Reply::ok(&rows(&[r#"{"version()":"24.8"}"#]))
            } else {
                reply()
            }
        })
    }

    fn two_col() -> TableSchema {
        let mut t = table("MergeTree", &["id"], &["id", "label"]);
        t.columns[0].ch_type = "UInt64".into();
        t
    }

    #[test]
    fn import_reads_rows_by_type_and_reports_the_cap() {
        let (url, seen) = serve(import_router(|| {
            Reply::ok(&rows(&[
                r#"{"id":"1","label":"a"}"#,
                r#"{"id":"2","label":"b"}"#,
                r#"{"id":"3","label":"c"}"#,
            ]))
        }));
        let c = ClickHouseConnector::connect_with_timeout(&url, "d", Some(2_000)).unwrap();
        let (objects, cut) = c.import_table_limited(&two_col(), Some("acme"), 2).unwrap();
        assert_eq!(
            (objects.len(), cut),
            (2, true),
            "the extra row proves a cut and is dropped"
        );
        assert_eq!(objects[0].properties["id"], Value::Int(1));
        assert_eq!(objects[0].metadata.type_name, "t");
        assert_eq!(objects[0].metadata.tenant.as_deref(), Some("acme"));
        assert_ne!(objects[0].koid, objects[1].koid);
        let (all, cut) = c.import_table_limited(&two_col(), None, 3).unwrap();
        assert_eq!((all.len(), cut), (3, false));
        assert_eq!(all.len(), 3);

        // identical content-keyed rows must remain individually addressable
        let (url, _) = serve(import_router(|| {
            Reply::ok(&rows(&[
                r#"{"id":"1","label":"same"}"#,
                r#"{"id":"1","label":"same"}"#,
                r#"{"id":"2","label":"other"}"#,
            ]))
        }));
        let c = ClickHouseConnector::connect_with_timeout(&url, "d", Some(2_000)).unwrap();
        let (dup, _) = c.import_table_limited(&two_col(), None, 10).unwrap();
        assert_eq!(dup.len(), 3, "no keyless row may be collapsed");
        let unique: std::collections::HashSet<_> = dup.iter().map(|o| o.koid).collect();
        assert_eq!(unique.len(), 3, "every row gets its own KOID");

        // the request is read-only and binds the table as a parameter, never in the text
        let seen = seen.lock().unwrap();
        let req = seen
            .iter()
            .find(|r| r.contains("param_t="))
            .expect("the import request");
        assert!(
            req.contains("readonly=1") && req.contains("param_db=d"),
            "{req}"
        );
        assert!(req.contains("output_format_json_quote_decimals=1"), "{req}");
    }

    #[test]
    fn an_import_that_cannot_be_read_whole_is_an_error_not_a_smaller_table() {
        for (name, body) in [
            ("garbage", b"{not json}\n".to_vec()),
            (
                "cut mid-row",
                b"{\"id\":\"1\",\"label\":\"a\"}\n{\"id\":\"2\",\"lab".to_vec(),
            ),
            ("not an object", b"[1,2]\n".to_vec()),
        ] {
            let (url, _) = serve(import_router(move || Reply::raw(200, body.clone())));
            let c = ClickHouseConnector::connect_with_timeout(&url, "d", Some(2_000)).unwrap();
            let e = c
                .import_table_limited(&two_col(), None, 10)
                .expect_err(name);
            assert!(e.contains("not JSON"), "{name}: {e}");
        }
        let (url, _) = serve(import_router(|| {
            Reply::raw(500, b"Code: 60. DB::Exception".to_vec())
        }));
        let c = ClickHouseConnector::connect_with_timeout(&url, "d", Some(2_000)).unwrap();
        assert!(c
            .import_table_limited(&two_col(), None, 10)
            .unwrap_err()
            .contains("500"));
    }

    #[test]
    fn a_table_without_columns_is_refused() {
        let (url, _) = serve(import_router(|| Reply::ok("")));
        let c = ClickHouseConnector::connect_with_timeout(&url, "d", Some(2_000)).unwrap();
        let mut t = two_col();
        t.columns.clear();
        assert!(c
            .import_table_limited(&t, None, 1)
            .unwrap_err()
            .contains("no columns"));
    }

    #[test]
    fn a_slow_import_body_times_out_and_a_giant_row_is_refused() {
        let (url, _) = serve(import_router(|| Reply {
            status: 200,
            body: b"{\"id\":\"1\",\"label\":\""
                .iter()
                .copied()
                .chain(std::iter::repeat_n(b'x', 300))
                .collect(),
            before: Duration::ZERO,
            drip: Some((1, Duration::from_millis(100))),
            location: None,
            code: None,
        }));
        let c = ClickHouseConnector::connect_with_timeout(&url, "d", Some(1_000)).unwrap();
        let started = Instant::now();
        let e = c
            .import_table_limited(&two_col(), None, 10)
            .expect_err("timeout");
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "{:?}",
            started.elapsed()
        );
        assert!(e.contains("timed out"), "{e}");

        let giant = format!(
            "{{\"id\":\"1\",\"label\":\"{}\"}}\n",
            "x".repeat(MAX_BODY + 10)
        );
        let (url, _) = serve(import_router(move || {
            Reply::raw(200, giant.clone().into_bytes())
        }));
        let c = ClickHouseConnector::connect_with_timeout(&url, "d", Some(5_000)).unwrap();
        let e = c
            .import_table_limited(&two_col(), None, 10)
            .expect_err("giant row");
        assert!(e.contains("too large"), "{e}");
    }

    #[test]
    fn import_errors_never_contain_the_password() {
        let (url, _) = serve(import_router(|| {
            Reply::raw(403, b"password s3cr3t-pw is wrong".to_vec())
        }));
        let with_creds = url.replace("http://", "http://alice:s3cr3t-pw@");
        let c = ClickHouseConnector::connect_with_timeout(&with_creds, "d", Some(2_000)).unwrap();
        let e = c.import_table_limited(&two_col(), None, 10).unwrap_err();
        assert!(!e.contains("s3cr3t-pw") && !e.contains("alice"), "{e}");
    }
}
