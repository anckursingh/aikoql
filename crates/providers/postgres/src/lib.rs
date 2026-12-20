//! PostgreSQL Import Connector — cross-db-support milestone 1.
//!
//! Connects to a PostgreSQL database, introspects the schema via
//! `information_schema`, and imports tables as Knowledge Objects.
//!
//! Design:
//! - Table → type_name
//! - Primary key → deterministic KOID (table_name || PK_value)
//! - Non-PK columns → PropertyMap
//! - Foreign keys → RelationshipRef (deferred: import all tables first, then link)
//! - PG types mapped to Aikoql Value types
//!
//! ponytail: synchronous, single-threaded. Batch imports land when throughput
//! matters (>100k rows).

use std::collections::{HashMap, HashSet};

use aikoql_kernel::knowledge::kom::*;
use postgres::{Client, NoTls};

// ---------------------------------------------------------------------------
// PG type → Aikoql Value mapping
// ---------------------------------------------------------------------------

/// A column as discovered from information_schema.
#[derive(Clone, Debug)]
pub struct ColumnInfo {
    pub name: String,
    pub pg_type: String, // e.g. "integer", "text", "boolean"
    pub is_nullable: bool,
    pub is_primary_key: bool,
}

/// Schema for one table.
#[derive(Clone, Debug)]
pub struct TableSchema {
    pub name: String,
    /// Postgres schema (namespace) the table lives in.
    pub schema: String,
    pub columns: Vec<ColumnInfo>,
    pub primary_keys: Vec<String>,
    pub row_count_estimate: i64,
    /// Column groups the table guarantees unique (UNIQUE constraints and full,
    /// plain-column unique indexes; single and composite), in key order.
    pub unique_groups: Vec<Vec<String>>,
    /// Every secondary index except the primary key's.
    pub indexes: Vec<IndexDef>,
    /// CHECK constraints.
    pub checks: Vec<CheckDef>,
}

/// One index. `columns` are the key columns in order; an expression key is
/// its expression text (`lower(email)`).
#[derive(Clone, Debug, PartialEq)]
pub struct IndexDef {
    pub name: String,
    pub columns: Vec<String>,
    pub unique: bool,
    /// btree, hash, gin, gist, brin, ...
    pub method: String,
    /// A partial index's WHERE.
    pub predicate: Option<String>,
    /// Every key is a plain column (no expression).
    pub plain: bool,
}

/// One CHECK constraint: its name and the condition (without `CHECK`).
#[derive(Clone, Debug, PartialEq)]
pub struct CheckDef {
    pub name: String,
    pub expression: String,
}

/// One foreign key as discovered from information_schema.
#[derive(Clone, Debug)]
pub struct ForeignKeyInfo {
    pub constraint_name: String,
    pub child_table: String,
    /// First column pair — kept for single-column callers.
    pub child_column: String,
    pub parent_table: String,
    pub parent_column: String,
    /// Every column pair of the constraint, in key order.
    pub child_columns: Vec<String>,
    pub parent_columns: Vec<String>,
    /// The schemas the child and parent tables live in.
    pub child_schema: String,
    pub parent_schema: String,
}

/// A bounded sample of a few columns, every value as its Postgres text form (`None` is NULL).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Sample {
    pub rows: Vec<Vec<Option<String>>>,
    /// Bytes of the values kept.
    pub bytes: u64,
    /// The budget that ended the read early: `"bytes"` or `"time"`.
    pub stopped: Option<&'static str>,
    /// The rows came in key order (a key was named), not first rows.
    pub ordered: bool,
    /// Tuples the server read for the sample (`pg_stat_xact_user_tables`), when it could still be asked.
    pub server_reads: Option<u64>,
}

/// What a key probe found.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Probe {
    /// How many of the tuples asked about the key holds; `None` when the time ran out first.
    pub found: Option<u64>,
    /// Tuples the server read for the probe (`pg_stat_xact_user_tables`), when it could be asked.
    pub server_reads: Option<u64>,
}

/// The import connector.
pub struct PostgresConnector {
    client: Client,
}

/// The whole error of a sample the server refused for lack of privilege (SQLSTATE 42501); compared by
/// equality, so no table name or server text can pass for it.
pub const NOT_PERMITTED: &str = "not permitted";

impl PostgresConnector {
    /// Connect to a PostgreSQL database.
    /// `conn_str` format: `host=localhost user=postgres dbname=mydb`
    pub fn connect(conn_str: &str) -> Result<Self, String> {
        Self::connect_with_timeout(conn_str, None)
    }

    /// Connect with an optional timeout (CON-005): `connect_timeout` bounds
    /// the TCP handshake, `SET statement_timeout` makes the server abort any
    /// query that stalls past it — a hung query fails the run instead of
    /// hanging the import forever.
    pub fn connect_with_timeout(conn_str: &str, timeout_ms: Option<u64>) -> Result<Self, String> {
        let mut config: postgres::Config = conn_str
            .parse()
            .map_err(|e| format!("PG connection string: {}", e))?;
        if let Some(ms) = timeout_ms {
            config.connect_timeout(std::time::Duration::from_millis(ms));
        }
        let mut client = config
            .connect(NoTls)
            .map_err(|e| format!("PG connection failed: {}", e))?;
        if let Some(ms) = timeout_ms {
            client
                .batch_execute(&format!("SET statement_timeout = {ms}"))
                .map_err(|e| format!("SET statement_timeout: {}", e))?;
        }
        Ok(PostgresConnector { client })
    }

    // ------------------------------------------------------------------
    // Schema discovery
    // ------------------------------------------------------------------

    /// At most `limit` rows of `columns` from `schema.table` (the search path when `schema` is None),
    /// ordered by `order_by` when it names a key, else first rows. Values are cut to `max_chars` in the
    /// statement; a cursor fetches small batches, so at a row that would take the kept rows past
    /// `max_bytes` (each cell charged at least a byte) the server stops too. Every statement runs under
    /// what is left of `max_ms`, so lock waits, planning and the read together stay within it.
    /// Either budget gives a partial sample, not an error.
    #[allow(clippy::too_many_arguments)]
    pub fn sample_rows(
        &mut self,
        schema: Option<&str>,
        table: &str,
        columns: &[&str],
        order_by: &[&str],
        limit: u64,
        max_chars: usize,
        max_bytes: u64,
        max_ms: u64,
    ) -> Result<Sample, String> {
        use postgres::error::SqlState;
        const BATCH: i32 = 64;
        if columns.is_empty() {
            return Err(format!("sample {table}: no columns"));
        }
        let started = std::time::Instant::now();
        let cut = max_chars.min(i32::MAX as usize);
        let cols: Vec<String> = columns
            .iter()
            .map(|c| format!("left(({})::text, {cut})", quote_ident(c)))
            .collect();
        let relation = match schema {
            Some(s) => format!("{}.{}", quote_ident(s), quote_ident(table)),
            None => quote_ident(table),
        };
        let order = if order_by.is_empty() {
            String::new()
        } else {
            let keys: Vec<String> = order_by.iter().map(|k| quote_ident(k)).collect();
            format!(" ORDER BY {}", keys.join(", "))
        };
        let sql = format!(
            "SELECT {} FROM {relation}{order} LIMIT {}",
            cols.join(", "),
            limit.min(i64::MAX as u64)
        );
        let fail = |e: postgres::Error| {
            if e.code() == Some(&SqlState::INSUFFICIENT_PRIVILEGE) {
                NOT_PERMITTED.to_string()
            } else {
                format!("sample {table}: {e}")
            }
        };
        let mut tx = self.client.transaction().map_err(fail)?;
        // 0 would mean no limit at all; text forms pinned so the same rows sample identically anywhere
        tx.batch_execute(&format!(
            "SET LOCAL statement_timeout = {}; SET LOCAL TimeZone = 'UTC';
             SET LOCAL DateStyle = 'ISO, YMD'; SET LOCAL IntervalStyle = 'postgres'",
            max_ms.clamp(1, i32::MAX as u64)
        ))
        .map_err(fail)?;
        // the timeout can cancel any statement from here on, not only the read: each one is a time stop
        let cancelled = |e: &postgres::Error| e.code() == Some(&SqlState::QUERY_CANCELED);
        let timed_out = || Sample {
            ordered: !order_by.is_empty(),
            stopped: Some("time"),
            ..Default::default()
        };
        // each statement runs under what is left of the budget, so waits add up to it, never past it
        let deadline = started + std::time::Duration::from_millis(max_ms);
        let arm = |tx: &mut postgres::Transaction| -> Result<bool, postgres::Error> {
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            if left.is_zero() {
                return Ok(false);
            }
            let ms = left.as_millis().clamp(1, i32::MAX as u128);
            tx.batch_execute(&format!("SET LOCAL statement_timeout = {ms}"))
                .map(|()| true)
        };
        macro_rules! armed {
            ($tx:expr) => {
                match arm($tx) {
                    Ok(true) => {}
                    Ok(false) => return Ok(timed_out()),
                    Err(e) if cancelled(&e) => return Ok(timed_out()),
                    Err(e) => return Err(fail(e)),
                }
            };
        }
        armed!(&mut tx);
        // only stored rows: a view runs a query of its own and a foreign table calls another server
        let kind: Option<String> = match tx.query_one(
            "SELECT relkind::text FROM pg_catalog.pg_class WHERE oid = to_regclass($1)",
            &[&relation],
        ) {
            Ok(r) => r.get(0),
            Err(e) if cancelled(&e) => return Ok(timed_out()),
            Err(e) => return Err(fail(e)),
        };
        match kind.as_deref() {
            Some("r" | "p" | "m") => {}
            Some(k) => return Err(format!("sample {table}: not a stored table (relkind {k})")),
            None => return Err(format!("sample {table}: no such table")),
        }
        let mut s = Sample {
            ordered: !order_by.is_empty(),
            ..Default::default()
        };
        // the counter can hold earlier, not yet flushed transactions too (Postgres 15+): read the delta
        let counted = |tx: &mut postgres::Transaction| -> Result<Option<i64>, postgres::Error> {
            tx.query_one(
                "SELECT (coalesce(seq_tup_read, 0) + coalesce(idx_tup_fetch, 0))::bigint
                 FROM pg_stat_xact_user_tables WHERE relid = to_regclass($1)",
                &[&relation],
            )
            .map(|r| r.get(0))
        };
        armed!(&mut tx);
        let before = match counted(&mut tx) {
            Ok(n) => n.unwrap_or(0),
            Err(e) if cancelled(&e) => return Ok(timed_out()),
            Err(_) => 0,
        };
        // planning takes the table's lock: a session holding it makes the bind wait out the budget
        armed!(&mut tx);
        let portal = match tx.bind(&sql, &[]) {
            Ok(p) => p,
            Err(e) if cancelled(&e) => return Ok(timed_out()),
            Err(e) => return Err(fail(e)),
        };
        let mut charged = 0u64;
        'read: loop {
            match arm(&mut tx) {
                Ok(true) => {}
                Ok(false) => {
                    s.stopped = Some("time");
                    break;
                }
                Err(e) if cancelled(&e) => {
                    s.stopped = Some("time");
                    return Ok(s);
                }
                Err(e) => return Err(fail(e)),
            }
            let batch = match tx.query_portal(&portal, BATCH) {
                Ok(b) => b,
                Err(e) if cancelled(&e) => {
                    s.stopped = Some("time");
                    // the transaction is aborted: no counters to ask for
                    return Ok(s);
                }
                Err(e) => return Err(fail(e)),
            };
            if batch.is_empty() {
                break;
            }
            for row in &batch {
                let (mut vals, mut len, mut cost) = (Vec::with_capacity(columns.len()), 0u64, 0u64);
                for i in 0..columns.len() {
                    let v: Option<String> = row.try_get(i).map_err(fail)?;
                    let n = v.as_ref().map_or(0, |v| v.len() as u64);
                    len += n;
                    cost += n.max(1);
                    vals.push(v);
                }
                // a row is kept whole or not at all: one that would pass the budget ends the read
                if charged.saturating_add(cost) > max_bytes {
                    s.stopped = Some("bytes");
                    break 'read;
                }
                charged += cost;
                s.bytes += len;
                s.rows.push(vals);
            }
            if started.elapsed().as_millis() >= u128::from(max_ms) {
                s.stopped = Some("time");
                break;
            }
        }
        drop(portal);
        s.server_reads = counted(&mut tx)
            .ok()
            .flatten()
            .and_then(|n| u64::try_from(n - before).ok());
        tx.rollback().map_err(fail)?;
        Ok(s)
    }

    /// How many of `tuples` (each a value per column of `key`, as a sample read it back) the key of
    /// `schema.table` holds, as Postgres compares them: each value is a bound parameter cast to its
    /// key column's own type, so the key's index answers. A value the type cannot hold fails the
    /// probe, since "not found" would be a guess. `statement_timeout` bounds the time; a spent budget
    /// is `found: None`, never a count.
    pub fn count_present(
        &mut self,
        schema: Option<&str>,
        table: &str,
        key: &[&str],
        tuples: &[Vec<String>],
        max_ms: u64,
    ) -> Result<Probe, String> {
        use postgres::error::SqlState;
        use postgres::types::ToSql;
        // Postgres binds at most 65,535 parameters to one statement
        const MAX_PARAMS: usize = 60_000;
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
        let relation = match schema {
            Some(s) => format!("{}.{}", quote_ident(s), quote_ident(table)),
            None => quote_ident(table),
        };
        let fail = |e: postgres::Error| {
            if e.code() == Some(&SqlState::INSUFFICIENT_PRIVILEGE) {
                NOT_PERMITTED.to_string()
            } else {
                format!("probe {table}: {e}")
            }
        };
        let cancelled = |e: &postgres::Error| e.code() == Some(&SqlState::QUERY_CANCELED);
        let mut tx = self.client.transaction().map_err(fail)?;
        // the same text forms the sample was read in, so its text casts back to the same values
        tx.batch_execute(&format!(
            "SET LOCAL statement_timeout = {}; SET LOCAL TimeZone = 'UTC';
             SET LOCAL DateStyle = 'ISO, YMD'; SET LOCAL IntervalStyle = 'postgres'",
            max_ms.clamp(1, i32::MAX as u64)
        ))
        .map_err(fail)?;
        let unknown = Probe {
            found: None,
            server_reads: None,
        };
        // each key column's own type, as Postgres itself spells it
        let mut types = Vec::with_capacity(key.len());
        for k in key {
            let row = match tx.query_opt(
                "SELECT format_type(a.atttypid, a.atttypmod) FROM pg_catalog.pg_attribute a
                 WHERE a.attrelid = to_regclass($1) AND a.attname = $2 AND a.attnum > 0
                   AND NOT a.attisdropped",
                &[&relation, k],
            ) {
                Ok(r) => r,
                Err(e) if cancelled(&e) => return Ok(unknown),
                Err(e) => return Err(fail(e)),
            };
            let ty: String = row
                .ok_or_else(|| format!("probe {table}: no such key column"))?
                .get(0);
            types.push(ty);
        }
        let counted = |tx: &mut postgres::Transaction| -> Option<i64> {
            tx.query_one(
                "SELECT (coalesce(seq_tup_read, 0) + coalesce(idx_tup_fetch, 0))::bigint
                 FROM pg_stat_xact_user_tables WHERE relid = to_regclass($1)",
                &[&relation],
            )
            .ok()
            .and_then(|r| r.get(0))
        };
        let before = counted(&mut tx);
        let per = (MAX_PARAMS / key.len()).max(1);
        let mut found = 0u64;
        for chunk in tuples.chunks(per) {
            let mut n = 0;
            let rows: Vec<String> = chunk
                .iter()
                .map(|_| {
                    let cells: Vec<String> = (0..key.len())
                        .map(|_| {
                            n += 1;
                            format!("${n}::text")
                        })
                        .collect();
                    format!("({})", cells.join(", "))
                })
                .collect();
            let names: Vec<String> = (0..key.len()).map(|i| format!("c{i}")).collect();
            let matches: Vec<String> = key
                .iter()
                .zip(&types)
                .enumerate()
                .map(|(i, (k, ty))| format!("t.{} = CAST(v.c{i} AS {ty})", quote_ident(k)))
                .collect();
            let sql = format!(
                "SELECT count(*) FROM (VALUES {}) AS v({}) WHERE EXISTS (SELECT 1 FROM {relation} AS t WHERE {})",
                rows.join(", "),
                names.join(", "),
                matches.join(" AND ")
            );
            let params: Vec<&(dyn ToSql + Sync)> = chunk
                .iter()
                .flatten()
                .map(|v| v as &(dyn ToSql + Sync))
                .collect();
            match tx.query_one(&sql, &params) {
                Ok(r) => found += u64::try_from(r.get::<_, i64>(0)).unwrap_or(0),
                // the transaction is aborted: no counters to ask for
                Err(e) if cancelled(&e) => return Ok(unknown),
                Err(e) => return Err(fail(e)),
            }
            if started.elapsed().as_millis() >= u128::from(max_ms) {
                return Ok(unknown);
            }
        }
        let server_reads = before
            .zip(counted(&mut tx))
            .and_then(|(b, a)| u64::try_from(a - b).ok());
        tx.rollback().map_err(fail)?;
        Ok(Probe {
            found: Some(found),
            server_reads,
        })
    }

    /// List all user tables (excludes pg_catalog and information_schema).
    pub fn list_tables(&mut self) -> Result<Vec<String>, String> {
        let rows = self
            .client
            .query(
                "SELECT table_name FROM information_schema.tables
                 WHERE table_schema NOT IN ('pg_catalog', 'information_schema')
                 ORDER BY table_name",
                &[],
            )
            .map_err(|e| format!("list tables: {}", e))?;
        Ok(rows.iter().map(|r| r.get(0)).collect())
    }

    /// Every user table and view as (schema, name), by schema then name: tables of one name in
    /// different schemas are different tables.
    pub fn list_qualified_tables(&mut self) -> Result<Vec<(String, String)>, String> {
        let rows = self
            .client
            .query(
                "SELECT table_schema::text, table_name::text FROM information_schema.tables
                 WHERE table_schema NOT IN ('pg_catalog', 'information_schema')
                 ORDER BY table_schema, table_name",
                &[],
            )
            .map_err(|e| format!("list tables: {}", e))?;
        Ok(rows.iter().map(|r| (r.get(0), r.get(1))).collect())
    }

    /// Make this session read-only (`transaction_read_only = on`): the server
    /// then refuses every write, whatever a later bug tries.
    pub fn read_only_session(&mut self) -> Result<(), String> {
        self.client
            .batch_execute("SET SESSION CHARACTERISTICS AS TRANSACTION READ ONLY")
            .map_err(|e| format!("read-only session: {e}"))
    }

    /// Whether the session is read-only (`SHOW transaction_read_only`).
    pub fn is_read_only(&mut self) -> Result<bool, String> {
        let row = self
            .client
            .query_one("SHOW transaction_read_only", &[])
            .map_err(|e| format!("transaction_read_only: {e}"))?;
        Ok(row.get::<_, String>(0) == "on")
    }

    /// Introspect a table: columns, types, primary keys, exact row count.
    pub fn introspect_table(&mut self, table_name: &str) -> Result<TableSchema, String> {
        self.introspect_table_with(table_name, true)
    }

    /// With `exact_count = false` the row count is the planner's estimate
    /// (`pg_class.reltuples`; `-1` if the table was never analyzed) — no scan.
    pub fn introspect_table_with(
        &mut self,
        table_name: &str,
        exact_count: bool,
    ) -> Result<TableSchema, String> {
        let schema = self.table_schema_name(table_name)?;
        self.introspect_in(&schema, table_name, exact_count)
    }

    /// Introspect `schema`.`table_name`: every catalog read names the schema, so a table of the
    /// same name in another schema is never read in its place.
    pub fn introspect_in(
        &mut self,
        schema: &str,
        table_name: &str,
        exact_count: bool,
    ) -> Result<TableSchema, String> {
        let relation = qualified(schema, table_name);
        // Discover columns. format_type adds the typmod so pgvector columns
        // report as "vector(3)" (dims) instead of the bare USER-DEFINED
        // data_type — and numeric/varchar keep their precision.
        let col_rows = self
            .client
            .query(
                "SELECT c.column_name, c.data_type, c.is_nullable,
                        COALESCE(format_type(a.atttypid, a.atttypmod), c.data_type) AS pg_type
                 FROM information_schema.columns c
                 LEFT JOIN pg_catalog.pg_attribute a
                   ON a.attrelid = to_regclass(format('%I.%I', c.table_schema, c.table_name))
                  AND a.attname = c.column_name
                 WHERE c.table_name = $1 AND c.table_schema = $2
                 ORDER BY c.ordinal_position",
                &[&table_name, &schema],
            )
            .map_err(|e| format!("introspect columns for {}: {}", table_name, e))?;

        // The primary key in key order, from the catalog: information_schema.table_constraints hides a
        // constraint from a role that may only SELECT, the usual discovery role.
        let pk_rows = self
            .client
            .query(
                "SELECT a.attname::text
                 FROM pg_constraint con
                 JOIN pg_class cl ON cl.oid = con.conrelid
                 JOIN pg_namespace n ON n.oid = cl.relnamespace
                 CROSS JOIN LATERAL unnest(con.conkey) WITH ORDINALITY AS k(attnum, ord)
                 JOIN pg_attribute a ON a.attrelid = con.conrelid AND a.attnum = k.attnum
                 WHERE con.contype = 'p' AND cl.relname = $1 AND n.nspname = $2
                 ORDER BY k.ord",
                &[&table_name, &schema],
            )
            .map_err(|e| format!("introspect PKs for {}: {}", table_name, e))?;

        let pks: Vec<String> = pk_rows.iter().map(|r| r.get(0)).collect();

        let columns: Vec<ColumnInfo> = col_rows
            .iter()
            .map(|r| {
                let name: String = r.get(0);
                ColumnInfo {
                    is_primary_key: pks.contains(&name),
                    name,
                    pg_type: r.get(3),
                    is_nullable: r.get::<_, String>(2) == "YES",
                }
            })
            .collect();

        // Row count: exact (a scan) or the planner's estimate (no scan).
        let count: i64 = if exact_count {
            self.client
                .query_one(&format!("SELECT COUNT(*) FROM {relation}"), &[])
                .map(|r| r.get(0))
                .unwrap_or(-1)
        } else {
            self.client
                .query_one(
                    "SELECT reltuples::bigint FROM pg_class WHERE oid = to_regclass($1)",
                    &[&relation],
                )
                .map(|r| r.get(0))
                .unwrap_or(-1)
        };

        let indexes = self.indexes(&relation)?;
        let mut unique_groups = self.unique_groups(schema, table_name)?;
        // a unique index is a guarantee too (CREATE UNIQUE INDEX makes no
        // constraint) - but only a full one on plain columns
        for i in indexes
            .iter()
            .filter(|i| i.unique && i.plain && i.predicate.is_none())
        {
            if !unique_groups.contains(&i.columns) {
                unique_groups.push(i.columns.clone());
            }
        }
        Ok(TableSchema {
            name: table_name.to_string(),
            columns,
            primary_keys: pks,
            row_count_estimate: count,
            schema: schema.to_string(),
            unique_groups,
            indexes,
            checks: self.checks(&relation)?,
        })
    }

    /// The (first) non-system schema holding a table of this name.
    fn table_schema_name(&mut self, table: &str) -> Result<String, String> {
        let rows = self
            .client
            .query(
                "SELECT n.nspname::text FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace
                 WHERE c.relname = $1 AND c.relkind IN ('r', 'p', 'v', 'm', 'f')
                   AND n.nspname NOT IN ('pg_catalog', 'information_schema')
                 ORDER BY (n.nspname = 'public') DESC, n.nspname LIMIT 1",
                &[&table],
            )
            .map_err(|e| format!("schema of {table}: {e}"))?;
        Ok(rows.first().map(|r| r.get(0)).unwrap_or_default())
    }

    /// UNIQUE constraints of a table: columns in key order.
    fn unique_groups(&mut self, schema: &str, table: &str) -> Result<Vec<Vec<String>>, String> {
        let rows = self
            .client
            .query(
                "SELECT (SELECT array_agg(a.attname::text ORDER BY k.ord)
                           FROM unnest(con.conkey) WITH ORDINALITY AS k(attnum, ord)
                           JOIN pg_attribute a ON a.attrelid = con.conrelid AND a.attnum = k.attnum)
                 FROM pg_constraint con
                 JOIN pg_class cl ON cl.oid = con.conrelid
                 JOIN pg_namespace n ON n.oid = cl.relnamespace
                 WHERE con.contype = 'u' AND cl.relname = $1 AND n.nspname = $2
                 ORDER BY con.conname",
                &[&table, &schema],
            )
            .map_err(|e| format!("unique constraints of {table}: {e}"))?;
        Ok(rows
            .iter()
            .filter_map(|r| r.get::<_, Option<Vec<String>>>(0))
            .collect())
    }

    /// Valid secondary indexes (not the primary key's) of `relation` (quoted, schema-qualified), by name.
    fn indexes(&mut self, relation: &str) -> Result<Vec<IndexDef>, String> {
        let rows = self
            .client
            .query(
                "SELECT i.relname::text, am.amname::text, ix.indisunique,
                        pg_get_expr(ix.indpred, ix.indrelid),
                        ARRAY(SELECT pg_get_indexdef(ix.indexrelid, k, true)
                                FROM generate_series(1, ix.indnkeyatts::int) AS k ORDER BY k),
                        NOT EXISTS (SELECT 1 FROM generate_series(1, ix.indnkeyatts::int) AS k
                                     WHERE ix.indkey[k - 1] = 0)
                 FROM pg_index ix
                 JOIN pg_class i ON i.oid = ix.indexrelid
                 JOIN pg_am am ON am.oid = i.relam
                 WHERE ix.indrelid = to_regclass($1) AND NOT ix.indisprimary AND ix.indisvalid
                 ORDER BY i.relname",
                &[&relation],
            )
            .map_err(|e| format!("indexes of {relation}: {e}"))?;
        Ok(rows
            .iter()
            .map(|r| IndexDef {
                name: r.get(0),
                method: r.get(1),
                unique: r.get(2),
                predicate: r.get::<_, Option<String>>(3),
                columns: r.get(4),
                plain: r.get(5),
            })
            .collect())
    }

    /// CHECK constraints of `relation` (quoted, schema-qualified), by name.
    fn checks(&mut self, relation: &str) -> Result<Vec<CheckDef>, String> {
        let rows = self
            .client
            .query(
                "SELECT con.conname::text, pg_get_constraintdef(con.oid, true)
                 FROM pg_constraint con
                 WHERE con.conrelid = to_regclass($1) AND con.contype = 'c'
                 ORDER BY con.conname",
                &[&relation],
            )
            .map_err(|e| format!("check constraints of {relation}: {e}"))?;
        Ok(rows
            .iter()
            .map(|r| CheckDef {
                name: r.get(0),
                expression: check_condition(&r.get::<_, String>(1)),
            })
            .collect())
    }

    /// Introspect all user tables.
    pub fn introspect_all(&mut self) -> Result<Vec<TableSchema>, String> {
        let tables = self.list_tables()?;
        let mut schemas = Vec::new();
        for t in &tables {
            schemas.push(self.introspect_table(t)?);
        }
        Ok(schemas)
    }

    /// List tables carrying at least one pgvector `vector` column (CON-004
    /// discovery). Dims per column come from the introspected pg_type
    /// ("vector(N)") — see introspect_table.
    pub fn list_vector_tables(&mut self) -> Result<Vec<String>, String> {
        let rows = self
            .client
            .query(
                "SELECT DISTINCT table_name
                 FROM information_schema.columns
                 WHERE udt_name = 'vector'
                   AND table_schema NOT IN ('pg_catalog', 'information_schema')
                 ORDER BY table_name",
                &[],
            )
            .map_err(|e| format!("list vector tables: {}", e))?;
        Ok(rows.iter().map(|r| r.get(0)).collect())
    }

    // ------------------------------------------------------------------
    // Row import
    // ------------------------------------------------------------------

    /// Import all rows from a table and return KnowledgeObjects.
    /// Each row becomes one KO of type `table_name`.
    /// The KOID is deterministic: first 8 bytes = hash of "table_name/pk_col:pk_val".
    pub fn import_table(
        &mut self,
        schema: &TableSchema,
        tenant: Option<&str>,
    ) -> Result<Vec<KnowledgeObject>, String> {
        self.import_table_limited(schema, tenant, u64::MAX)
            .map(|(objects, _)| objects)
    }

    /// At most `max_rows` rows; the flag says the table had more.
    pub fn import_table_limited(
        &mut self,
        schema: &TableSchema,
        tenant: Option<&str>,
        max_rows: u64,
    ) -> Result<(Vec<KnowledgeObject>, bool), String> {
        let limit = max_rows.saturating_add(1).min(i64::MAX as u64);
        let col_list: Vec<String> = schema
            .columns
            .iter()
            .map(|c| {
                let q = quote_ident(&c.name);
                // Only types the driver decodes exactly are read natively;
                // everything else (numeric, timestamps, uuid, json, arrays,
                // enums, pgvector, ...) is read ::text and parsed by
                // pg_cell_to_value — a failed native decode must never
                // degrade a real value to NULL.
                if is_native(&c.pg_type) {
                    q
                } else {
                    format!("{q}::text")
                }
            })
            .collect();
        // Pin the text forms: the same row imports identically whatever the
        // server's or role's TimeZone / DateStyle / IntervalStyle defaults.
        self.client
            .batch_execute(
                "SET TimeZone = 'UTC'; SET DateStyle = 'ISO, YMD'; SET IntervalStyle = 'postgres'",
            )
            .map_err(|e| format!("import {}: session settings: {}", schema.name, e))?;
        let query = format!(
            "SELECT {} FROM {} LIMIT {limit}",
            col_list.join(", "),
            qualified(&schema.schema, &schema.name)
        );
        let rows = self
            .client
            .query(&query, &[])
            .map_err(|e| format!("import {}: {}", schema.name, e))?;

        let mut objects = Vec::with_capacity(rows.len());
        let mut content_seen: HashMap<String, usize> = HashMap::new();
        for row in &rows {
            let mut props = PropertyMap::new();
            let mut pk_parts: Vec<String> = Vec::new();

            for (i, col) in schema.columns.iter().enumerate() {
                let val = pg_cell_to_value(row, i, &col.pg_type);
                props.insert(col.name.clone(), val.clone());

                if col.is_primary_key {
                    pk_parts.push(value_to_string(&val));
                }
            }

            // A table with no primary key has no provider identity; use its
            // content (with an occurrence suffix for identical rows) so rows
            // stay addressable instead of collapsing to one empty-key KOID.
            let identity_parts = if pk_parts.is_empty() {
                content_identity(&props, &mut content_seen)
            } else {
                pk_parts
            };
            let koid = deterministic_koid(&schema.name, &identity_parts);

            objects.push(KnowledgeObject {
                koid,
                version: 0,
                commit_ts: 0,
                metadata: Metadata {
                    type_name: schema.name.clone(),
                    tenant: tenant.map(String::from),
                    schema_version: 1,
                    tags: vec!["imported".into(), "source:postgres".into()],
                },
                properties: props,
                semantic: None,
                relationships: vec![],
                event_refs: vec![],
                security: SecurityDescriptor {
                    owner: "pg-importer".into(),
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

    /// Execute a parameterized, read-only federated query against `schema` without
    /// importing rows into the kernel (P1-1). Validates every identifier against
    /// `schema.columns`, binds every literal parameter, and caps rows at `max_rows`.
    pub fn query_table_federated(
        &mut self,
        schema: &TableSchema,
        physical_type: &str,
        columns: Option<&[String]>,
        predicates: &[aikoql_kernel::ir::Predicate],
        sort: &[aikoql_kernel::ir::SortKey],
        limit: u64,
        offset: u64,
        tenant: Option<&str>,
    ) -> Result<(Vec<KnowledgeObject>, bool), String> {
        use aikoql_kernel::ir::{PredOp, Predicate};
        let col_map: HashMap<&str, &ColumnInfo> = schema
            .columns
            .iter()
            .map(|c| (c.name.as_str(), c))
            .collect();
        let requested_names: Option<std::collections::BTreeSet<&str>> = columns
            .filter(|l| !l.is_empty())
            .map(|l| l.iter().map(String::as_str).collect());
        let selected: Vec<&ColumnInfo> = match columns {
            None => schema.columns.iter().collect(),
            Some(list) if list.is_empty() => schema.columns.iter().collect(),
            Some(list) => {
                let mut seen = std::collections::BTreeSet::new();
                let mut out = Vec::new();
                for name in list {
                    let c = col_map.get(name.as_str()).ok_or_else(|| {
                        format!(
                            "federated pushdown: column '{}' not found in table '{}'",
                            name, schema.name
                        )
                    })?;
                    if seen.insert(c.name.as_str()) {
                        out.push(*c);
                    }
                }
                // Always fetch full primary key so KOID stays stable and collision-free.
                for c in &schema.columns {
                    if c.is_primary_key && seen.insert(c.name.as_str()) {
                        out.push(c);
                    }
                }
                out
            }
        };
        let mut params: Vec<Box<dyn postgres::types::ToSql + Sync + Send>> = Vec::new();
        fn compile_pred(
            p: &Predicate,
            col_map: &HashMap<&str, &ColumnInfo>,
            params: &mut Vec<Box<dyn postgres::types::ToSql + Sync + Send>>,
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
                    let col_schema = col_map.get(property.as_str()).ok_or_else(|| {
                        format!(
                            "federated pushdown: filter column '{}' not found in table",
                            property
                        )
                    })?;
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
                    let expr = match value {
                        Value::Bool(b) => {
                            params.push(Box::new(*b));
                            format!("{col} {sql_op} ${}", params.len())
                        }
                        Value::Int(i) => {
                            params.push(Box::new(*i));
                            format!("{col} {sql_op} ${}", params.len())
                        }
                        Value::Float(f) if f.is_finite() => {
                            params.push(Box::new(*f));
                            format!("{col} {sql_op} ${}", params.len())
                        }
                        Value::Text(s) => {
                            if is_native(&col_schema.pg_type) {
                                params.push(Box::new(s.clone()));
                                format!("{col} {sql_op} ${}", params.len())
                            } else if matches!(op, PredOp::Eq | PredOp::Neq) {
                                params.push(Box::new(s.clone()));
                                format!("{col}::text {sql_op} ${}", params.len())
                            } else {
                                return Err(format!(
                                    "federated pushdown: ordering comparison on non-native postgres column '{}' of type '{}' with text literal is unsupported",
                                    property, col_schema.pg_type
                                ));
                            }
                        }
                        other => {
                            return Err(format!(
                                "federated pushdown: unsupported literal value kind ({})",
                                std::any::type_name_of_val(other)
                            ))
                        }
                    };
                    Ok(expr)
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
                    sk.field, schema.name
                ));
            }
            let dir = if sk.desc { "DESC" } else { "ASC" };
            order_parts.push(format!("{} {dir}", quote_ident(&sk.field)));
        }
        self.client
            .batch_execute(
                "SET TimeZone = 'UTC'; SET DateStyle = 'ISO, YMD'; SET IntervalStyle = 'postgres'",
            )
            .map_err(|e| format!("federated {}: session settings: {}", schema.name, e))?;
        let col_list: Vec<String> = selected
            .iter()
            .map(|c| {
                let q = quote_ident(&c.name);
                if is_native(&c.pg_type) {
                    q
                } else {
                    format!("{q}::text")
                }
            })
            .collect();
        let mut sql = format!(
            "SELECT {} FROM {}",
            col_list.join(", "),
            qualified(&schema.schema, &schema.name)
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
        let param_refs: Vec<&(dyn postgres::types::ToSql + Sync)> = params
            .iter()
            .map(|p| p.as_ref() as &(dyn postgres::types::ToSql + Sync))
            .collect();
        let rows = self
            .client
            .query(&sql, &param_refs)
            .map_err(|e| format!("federated {}: {}", schema.name, e))?;

        let mut objects = Vec::with_capacity(rows.len());
        let mut content_seen: HashMap<String, usize> = HashMap::new();
        for row in &rows {
            let mut props = PropertyMap::new();
            let mut pk_parts = Vec::new();
            for (i, col) in selected.iter().enumerate() {
                let val = pg_cell_to_value(row, i, &col.pg_type);
                props.insert(col.name.clone(), val.clone());
                if col.is_primary_key {
                    pk_parts.push(value_to_string(&val));
                }
            }
            let identity_parts = if pk_parts.is_empty() {
                content_identity(&props, &mut content_seen)
            } else {
                pk_parts
            };
            let mut props = props;
            if let Some(req) = &requested_names {
                props.retain(|k, _| req.contains(k.as_str()));
            }
            let mut props = props;
            if let Some(req) = &requested_names {
                props.retain(|k, _| req.contains(k.as_str()));
            }
            objects.push(KnowledgeObject {
                koid: deterministic_koid(physical_type, &identity_parts),
                version: 0,
                commit_ts: 0,
                metadata: Metadata {
                    type_name: physical_type.to_string(),
                    tenant: tenant.map(String::from),
                    schema_version: 1,
                    tags: vec!["federated".into(), "source:postgres".into()],
                },
                properties: props,
                semantic: None,
                relationships: vec![],
                event_refs: vec![],
                security: SecurityDescriptor {
                    owner: "pg-federated".into(),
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

    /// Every foreign key with ALL its column pairs, in key order.
    pub fn introspect_foreign_keys(&mut self) -> Result<Vec<ForeignKeyInfo>, String> {
        let rows = self
            .client
            .query(
                "SELECT con.conname::text, cl.relname::text, pcl.relname::text, ns.nspname::text,
                        pns.nspname::text,
                        (SELECT array_agg(a.attname::text ORDER BY k.ord)
                           FROM unnest(con.conkey) WITH ORDINALITY AS k(attnum, ord)
                           JOIN pg_attribute a ON a.attrelid = con.conrelid AND a.attnum = k.attnum),
                        (SELECT array_agg(a.attname::text ORDER BY k.ord)
                           FROM unnest(con.confkey) WITH ORDINALITY AS k(attnum, ord)
                           JOIN pg_attribute a ON a.attrelid = con.confrelid AND a.attnum = k.attnum)
                 FROM pg_constraint con
                 JOIN pg_class cl ON cl.oid = con.conrelid
                 JOIN pg_namespace ns ON ns.oid = cl.relnamespace
                 JOIN pg_class pcl ON pcl.oid = con.confrelid
                 JOIN pg_namespace pns ON pns.oid = pcl.relnamespace
                 WHERE con.contype = 'f'
                   AND ns.nspname NOT IN ('pg_catalog', 'information_schema')
                 ORDER BY cl.relname, con.conname",
                &[],
            )
            .map_err(|e| format!("introspect foreign keys: {}", e))?;
        let mut seen = HashSet::new();
        let mut fks = Vec::new();
        for r in &rows {
            let child_columns: Vec<String> = r.get::<_, Option<Vec<String>>>(5).unwrap_or_default();
            let parent_columns: Vec<String> =
                r.get::<_, Option<Vec<String>>>(6).unwrap_or_default();
            let fk = ForeignKeyInfo {
                constraint_name: r.get(0),
                child_table: r.get(1),
                child_column: child_columns.first().cloned().unwrap_or_default(),
                parent_table: r.get(2),
                parent_column: parent_columns.first().cloned().unwrap_or_default(),
                child_columns,
                parent_columns,
                child_schema: r.get(3),
                parent_schema: r.get(4),
            };
            if seen.insert((
                fk.child_schema.clone(),
                fk.child_table.clone(),
                fk.constraint_name.clone(),
            )) {
                fks.push(fk);
            }
        }
        Ok(fks)
    }

    /// Phase 2: foreign keys → RelationshipRefs on the child rows. Links
    /// only FKs whose referenced column is the parent's single-column PK and
    /// whose both tables are in `schemas` (i.e. imported this run — a
    /// `--table`-filtered run links only what it imported). Returns the
    /// number of relationships attached.
    pub fn link_relationships(
        &mut self,
        schemas: &[&TableSchema],
        objects: &mut [KnowledgeObject],
    ) -> Result<usize, String> {
        let fks = self.introspect_foreign_keys()?;
        let pk_cols: std::collections::HashMap<&str, &[String]> = schemas
            .iter()
            .map(|s| (s.name.as_str(), s.primary_keys.as_slice()))
            .collect();

        // Parent index: (parent_table, pk-value) → KOID, built from this
        // run's objects. pk values use the same value_to_string form as
        // deterministic_koid, so child FK values ("1") match parent PKs (1).
        let mut parent_index: std::collections::HashMap<(String, String), KOID> =
            std::collections::HashMap::new();
        for ko in objects.iter() {
            let Some(pk) = pk_cols.get(ko.metadata.type_name.as_str()) else {
                continue;
            };
            let parts: Vec<String> = pk
                .iter()
                .map(|c| value_to_string(ko.properties.get(c.as_str()).unwrap_or(&Value::Null)))
                .collect();
            parent_index.insert(
                (ko.metadata.type_name.clone(), parts.join("\u{1f}")),
                ko.koid,
            );
        }

        let mut linked = 0usize;
        for fk in &fks {
            // Skip FKs we cannot resolve honestly (parent column is not a
            // single-column PK, or a side was filtered out of this run).
            match pk_cols.get(fk.parent_table.as_str()) {
                Some(pk) if pk.len() == 1 && pk[0] == fk.parent_column => {}
                _ => continue,
            }
            if !pk_cols.contains_key(fk.child_table.as_str()) {
                continue;
            }
            // ponytail: O(rows) scan per FK — fine for MVP row counts.
            for ko in objects.iter_mut() {
                if ko.metadata.type_name != fk.child_table {
                    continue;
                }
                let val = value_to_string(
                    ko.properties
                        .get(fk.child_column.as_str())
                        .unwrap_or(&Value::Null),
                );
                let Some(parent) = parent_index.get(&(fk.parent_table.clone(), val.clone())) else {
                    continue; // NULL FK or value without a parent row
                };
                ko.relationships.push(RelationshipRef {
                    rel_type: fk.constraint_name.clone(),
                    target: *parent,
                    direction: Direction::Outbound,
                });
                linked += 1;
            }
        }
        Ok(linked)
    }
}

// ---------------------------------------------------------------------------
// Value mapping helpers
// ---------------------------------------------------------------------------

/// The bare type name: `format_type` adds typmods ("numeric(10,2)",
/// "character varying(10)") that never change how a value is read.
fn base_type(pg_type: &str) -> &str {
    pg_type.split('(').next().unwrap_or(pg_type)
}

/// Types the driver decodes exactly into the Rust type `pg_cell_to_value`
/// asks for. Array types (`integer[]`, `character varying(10)[]`) are never
/// native, whatever their element.
fn is_native(pg_type: &str) -> bool {
    !pg_type.contains("[]")
        && matches!(
            base_type(pg_type),
            "smallint"
                | "int2"
                | "integer"
                | "int"
                | "int4"
                | "bigint"
                | "int8"
                | "double precision"
                | "float8"
                | "boolean"
                | "bool"
                | "text"
                | "varchar"
                | "character varying"
                | "char"
                | "character"
                | "bpchar"
                | "name"
                | "bytea"
        )
}

/// A float written as text, exactly: non-finite forms stay text.
fn float_text(s: String) -> Value {
    match s.parse::<f64>() {
        Ok(f) if f.is_finite() => Value::Float(f),
        _ => Value::Text(s),
    }
}

/// `numeric` text -> Float while an f64 holds every digit (15 significant);
/// beyond that the exact decimal stays Text rather than silently rounding.
fn numeric_text(s: String) -> Value {
    let significant = s
        .chars()
        .filter(char::is_ascii_digit)
        .skip_while(|c| *c == '0')
        .count();
    if significant <= 15 {
        float_text(s)
    } else {
        Value::Text(s)
    }
}

/// Convert a PostgreSQL cell to an Aikoql Value. Each family reads as
/// `Option<T>` so a NULL cell is recognized by the driver itself — the old
/// try-get heuristic misread nullable non-NULL integers as NULL (item 4 red
/// debug found FK values importing as Value::Null). Columns that are not
/// `is_native` arrive as text (the import selects them `::text`) and are
/// parsed here, so no decodable value ever becomes NULL by a type mismatch.
fn pg_cell_to_value(row: &postgres::Row, col_idx: usize, pg_type: &str) -> Value {
    fn opt<T, F>(row: &postgres::Row, col_idx: usize, f: F) -> Value
    where
        T: postgres::types::FromSqlOwned,
        F: FnOnce(T) -> Value,
    {
        row.try_get::<_, Option<T>>(col_idx)
            .ok()
            .flatten()
            .map(f)
            .unwrap_or(Value::Null)
    }
    if !is_native(pg_type) {
        return opt(row, col_idx, |s: String| match base_type(pg_type) {
            "real" | "float4" => float_text(s),
            "numeric" | "decimal" => numeric_text(s),
            "vector" => parse_vector(s),
            _ => Value::Text(s),
        });
    }
    match base_type(pg_type) {
        "smallint" | "int2" => opt(row, col_idx, |v: i16| Value::Int(v as i64)),
        "integer" | "int" | "int4" => opt(row, col_idx, |v: i32| Value::Int(v as i64)),
        "bigint" | "int8" => opt(row, col_idx, Value::Int),
        "double precision" | "float8" => opt(row, col_idx, Value::Float),
        "boolean" | "bool" => opt(row, col_idx, Value::Bool),
        "bytea" => opt(row, col_idx, Value::Bytes),
        _ => opt(row, col_idx, Value::Text),
    }
}

/// "[0.1,0.2,0.3]" → Value::List of Float; malformed → Value::Null.
fn parse_vector(s: String) -> Value {
    let inner = s.trim().trim_start_matches('[').trim_end_matches(']');
    let vals: Vec<Value> = inner
        .split(',')
        .filter_map(|t| t.trim().parse::<f64>().ok().map(Value::Float))
        .collect();
    if vals.is_empty() && !inner.trim().is_empty() {
        return Value::Null;
    }
    Value::List(vals)
}

/// Deterministic KOID from table name and primary key parts.
/// Uses the first 8 bytes of a simple FNV-style hash.
fn deterministic_koid(table_name: &str, pk_parts: &[String]) -> KOID {
    let mut hash: u64 = 0xcbf29ce484222325;
    for b in table_name.as_bytes() {
        hash ^= *b as u64;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash ^= 0x3a;
    hash = hash.wrapping_mul(0x100000001b3);
    for part in pk_parts {
        for b in part.as_bytes() {
            hash ^= *b as u64;
            hash = hash.wrapping_mul(0x100000001b3);
        }
        hash ^= 0x2f;
        hash = hash.wrapping_mul(0x100000001b3);
    }

    let mut koid = [0u8; 16];
    koid[..8].copy_from_slice(&hash.to_be_bytes());
    // Remaining 8 bytes stay zero — unique per table+PK, no collision in practice
    // for single-table imports. Full SHA-256 lands when cross-table FK resolution
    // is added (Phase 2).
    KOID(koid)
}

/// `CHECK ((a > 0))` -> `a > 0`: the keyword and one wrapping pair of parentheses go.
fn check_condition(def: &str) -> String {
    let body = def.trim().strip_prefix("CHECK").unwrap_or(def).trim();
    let wrapped = body.starts_with('(')
        && body.ends_with(')')
        && body[1..body.len() - 1].chars().try_fold(0i32, |depth, c| {
            let d = depth + i32::from(c == '(') - i32::from(c == ')');
            (d >= 0).then_some(d)
        }) == Some(0);
    if wrapped {
        body[1..body.len() - 1].trim().to_string()
    } else {
        body.to_string()
    }
}

fn quote_ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

/// `schema`.`table`, each quoted; the bare quoted table when the schema is unknown (empty).
fn qualified(schema: &str, table: &str) -> String {
    if schema.is_empty() {
        quote_ident(table)
    } else {
        format!("{}.{}", quote_ident(schema), quote_ident(table))
    }
}

/// Identity parts for a keyless row: the row's content, made unique per
/// occurrence within one import so identical rows stay addressable.
fn content_identity(props: &PropertyMap, seen: &mut HashMap<String, usize>) -> Vec<String> {
    let content = props
        .values()
        .map(value_to_string)
        .collect::<Vec<_>>()
        .join("|");
    let n = seen.entry(content.clone()).or_insert(0);
    *n += 1;
    if *n == 1 {
        vec![content]
    } else {
        vec![format!("{content}\u{1f}{}", *n)]
    }
}

fn value_to_string(v: &Value) -> String {
    match v {
        Value::Text(s) => s.clone(),
        Value::Int(i) => i.to_string(),
        Value::Float(f) => f.to_string(),
        Value::Bool(b) => b.to_string(),
        Value::Null => "NULL".into(),
        Value::Bytes(b) => format!("{:x?}", b),
        Value::List(items) => format!(
            "[{}]",
            items
                .iter()
                .map(value_to_string)
                .collect::<Vec<_>>()
                .join(",")
        ),
        Value::Map(m) => format!(
            "{{{}}}",
            m.iter()
                .map(|(k, v)| format!("{}:{}", k, value_to_string(v)))
                .collect::<Vec<_>>()
                .join(",")
        ),
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deterministic_koid_same_pk_same_result() {
        let k1 = deterministic_koid("users", &["42".into()]);
        let k2 = deterministic_koid("users", &["42".into()]);
        assert_eq!(k1, k2);
    }

    #[test]
    fn deterministic_koid_different_table_different_result() {
        let k1 = deterministic_koid("users", &["1".into()]);
        let k2 = deterministic_koid("orders", &["1".into()]);
        assert_ne!(k1, k2);
    }

    #[test]
    fn deterministic_koid_different_pk_different_result() {
        let k1 = deterministic_koid("users", &["1".into()]);
        let k2 = deterministic_koid("users", &["2".into()]);
        assert_ne!(k1, k2);
    }

    #[test]
    fn keyless_content_identity_is_distinct_for_distinct_and_duplicate_rows() {
        let mut seen = HashMap::new();
        let mut row = PropertyMap::new();
        row.insert("body".into(), Value::Text("same".into()));
        row.insert("n".into(), Value::Int(1));
        let first = content_identity(&row, &mut seen);
        let second = content_identity(&row, &mut seen);
        let other = content_identity(
            &PropertyMap::from([
                ("body".to_string(), Value::Text("different".into())),
                ("n".to_string(), Value::Int(2)),
            ]),
            &mut seen,
        );
        assert_eq!(first.len(), 1);
        assert_ne!(
            deterministic_koid("notes", &first),
            deterministic_koid("notes", &second),
            "identical rows must remain individually addressable"
        );
        assert_ne!(
            deterministic_koid("notes", &first),
            deterministic_koid("notes", &other),
            "distinct content must not collide"
        );
        assert!(
            !second[0].ends_with('\u{1f}'),
            "suffix carries an occurrence"
        );
    }

    #[test]
    fn check_condition_strips_the_keyword_and_one_wrapping_pair() {
        for (def, want) in [
            (
                "CHECK ((balance >= (0)::numeric))",
                "(balance >= (0)::numeric)",
            ),
            ("CHECK (balance >= 0)", "balance >= 0"),
            ("CHECK ((a > 0) AND (b < 5))", "(a > 0) AND (b < 5)"),
            ("CHECK (a > 0) NOT VALID", "(a > 0) NOT VALID"),
            ("CHECK ()", ""),
        ] {
            assert_eq!(check_condition(def), want, "{def}");
        }
    }

    #[test]
    fn quote_ident_handles_special_chars() {
        assert_eq!(quote_ident("normal"), "\"normal\"");
        assert_eq!(quote_ident("has\"quote"), "\"has\"\"quote\"");
    }

    #[test]
    fn only_exactly_decodable_types_are_read_natively() {
        for t in [
            "smallint",
            "integer",
            "bigint",
            "double precision",
            "boolean",
            "text",
            "character varying(10)",
            "character(3)",
            "bytea",
        ] {
            assert!(is_native(t), "{t}");
        }
        for t in [
            "real",
            "numeric(10,2)",
            "timestamp with time zone",
            "date",
            "uuid",
            "jsonb",
            "integer[]",
            "character varying(10)[]",
            "interval",
            "inet",
            "vector(3)",
            "mood",
        ] {
            assert!(!is_native(t), "{t}");
        }
    }

    #[test]
    fn numeric_text_keeps_every_digit() {
        assert_eq!(numeric_text("12345.67".into()), Value::Float(12345.67));
        assert_eq!(numeric_text("0.0000123".into()), Value::Float(0.0000123));
        assert_eq!(numeric_text("-9.50".into()), Value::Float(-9.5));
        // 16+ significant digits would round in an f64: stay exact text
        let big = "12345678901234567890.1234567890".to_string();
        assert_eq!(numeric_text(big.clone()), Value::Text(big));
        assert_eq!(numeric_text("NaN".into()), Value::Text("NaN".into()));
        assert_eq!(
            float_text("Infinity".into()),
            Value::Text("Infinity".into())
        );
        assert_eq!(float_text("9.4".into()), Value::Float(9.4));
    }

    #[test]
    fn parse_vector_pgvector_text() {
        assert_eq!(
            parse_vector("[0.1,0.2,0.3]".into()),
            Value::List(vec![
                Value::Float(0.1),
                Value::Float(0.2),
                Value::Float(0.3)
            ])
        );
        assert_eq!(parse_vector("[]".into()), Value::List(vec![]));
        assert_eq!(parse_vector("garbage".into()), Value::Null);
        assert_eq!(
            parse_vector("[0.5]".into()),
            Value::List(vec![Value::Float(0.5)])
        );
    }
}
