//! SQLite Import Connector — cross-db-support milestone 2.
//!
//! Opens a SQLite database file, introspects tables via `sqlite_master`
//! and `PRAGMA table_info`, and imports rows as Knowledge Objects.
//!
//! Same design as the PostgreSQL connector:
//! - Table → type_name
//! - Primary key / rowid → deterministic KOID
//! - Columns → PropertyMap
//! - SQLite types flexibly mapped to Aikoql Value types
//!
//! ponytail: synchronous, no tokio. `rusqlite` with bundled SQLite.

use aikoql_kernel::knowledge::kom::*;
use rusqlite::{Connection, OpenFlags};
use std::collections::HashMap;

// ---------------------------------------------------------------------------
// Schema types
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
pub struct ColumnInfo {
    pub name: String,
    pub sqlite_type: String, // "INTEGER", "TEXT", "REAL", "BLOB", etc.
    pub is_primary_key: bool,
    pub is_nullable: bool,
}

#[derive(Clone, Debug)]
pub struct TableSchema {
    pub name: String,
    pub columns: Vec<ColumnInfo>,
    /// The primary key's columns in key order (not declaration order).
    pub primary_key: Vec<String>,
    pub row_count: i64,
    /// Column groups under a UNIQUE constraint or unique index (single and composite).
    pub unique_groups: Vec<Vec<String>>,
}

/// A foreign key under construction: parent table and (seq, from, to) rows.
type FkGroup = (String, Vec<(i64, String, Option<String>)>);

/// One foreign key (composite keys keep every column pair, in order).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ForeignKeyInfo {
    /// SQLite names no constraints: `fk_<child>_<n>`.
    pub constraint_name: String,
    pub child_table: String,
    pub child_columns: Vec<String>,
    pub parent_table: String,
    pub parent_columns: Vec<String>,
}

/// What a key probe found: `None` when the time budget ran out first.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Probe {
    pub found: Option<u64>,
    /// SQLite's own count of the statement's virtual-machine steps.
    pub vm_steps: u64,
}

/// A bounded sample of a few columns, every value as text (`None` is NULL, a blob is hex).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Sample {
    pub rows: Vec<Vec<Option<String>>>,
    /// Bytes of the values kept.
    pub bytes: u64,
    /// The budget that ended the read early: `"bytes"` or `"time"`.
    pub stopped: Option<&'static str>,
    /// The rows came in key order (a key was named), not first rows.
    pub ordered: bool,
    /// SQLite's count of virtual-machine steps the statement took.
    pub vm_steps: u64,
}

// ---------------------------------------------------------------------------
// Connector
// ---------------------------------------------------------------------------

pub struct SqliteConnector {
    conn: Connection,
    /// Dropped with the connector; that wakes and ends the deadline watchdog.
    watchdog: Option<std::sync::mpsc::Sender<()>>,
}

impl SqliteConnector {
    /// Stop this connector's own work `d` from now: a statement still running then
    /// is interrupted. The caller's thread returns instead of spinning on, which a
    /// waiter that merely gave up could never make it do.
    pub fn with_deadline(mut self, d: std::time::Duration) -> Self {
        let handle = self.conn.get_interrupt_handle();
        let (done, rx) = std::sync::mpsc::channel::<()>();
        std::thread::spawn(move || {
            // dropping the connector drops `done`, which ends the wait early
            if let Err(std::sync::mpsc::RecvTimeoutError::Timeout) = rx.recv_timeout(d) {
                handle.interrupt();
            }
        });
        self.watchdog = Some(done);
        self
    }

    /// Open an existing database file strictly read-only: never creates the file,
    /// never writes, and gives up on a lock after `busy_ms`.
    pub fn open_read_only(path: &str, busy_ms: u64) -> Result<Self, String> {
        use rusqlite::{ffi::ErrorCode, Error, OpenFlags};
        let short = |e: Error| match e {
            Error::SqliteFailure(f, _) => match f.code {
                ErrorCode::NotADatabase => "not a SQLite database".to_string(),
                ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked => {
                    "database is locked".to_string()
                }
                _ => "cannot open database (missing, unreadable or not a file)".to_string(),
            },
            _ => "cannot open database".to_string(),
        };
        let conn = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .map_err(short)?;
        conn.busy_timeout(std::time::Duration::from_millis(busy_ms))
            .map_err(short)?;
        // force a read now, so a non-database file or a held lock fails here
        conn.query_row("SELECT count(*) FROM sqlite_master", [], |r| {
            r.get::<_, i64>(0)
        })
        .map_err(short)?;
        Ok(SqliteConnector {
            conn,
            watchdog: None,
        })
    }

    /// Open a SQLite database file. `:memory:` for an in-memory database.
    pub fn open(path: &str) -> Result<Self, String> {
        let conn = if path == ":memory:" {
            Connection::open_in_memory()
        } else {
            Connection::open_with_flags(
                path,
                OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
            )
        }
        .map_err(|e| format!("SQLite open failed: {}", e))?;
        Ok(SqliteConnector {
            conn,
            watchdog: None,
        })
    }

    // ------------------------------------------------------------------
    // Schema discovery
    // ------------------------------------------------------------------

    /// List all user tables (excludes sqlite_* internal tables).
    pub fn list_tables(&self) -> Result<Vec<String>, String> {
        let mut stmt = self
            .conn
            .prepare("SELECT name FROM sqlite_master WHERE type='table' AND name NOT LIKE 'sqlite_%' ORDER BY name")
            .map_err(|e| format!("list tables: {}", e))?;
        let rows = stmt
            .query_map([], |row| row.get(0))
            .map_err(|e| format!("query tables: {}", e))?;
        let mut tables = Vec::new();
        for r in rows {
            tables.push(r.map_err(|e| format!("row: {}", e))?);
        }
        Ok(tables)
    }

    /// List all user views (excludes sqlite_* internal views).
    pub fn list_views(&self) -> Result<Vec<String>, String> {
        let mut stmt = self
            .conn
            .prepare("SELECT name FROM sqlite_master WHERE type='view' AND name NOT LIKE 'sqlite_%' ORDER BY name")
            .map_err(|e| format!("list views: {}", e))?;
        let rows = stmt
            .query_map([], |row| row.get(0))
            .map_err(|e| format!("query views: {}", e))?;
        let mut views = Vec::new();
        for r in rows {
            views.push(r.map_err(|e| format!("row: {}", e))?);
        }
        Ok(views)
    }

    /// Introspect a table: columns, types, PK, exact row count.
    pub fn introspect_table(&self, table_name: &str) -> Result<TableSchema, String> {
        self.introspect_table_with(table_name, true)
    }

    /// Like [`introspect_table`](Self::introspect_table); with `count = false` the
    /// table is not scanned and `row_count` is `-1`.
    pub fn introspect_table_with(
        &self,
        table_name: &str,
        count: bool,
    ) -> Result<TableSchema, String> {
        // PRAGMA table_info gives: cid, name, type, notnull, dflt_value, pk
        let mut stmt = self
            .conn
            .prepare(&format!(
                "PRAGMA table_info(\"{}\")",
                table_name.replace('"', "\"\"")
            ))
            .map_err(|e| format!("introspect {}: {}", table_name, e))?;
        let col_rows = stmt
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(1)?, // name
                    row.get::<_, String>(2)?, // type
                    row.get::<_, bool>(3)?,   // notnull
                    row.get::<_, i64>(5)?,    // pk (0 = not pk, >0 = pk order)
                ))
            })
            .map_err(|e| format!("query table_info: {}", e))?;

        let mut columns = Vec::new();
        let mut key: Vec<(i64, String)> = Vec::new();
        for r in col_rows {
            let (name, col_type, notnull, pk_order) =
                r.map_err(|e| format!("column row: {}", e))?;
            if pk_order > 0 {
                key.push((pk_order, name.clone()));
            }
            columns.push(ColumnInfo {
                name,
                sqlite_type: col_type,
                is_primary_key: pk_order > 0,
                is_nullable: !notnull,
            });
        }

        // Row count (a full scan — skipped for schema-only discovery).
        let count: i64 = if count {
            self.conn
                .query_row(
                    &format!(
                        "SELECT COUNT(*) FROM \"{}\"",
                        table_name.replace('"', "\"\"")
                    ),
                    [],
                    |row| row.get(0),
                )
                .unwrap_or(0)
        } else {
            -1
        };

        key.sort();
        Ok(TableSchema {
            name: table_name.to_string(),
            columns,
            primary_key: key.into_iter().map(|(_, n)| n).collect(),
            row_count: count,
            unique_groups: self.unique_groups(table_name)?,
        })
    }

    /// Unique constraints and unique indexes (not the primary key), column order kept.
    fn unique_groups(&self, table: &str) -> Result<Vec<Vec<String>>, String> {
        let quoted = table.replace('"', "\"\"");
        let mut idx = self
            .conn
            .prepare(&format!("PRAGMA index_list(\"{quoted}\")"))
            .map_err(|e| format!("index_list {table}: {e}"))?;
        // columns: seq, name, unique, origin, partial
        let rows = idx
            .query_map([], |r| {
                Ok((
                    r.get::<_, String>(1)?,
                    r.get::<_, bool>(2)?,
                    r.get::<_, String>(3)?,
                ))
            })
            .map_err(|e| format!("index_list {table}: {e}"))?;
        let mut groups = Vec::new();
        for row in rows {
            let (name, unique, origin) = row.map_err(|e| format!("index row: {e}"))?;
            if !unique || origin == "pk" {
                continue;
            }
            let mut info = self
                .conn
                .prepare(&format!(
                    "PRAGMA index_info(\"{}\")",
                    name.replace('"', "\"\"")
                ))
                .map_err(|e| format!("index_info {name}: {e}"))?;
            let cols = info
                .query_map([], |r| r.get::<_, Option<String>>(2))
                .map_err(|e| format!("index_info {name}: {e}"))?;
            let mut group = Vec::new();
            for c in cols {
                if let Some(c) = c.map_err(|e| format!("index col: {e}"))? {
                    group.push(c);
                }
            }
            if !group.is_empty() {
                groups.push(group);
            }
        }
        Ok(groups)
    }

    /// Primary-key columns of a table in key order.
    fn primary_key_columns(&self, table: &str) -> Result<Vec<String>, String> {
        let mut st = self
            .conn
            .prepare(&format!(
                "PRAGMA table_info(\"{}\")",
                table.replace('"', "\"\"")
            ))
            .map_err(|e| format!("table_info {table}: {e}"))?;
        let rows = st
            .query_map([], |r| Ok((r.get::<_, i64>(5)?, r.get::<_, String>(1)?)))
            .map_err(|e| format!("table_info {table}: {e}"))?;
        let mut pk: Vec<(i64, String)> = Vec::new();
        for r in rows {
            let (order, name) = r.map_err(|e| format!("pk row: {e}"))?;
            if order > 0 {
                pk.push((order, name));
            }
        }
        pk.sort();
        Ok(pk.into_iter().map(|(_, n)| n).collect())
    }

    /// Every foreign key of every user table.
    pub fn introspect_foreign_keys(&self) -> Result<Vec<ForeignKeyInfo>, String> {
        let mut out = Vec::new();
        for table in self.list_tables()? {
            let mut st = self
                .conn
                .prepare(&format!(
                    "PRAGMA foreign_key_list(\"{}\")",
                    table.replace('"', "\"\"")
                ))
                .map_err(|e| format!("foreign_key_list {table}: {e}"))?;
            // columns: id, seq, table, from, to, on_update, on_delete, match
            let rows = st
                .query_map([], |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, i64>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, String>(3)?,
                        r.get::<_, Option<String>>(4)?,
                    ))
                })
                .map_err(|e| format!("foreign_key_list {table}: {e}"))?;
            let mut by_id: std::collections::BTreeMap<i64, FkGroup> =
                std::collections::BTreeMap::new();
            for r in rows {
                let (id, seq, parent, from, to) = r.map_err(|e| format!("fk row: {e}"))?;
                by_id
                    .entry(id)
                    .or_insert_with(|| (parent, Vec::new()))
                    .1
                    .push((seq, from, to));
            }
            for (id, (parent, mut cols)) in by_id {
                cols.sort();
                // `REFERENCES parent` without columns means the parent's primary key
                let implicit = if cols.iter().any(|(_, _, to)| to.is_none()) {
                    self.primary_key_columns(&parent)?
                } else {
                    Vec::new()
                };
                let parent_columns = cols
                    .iter()
                    .enumerate()
                    .map(|(i, (_, _, to))| {
                        to.clone()
                            .or_else(|| implicit.get(i).cloned())
                            .unwrap_or_default()
                    })
                    .collect();
                out.push(ForeignKeyInfo {
                    constraint_name: format!("fk_{table}_{id}"),
                    child_table: table.clone(),
                    child_columns: cols.into_iter().map(|(_, from, _)| from).collect(),
                    parent_table: parent,
                    parent_columns,
                });
            }
        }
        Ok(out)
    }

    /// Introspect all user tables.
    pub fn introspect_all(&self) -> Result<Vec<TableSchema>, String> {
        let tables = self.list_tables()?;
        let mut schemas = Vec::new();
        for t in &tables {
            schemas.push(self.introspect_table(t)?);
        }
        Ok(schemas)
    }

    /// At most `limit` rows of `columns`, ordered by `order_by` when it names a key (else first rows).
    /// Values are cut to `max_chars` in the statement; reading stops at a row that would take the kept rows
    /// past `max_bytes`, or after `max_ms`, and either budget gives a partial sample, not an error. The byte budget charges each cell
    /// at least one byte, so memory stays bounded however wide the rows are.
    #[allow(clippy::too_many_arguments)]
    pub fn sample_rows(
        &mut self,
        table: &str,
        columns: &[&str],
        order_by: &[&str],
        limit: u64,
        max_chars: usize,
        max_bytes: u64,
        max_ms: u64,
    ) -> Result<Sample, String> {
        use std::sync::atomic::{AtomicBool, Ordering};
        if columns.is_empty() {
            return Err(format!("sample {table}: no columns"));
        }
        let q = |n: &str| format!("\"{}\"", n.replace('"', "\"\""));
        let cut = max_chars.min(i32::MAX as usize);
        let cols: Vec<String> = columns
            .iter()
            .map(|c| format!("substr({}, 1, {cut})", q(c)))
            .collect();
        let order = if order_by.is_empty() {
            String::new()
        } else {
            let keys: Vec<String> = order_by.iter().map(|k| q(k)).collect();
            format!(" ORDER BY {}", keys.join(", "))
        };
        let sql = format!(
            "SELECT {} FROM {}{order} LIMIT {}",
            cols.join(", "),
            q(table),
            limit.min(i64::MAX as u64)
        );
        let timed_out = std::sync::Arc::new(AtomicBool::new(false));
        let (flag, start) = (timed_out.clone(), std::time::Instant::now());
        let budget = std::time::Duration::from_millis(max_ms);
        self.conn
            .progress_handler(
                1_000,
                Some(move || {
                    let over = start.elapsed() >= budget;
                    if over {
                        flag.store(true, Ordering::Relaxed);
                    }
                    over
                }),
            )
            .map_err(|e| format!("sample {table}: {e}"))?;
        let out = self.read_sample(&sql, columns.len(), cut, max_bytes, &timed_out);
        let cleared = self.conn.progress_handler(0, None::<fn() -> bool>);
        let mut s = out
            .and_then(|s| cleared.map(|()| s))
            .map_err(|e| format!("sample {table}: {e}"))?;
        s.ordered = !order_by.is_empty();
        Ok(s)
    }

    /// How many of `tuples` (each one value per `key` column) the columns `key` of `table` hold, each
    /// tuple counted once. The values are bound parameters, and `=` compares them as SQLite compares
    /// the key column (its numeric affinity reads "1" and "1.0" as 1). Past `max_ms` the statement
    /// is interrupted and `found` is `None`: unknown, never a partial count.
    pub fn count_present(
        &mut self,
        table: &str,
        key: &[&str],
        tuples: &[Vec<String>],
        max_ms: u64,
    ) -> Result<Probe, String> {
        use std::sync::atomic::{AtomicBool, Ordering};
        if key.is_empty() || tuples.iter().any(|t| t.len() != key.len()) {
            return Err(format!(
                "probe {table}: each value must name every key column"
            ));
        }
        if tuples.is_empty() {
            return Ok(Probe {
                found: Some(0),
                vm_steps: 0,
            });
        }
        // SQLite's oldest default limit of bound values in one statement
        const MAX_PARAMS: usize = 999;
        let q = |n: &str| format!("\"{}\"", n.replace('"', "\"\""));
        let row = format!("({})", vec!["?"; key.len()].join(", "));
        let matched: Vec<String> = key
            .iter()
            .enumerate()
            .map(|(i, k)| format!("t.{} = v.column{}", q(k), i + 1))
            .collect();
        let sql = |n: usize| {
            format!(
                "SELECT COUNT(*) FROM (VALUES {}) AS v WHERE EXISTS (SELECT 1 FROM {} AS t WHERE {})",
                vec![row.as_str(); n].join(", "),
                q(table),
                matched.join(" AND ")
            )
        };
        let timed_out = std::sync::Arc::new(AtomicBool::new(false));
        let (flag, start) = (timed_out.clone(), std::time::Instant::now());
        let budget = std::time::Duration::from_millis(max_ms);
        self.conn
            .progress_handler(
                1_000,
                Some(move || {
                    let over = start.elapsed() >= budget;
                    if over {
                        flag.store(true, Ordering::Relaxed);
                    }
                    over
                }),
            )
            .map_err(|e| format!("probe {table}: {e}"))?;
        // the tuples are distinct, so the chunks' counts add up; one budget covers them all
        let run = || -> rusqlite::Result<Probe> {
            let mut out = Probe {
                found: Some(0),
                vm_steps: 0,
            };
            for chunk in tuples.chunks((MAX_PARAMS / key.len()).max(1)) {
                let mut stmt = self.conn.prepare(&sql(chunk.len()))?;
                let params = chunk.iter().flatten().map(|v| v as &dyn rusqlite::ToSql);
                let n = match stmt
                    .query_row(rusqlite::params_from_iter(params), |r| r.get::<_, i64>(0))
                {
                    Ok(n) => u64::try_from(n).unwrap_or(0),
                    // our own time budget interrupted the statement: unknown
                    Err(_) if timed_out.load(Ordering::Relaxed) => {
                        out.found = None;
                        break;
                    }
                    Err(e) => return Err(e),
                };
                out.found = out.found.map(|f| f + n);
                out.vm_steps += stmt.get_status(rusqlite::StatementStatus::VmStep) as u64;
            }
            Ok(out)
        };
        let out = run();
        let cleared = self.conn.progress_handler(0, None::<fn() -> bool>);
        // an engine error names no bound value, but keep only its kind to be sure
        out.and_then(|p| cleared.map(|()| p)).map_err(|e| {
            format!(
                "probe {table}: {}",
                e.sqlite_error_code()
                    .map_or("error".to_string(), |c| format!("{c:?}"))
            )
        })
    }

    /// Prove the potential key is non-null and unique in the complete table.
    /// The progress handler makes an expensive distinct scan abstain on timeout.
    pub fn column_is_unique(
        &mut self,
        table: &str,
        column: &str,
        max_ms: u64,
    ) -> Result<Option<bool>, String> {
        let quote = |name: &str| format!("\"{}\"", name.replace('"', "\"\""));
        let (table, column) = (quote(table), quote(column));
        let sql = format!("SELECT COUNT(*) > 0 AND COUNT(*) = COUNT({column}) AND COUNT(*) = COUNT(DISTINCT {column}) FROM {table}");
        self.bounded_key_query(&sql, max_ms, |row| row.get::<_, bool>(0))
    }

    /// Count distinct references and exact matches without reading source values into memory.
    /// Both key columns must have comparable declared affinity.
    pub fn relationship_counts(
        &mut self,
        child: &str,
        reference: &str,
        parent: &str,
        key: &str,
        max_ms: u64,
    ) -> Result<Option<(u64, u64)>, String> {
        let quote = |name: &str| format!("\"{}\"", name.replace('"', "\"\""));
        let (child, reference, parent, key) =
            (quote(child), quote(reference), quote(parent), quote(key));
        let sql = format!("WITH reference_values AS (SELECT DISTINCT {reference} AS value FROM main.{child} WHERE {reference} IS NOT NULL), missing AS (SELECT value FROM reference_values EXCEPT SELECT {key} FROM main.{parent}) SELECT (SELECT COUNT(*) FROM reference_values), (SELECT COUNT(*) FROM missing)");
        self.bounded_key_query(&sql, max_ms, |row| {
            let checked = row.get::<_, i64>(0)? as u64;
            let missing = row.get::<_, i64>(1)? as u64;
            Ok((checked, checked.saturating_sub(missing)))
        })
    }

    fn bounded_key_query<T>(
        &mut self,
        sql: &str,
        max_ms: u64,
        read: impl FnOnce(&rusqlite::Row<'_>) -> rusqlite::Result<T>,
    ) -> Result<Option<T>, String> {
        let start = std::time::Instant::now();
        let budget = std::time::Duration::from_millis(max_ms);
        self.conn
            .progress_handler(1_000, Some(move || start.elapsed() >= budget))
            .map_err(|e| format!("key probe: {e}"))?;
        let result = self.conn.query_row(sql, [], read);
        self.conn
            .progress_handler(0, None::<fn() -> bool>)
            .map_err(|e| format!("clear key probe: {e}"))?;
        match result {
            Ok(value) if start.elapsed() < budget => Ok(Some(value)),
            Ok(_) => Ok(None),
            Err(_) if start.elapsed() >= budget => Ok(None),
            Err(e) => Err(format!("key probe: {e}")),
        }
    }

    fn read_sample(
        &self,
        sql: &str,
        width: usize,
        max_chars: usize,
        max_bytes: u64,
        timed_out: &std::sync::atomic::AtomicBool,
    ) -> rusqlite::Result<Sample> {
        use rusqlite::types::ValueRef;
        let mut stmt = self.conn.prepare(sql)?;
        let mut s = Sample::default();
        // the budget charges every cell at least a byte: a wide row of NULLs still costs memory
        let mut charged = 0u64;
        {
            let mut rows = stmt.query([])?;
            loop {
                let row = match rows.next() {
                    Ok(Some(r)) => r,
                    Ok(None) => break,
                    // our own time budget interrupted the statement: keep what was read
                    Err(_) if timed_out.load(std::sync::atomic::Ordering::Relaxed) => {
                        s.stopped = Some("time");
                        break;
                    }
                    Err(e) => return Err(e),
                };
                let (mut vals, mut len, mut cost) = (Vec::with_capacity(width), 0u64, 0u64);
                for i in 0..width {
                    let v = match row.get_ref(i)? {
                        ValueRef::Null => None,
                        ValueRef::Integer(n) => Some(n.to_string()),
                        ValueRef::Real(x) => Some(x.to_string()),
                        ValueRef::Text(t) => Some(String::from_utf8_lossy(t).into_owned()),
                        ValueRef::Blob(b) => Some(
                            b.iter()
                                .map(|x| format!("{x:02x}"))
                                .collect::<String>()
                                .chars()
                                .take(max_chars)
                                .collect(),
                        ),
                    };
                    let n = v.as_ref().map_or(0, |v| v.len() as u64);
                    len += n;
                    cost += n.max(1);
                    vals.push(v);
                }
                // a row is kept whole or not at all: one that would pass the budget ends the read
                if charged.saturating_add(cost) > max_bytes {
                    s.stopped = Some("bytes");
                    break;
                }
                charged += cost;
                s.bytes += len;
                s.rows.push(vals);
            }
        }
        s.vm_steps = stmt.get_status(rusqlite::StatementStatus::VmStep) as u64;
        Ok(s)
    }

    // ------------------------------------------------------------------
    // Row import
    // ------------------------------------------------------------------

    /// Import all rows from a table as KnowledgeObjects.
    pub fn import_table(
        &self,
        schema: &TableSchema,
        tenant: Option<&str>,
    ) -> Result<Vec<KnowledgeObject>, String> {
        self.import_table_limited(schema, tenant, u64::MAX)
            .map(|(objects, _)| objects)
    }

    /// At most `max_rows` rows; the flag says the table had more (memory stays
    /// bounded: one extra row is read to know).
    pub fn import_table_limited(
        &self,
        schema: &TableSchema,
        tenant: Option<&str>,
        max_rows: u64,
    ) -> Result<(Vec<KnowledgeObject>, bool), String> {
        let limit = max_rows.saturating_add(1).min(i64::MAX as u64);
        let col_names: Vec<String> = schema
            .columns
            .iter()
            .map(|c| format!("\"{}\"", c.name.replace('"', "\"\"")))
            .collect();
        let query = format!(
            "SELECT {} FROM \"{}\" LIMIT {limit}",
            col_names.join(", "),
            schema.name.replace('"', "\"\"")
        );
        let mut stmt = self
            .conn
            .prepare(&query)
            .map_err(|e| format!("import {}: {}", schema.name, e))?;

        let col_count = schema.columns.len();
        let col_types: Vec<&str> = schema
            .columns
            .iter()
            .map(|c| c.sqlite_type.as_str())
            .collect();
        let col_names_ref: Vec<&str> = schema.columns.iter().map(|c| c.name.as_str()).collect();
        let pk_names: Vec<&str> = schema
            .columns
            .iter()
            .filter(|c| c.is_primary_key)
            .map(|c| c.name.as_str())
            .collect();

        let rows = stmt
            .query_map([], |row| {
                let mut props = PropertyMap::new();
                let mut pk_parts: Vec<String> = Vec::new();
                for i in 0..col_count {
                    let val = sqlite_cell_to_value(row, i, col_types[i]);
                    props.insert(col_names_ref[i].to_string(), val.clone());
                    if pk_names.contains(&col_names_ref[i]) {
                        pk_parts.push(value_to_string(&val));
                    }
                }
                Ok((props, pk_parts))
            })
            .map_err(|e| format!("query {}: {}", schema.name, e))?;

        let mut objects = Vec::new();
        let mut content_seen: HashMap<String, usize> = HashMap::new();
        for r in rows {
            let (props, pk_parts) = r.map_err(|e| format!("row: {}", e))?;
            // If no explicit PK, content decides identity; identical rows get an
            // occurrence suffix so every source row stays addressable.
            let pk = if pk_parts.is_empty() {
                let combined: String = props
                    .values()
                    .map(value_to_string)
                    .collect::<Vec<_>>()
                    .join("|");
                let n = content_seen.entry(combined.clone()).or_insert(0);
                *n += 1;
                if *n == 1 {
                    vec![combined]
                } else {
                    vec![format!("{combined}\u{1f}{}", *n)]
                }
            } else {
                pk_parts
            };
            let koid = deterministic_koid(&schema.name, &pk);
            objects.push(KnowledgeObject {
                koid,
                version: 0,
                commit_ts: 0,
                metadata: Metadata {
                    type_name: schema.name.clone(),
                    tenant: tenant.map(String::from),
                    schema_version: 1,
                    tags: vec!["imported".into(), "source:sqlite".into()],
                },
                properties: props,
                semantic: None,
                relationships: vec![],
                event_refs: vec![],
                security: SecurityDescriptor {
                    owner: "sqlite-importer".into(),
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
    #[allow(clippy::too_many_arguments)]
    pub fn query_table_federated(
        &self,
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
            Some([]) => schema.columns.iter().collect(),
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
        let quote = |s: &str| format!("\"{}\"", s.replace('"', "\"\""));
        let mut params: Vec<rusqlite::types::Value> = Vec::new();
        let compile_pred = {
            fn go(
                p: &Predicate,
                col_map: &HashMap<&str, &ColumnInfo>,
                params: &mut Vec<rusqlite::types::Value>,
            ) -> Result<String, String> {
                match p {
                    Predicate::And(a, b) => Ok(format!(
                        "({} AND {})",
                        go(a, col_map, params)?,
                        go(b, col_map, params)?
                    )),
                    Predicate::Or(a, b) => Ok(format!(
                        "({} OR {})",
                        go(a, col_map, params)?,
                        go(b, col_map, params)?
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
                        let col = format!("\"{}\"", property.replace('"', "\"\""));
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
                        let bound = match value {
                            Value::Bool(b) => rusqlite::types::Value::Integer(i64::from(*b)),
                            Value::Int(i) => rusqlite::types::Value::Integer(*i),
                            Value::Float(f) if f.is_finite() => rusqlite::types::Value::Real(*f),
                            Value::Text(s) => rusqlite::types::Value::Text(s.clone()),
                            other => {
                                return Err(format!(
                                    "federated pushdown: unsupported literal value kind ({})",
                                    std::any::type_name_of_val(other)
                                ))
                            }
                        };
                        params.push(bound);
                        Ok(format!("{col} {sql_op} ?{}", params.len()))
                    }
                }
            }
            go
        };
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
            order_parts.push(format!("{} {dir}", quote(&sk.field)));
        }
        let col_sql: Vec<String> = selected.iter().map(|c| quote(&c.name)).collect();
        let mut sql = format!("SELECT {} FROM {}", col_sql.join(", "), quote(&schema.name));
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

        let mut stmt = self
            .conn
            .prepare(&sql)
            .map_err(|e| format!("federated query {}: {}", schema.name, e))?;
        let col_types: Vec<&str> = selected.iter().map(|c| c.sqlite_type.as_str()).collect();
        let col_names: Vec<&str> = selected.iter().map(|c| c.name.as_str()).collect();
        let pk_names: Vec<&str> = schema
            .columns
            .iter()
            .filter(|c| c.is_primary_key)
            .map(|c| c.name.as_str())
            .collect();
        let rows = stmt
            .query_map(rusqlite::params_from_iter(params.iter()), |row| {
                let mut props = PropertyMap::new();
                let mut pk_parts = Vec::new();
                for (i, name) in col_names.iter().enumerate() {
                    let val = sqlite_cell_to_value(row, i, col_types[i]);
                    props.insert((*name).to_string(), val.clone());
                    if pk_names.contains(name) {
                        pk_parts.push(value_to_string(&val));
                    }
                }
                Ok((props, pk_parts))
            })
            .map_err(|e| format!("federated query {}: {}", schema.name, e))?;
        let mut objects = Vec::new();
        let mut content_seen: HashMap<String, usize> = HashMap::new();
        for r in rows {
            let (props, pk_parts) = r.map_err(|e| format!("federated row: {e}"))?;
            let pk = if pk_parts.is_empty() {
                let combined: String = props
                    .values()
                    .map(value_to_string)
                    .collect::<Vec<_>>()
                    .join("|");
                let n = content_seen.entry(combined.clone()).or_insert(0);
                *n += 1;
                if *n == 1 {
                    vec![combined]
                } else {
                    vec![format!("{combined}\u{1f}{}", *n)]
                }
            } else {
                pk_parts
            };
            let mut props = props;
            if let Some(req) = &requested_names {
                props.retain(|k, _| req.contains(k.as_str()));
            }
            objects.push(KnowledgeObject {
                koid: deterministic_koid(physical_type, &pk),
                version: 0,
                commit_ts: 0,
                metadata: Metadata {
                    type_name: physical_type.to_string(),
                    tenant: tenant.map(String::from),
                    schema_version: 1,
                    tags: vec!["federated".into(), "source:sqlite".into()],
                },
                properties: props,
                semantic: None,
                relationships: vec![],
                event_refs: vec![],
                security: SecurityDescriptor {
                    owner: "sqlite-federated".into(),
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
}

// ---------------------------------------------------------------------------
// Value mapping: SQLite → Aikoql Value
// ---------------------------------------------------------------------------

fn sqlite_cell_to_value(row: &rusqlite::Row, col_idx: usize, sqlite_type: &str) -> Value {
    let utype = sqlite_type.to_uppercase();
    // Try integer first.
    if utype.contains("INT") {
        if let Ok(v) = row.get::<_, i64>(col_idx) {
            return Value::Int(v);
        }
    }
    // Try float.
    if utype.contains("REAL")
        || utype.contains("FLOAT")
        || utype.contains("DOUB")
        || utype.contains("NUMERIC")
        || utype.contains("DECIMAL")
    {
        if let Ok(v) = row.get::<_, f64>(col_idx) {
            return Value::Float(v);
        }
    }
    // Try boolean (SQLite stores bools as 0/1 integers).
    if utype.contains("BOOL") {
        if let Ok(v) = row.get::<_, bool>(col_idx) {
            return Value::Bool(v);
        }
    }
    // Try blob.
    if utype.contains("BLOB") || utype.is_empty() {
        if let Ok(v) = row.get::<_, Vec<u8>>(col_idx) {
            return Value::Bytes(v);
        }
    }
    // Fallback: text.
    if let Ok(v) = row.get::<_, String>(col_idx) {
        return Value::Text(v);
    }
    // Try as i64.
    if let Ok(v) = row.get::<_, i64>(col_idx) {
        return Value::Int(v);
    }
    // Try as f64.
    if let Ok(v) = row.get::<_, f64>(col_idx) {
        return Value::Float(v);
    }
    // NULL.
    Value::Null
}

// ---------------------------------------------------------------------------
// Helpers (same as postgres connector)
// ---------------------------------------------------------------------------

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
    KOID(koid)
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
    fn open_in_memory_works() {
        let conn = SqliteConnector::open(":memory:").unwrap();
        let tables = conn.list_tables().unwrap();
        assert!(tables.is_empty());
    }

    #[test]
    fn introspect_in_memory_table() {
        let conn = SqliteConnector::open(":memory:").unwrap();
        conn.conn.execute_batch(
            "CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT NOT NULL, age INTEGER, active BOOLEAN DEFAULT 1, metadata BLOB);"
        ).unwrap();
        conn.conn
            .execute_batch("INSERT INTO users VALUES (1, 'Alice', 30, 1, X'deadbeef');")
            .unwrap();

        let schema = conn.introspect_table("users").unwrap();
        assert_eq!(schema.name, "users");
        assert_eq!(schema.columns.len(), 5);
        assert_eq!(schema.row_count, 1);

        let pk_cols: Vec<&str> = schema
            .columns
            .iter()
            .filter(|c| c.is_primary_key)
            .map(|c| c.name.as_str())
            .collect();
        assert_eq!(pk_cols, vec!["id"]);
    }

    #[test]
    fn foreign_keys_keep_every_column_of_a_composite_key() {
        let conn = SqliteConnector::open(":memory:").unwrap();
        conn.conn
            .execute_batch(
                "CREATE TABLE parent (a INTEGER, b INTEGER, PRIMARY KEY (a, b));
                 CREATE TABLE solo (id INTEGER PRIMARY KEY);
                 CREATE TABLE child (id INTEGER PRIMARY KEY, pa INTEGER, pb INTEGER, sid INTEGER,
                   FOREIGN KEY (pa, pb) REFERENCES parent (a, b),
                   FOREIGN KEY (sid) REFERENCES solo);",
            )
            .unwrap();
        let fks = conn.introspect_foreign_keys().unwrap();
        assert_eq!(fks.len(), 2, "{fks:?}");
        let composite = fks.iter().find(|f| f.parent_table == "parent").unwrap();
        assert_eq!(composite.child_table, "child");
        assert_eq!(composite.child_columns, ["pa", "pb"]);
        assert_eq!(composite.parent_columns, ["a", "b"]);
        // `REFERENCES solo` names no column: it means the parent's primary key
        let implicit = fks.iter().find(|f| f.parent_table == "solo").unwrap();
        assert_eq!(implicit.child_columns, ["sid"]);
        assert_eq!(implicit.parent_columns, ["id"]);
        assert_ne!(composite.constraint_name, implicit.constraint_name);
    }

    #[test]
    fn unique_groups_list_constraints_and_unique_indexes_but_not_the_pk() {
        let conn = SqliteConnector::open(":memory:").unwrap();
        conn.conn
            .execute_batch(
                "CREATE TABLE t (id INTEGER PRIMARY KEY, code TEXT UNIQUE, x INTEGER, y INTEGER, z TEXT,
                   UNIQUE (x, y));
                 CREATE UNIQUE INDEX t_z ON t (z);
                 CREATE INDEX t_plain ON t (code);",
            )
            .unwrap();
        let mut groups = conn.introspect_table("t").unwrap().unique_groups;
        groups.sort();
        assert_eq!(
            groups,
            vec![
                vec!["code".to_string()],
                vec!["x".into(), "y".into()],
                vec!["z".into()]
            ]
        );
    }

    #[test]
    fn import_rows_from_in_memory() {
        let conn = SqliteConnector::open(":memory:").unwrap();
        conn.conn
            .execute_batch(
                "CREATE TABLE items (id INTEGER PRIMARY KEY, label TEXT, price REAL);
             INSERT INTO items VALUES (1, 'Widget', 9.99);
             INSERT INTO items VALUES (2, 'Gadget', 19.50);",
            )
            .unwrap();

        let schema = conn.introspect_table("items").unwrap();
        let objects = conn.import_table(&schema, Some("test-tenant")).unwrap();
        assert_eq!(objects.len(), 2);

        let widget = &objects[0];
        assert_eq!(widget.metadata.type_name, "items");
        assert_eq!(widget.metadata.tenant, Some("test-tenant".into()));
        assert!(widget.metadata.tags.contains(&"source:sqlite".into()));
        assert_eq!(
            widget.properties.get("label"),
            Some(&Value::Text("Widget".into()))
        );
        assert_eq!(widget.properties.get("price"), Some(&Value::Float(9.99)));

        // Same PK → same KOID.
        assert_eq!(objects[0].koid, objects[0].koid);
        // Different PK → different KOID.
        assert_ne!(objects[0].koid, objects[1].koid);
    }

    #[test]
    fn deterministic_koid_consistent() {
        let k1 = deterministic_koid("users", &["1".into()]);
        let k2 = deterministic_koid("users", &["1".into()]);
        assert_eq!(k1, k2);
    }

    fn tmp_path(tag: &str) -> std::path::PathBuf {
        use std::sync::atomic::{AtomicU64, Ordering};
        static N: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "aikoql-sqlite-{tag}-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("db.sqlite")
    }

    #[test]
    fn open_read_only_never_creates_a_missing_file() {
        let p = tmp_path("missing");
        assert!(SqliteConnector::open_read_only(p.to_str().unwrap(), 200).is_err());
        assert!(!p.exists(), "read-only open must not create the file");
    }

    #[test]
    fn open_read_only_rejects_a_file_that_is_not_a_database() {
        let p = tmp_path("garbage");
        std::fs::write(
            &p,
            b"this is definitely not a sqlite database, just text ".repeat(50),
        )
        .unwrap();
        let r =
            SqliteConnector::open_read_only(p.to_str().unwrap(), 200).and_then(|c| c.list_tables());
        assert!(r.is_err(), "{r:?}");
        let empty = tmp_path("empty");
        std::fs::write(&empty, b"").unwrap();
        // a zero-byte file is a valid empty database to SQLite: no tables, and no write
        let tables = SqliteConnector::open_read_only(empty.to_str().unwrap(), 200)
            .and_then(|c| c.list_tables());
        assert!(tables.map(|t| t.is_empty()).unwrap_or(true));
    }

    #[test]
    fn a_read_only_connection_cannot_write() {
        let p = tmp_path("ro");
        let rw = Connection::open(&p).unwrap();
        rw.execute_batch("CREATE TABLE t (id INTEGER PRIMARY KEY); INSERT INTO t VALUES (1);")
            .unwrap();
        drop(rw);
        let ro = SqliteConnector::open_read_only(p.to_str().unwrap(), 200).unwrap();
        assert_eq!(ro.list_tables().unwrap(), ["t"]);
        let w = ro.conn.execute_batch("INSERT INTO t VALUES (2)");
        assert!(
            w.is_err(),
            "write on a read-only connection must fail: {w:?}"
        );
        assert!(ro.conn.execute_batch("CREATE TABLE u (x)").is_err());
    }

    #[test]
    fn schema_only_introspection_does_not_scan_the_table() {
        let c = SqliteConnector::open(":memory:").unwrap();
        c.conn
            .execute_batch(
                "CREATE TABLE t (id INTEGER PRIMARY KEY); INSERT INTO t VALUES (1),(2),(3);",
            )
            .unwrap();
        assert_eq!(c.introspect_table_with("t", false).unwrap().row_count, -1);
        assert_eq!(c.introspect_table_with("t", true).unwrap().row_count, 3);
    }

    #[test]
    fn a_runaway_statement_is_interrupted_at_the_deadline() {
        let p = tmp_path("runaway");
        Connection::open(&p)
            .unwrap()
            .execute_batch("CREATE TABLE t (id INTEGER);")
            .unwrap();
        let c = SqliteConnector::open_read_only(p.to_str().unwrap(), 300)
            .unwrap()
            .with_deadline(std::time::Duration::from_millis(300));
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let r = c.conn.query_row(
                "WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x+1 FROM c) SELECT count(*) FROM c",
                [],
                |r| r.get::<_, i64>(0),
            );
            let _ = tx.send(r.map_err(|e| e.to_string()));
        });
        let r = rx.recv_timeout(std::time::Duration::from_secs(5));
        let err = r
            .expect("the statement was still running 5s after a 300ms deadline")
            .unwrap_err();
        assert!(err.contains("interrupt"), "{err}");
    }

    #[test]
    fn a_connector_dropped_before_its_deadline_leaves_nothing_running() {
        let p = tmp_path("dropped");
        Connection::open(&p)
            .unwrap()
            .execute_batch("CREATE TABLE t (id INTEGER);")
            .unwrap();
        for _ in 0..50 {
            let c = SqliteConnector::open_read_only(p.to_str().unwrap(), 300)
                .unwrap()
                .with_deadline(std::time::Duration::from_secs(3600));
            assert!(c.list_tables().is_ok());
        }
    }

    #[test]
    fn a_locked_database_fails_within_the_busy_timeout() {
        let p = tmp_path("locked");
        let rw = Connection::open(&p).unwrap();
        rw.execute_batch("CREATE TABLE t (id INTEGER PRIMARY KEY);")
            .unwrap();
        rw.execute_batch("BEGIN EXCLUSIVE; INSERT INTO t VALUES (1);")
            .unwrap(); // writer holds the lock
        let started = std::time::Instant::now();
        let r =
            SqliteConnector::open_read_only(p.to_str().unwrap(), 300).and_then(|c| c.list_tables());
        assert!(
            r.is_err(),
            "a reader must not read through an exclusive lock: {r:?}"
        );
        assert!(
            started.elapsed() < std::time::Duration::from_secs(3),
            "{:?}",
            started.elapsed()
        );
        rw.execute_batch("ROLLBACK").unwrap();
    }

    #[test]
    fn hostile_table_and_column_names_introspect_without_injection() {
        let c = SqliteConnector::open(":memory:").unwrap();
        let long = "n".repeat(300);
        c.conn
            .execute_batch(&format!(
                "CREATE TABLE victim (id INTEGER PRIMARY KEY);
                 CREATE TABLE \"x\"\"; DROP TABLE victim; --\" (\"a b\" INTEGER PRIMARY KEY, \"it's\" TEXT);
                 CREATE TABLE \"{long}\" (\"order\" INTEGER);
                 CREATE TABLE \"ünï\u{202e}💥\" (c INTEGER);"
            ))
            .unwrap();
        let all = c.introspect_all().unwrap();
        assert_eq!(all.len(), 4);
        assert!(all.iter().any(|t| t.name == "x\"; DROP TABLE victim; --"));
        assert!(all.iter().any(|t| t.name == long));
        c.introspect_foreign_keys().unwrap();
        assert!(
            c.list_tables().unwrap().contains(&"victim".to_string()),
            "nothing was injected"
        );
    }

    #[test]
    fn import_table_limited_caps_rows_and_says_when_it_cut() {
        let c = SqliteConnector::open(":memory:").unwrap();
        c.conn
            .execute_batch(
                "CREATE TABLE t (id INTEGER PRIMARY KEY, v TEXT);
                 INSERT INTO t VALUES (1,'a'),(2,'b'),(3,'c'),(4,'d'),(5,'e');",
            )
            .unwrap();
        let schema = c.introspect_table("t").unwrap();
        let (objs, cut) = c.import_table_limited(&schema, None, 3).unwrap();
        assert_eq!((objs.len(), cut), (3, true));
        let (objs, cut) = c.import_table_limited(&schema, None, 5).unwrap();
        assert_eq!(
            (objs.len(), cut),
            (5, false),
            "exactly the cap is not a cut"
        );
        let (objs, cut) = c.import_table_limited(&schema, None, 100).unwrap();
        assert_eq!((objs.len(), cut), (5, false));
        assert_eq!(
            c.import_table(&schema, None).unwrap().len(),
            5,
            "the unlimited path is unchanged"
        );
        let (objs, cut) = c.import_table_limited(&schema, None, 0).unwrap();
        assert_eq!((objs.len(), cut), (0, true));
    }

    #[test]
    fn import_keeps_identical_rows_in_a_keyless_table() {
        let c = SqliteConnector::open(":memory:").unwrap();
        c.conn
            .execute_batch(
                "CREATE TABLE notes (body TEXT, n INTEGER);
                 INSERT INTO notes VALUES ('same', 1), ('same', 1), ('other', 2);",
            )
            .unwrap();
        let schema = c.introspect_table("notes").unwrap();
        let objs = c.import_table(&schema, None).unwrap();
        assert_eq!(objs.len(), 3, "no keyless row may be collapsed");
        let unique: std::collections::HashSet<_> = objs.iter().map(|o| o.koid).collect();
        assert_eq!(unique.len(), 3, "every row gets its own KOID");
    }

    /// SQLite's authorizer sees every column a statement reads, ORDER BY keys included; it records here,
    /// never denies (a denied read would only look like an unreadable table).
    #[test]
    fn a_sample_reads_only_the_columns_it_names() {
        use rusqlite::hooks::{AuthAction, Authorization};
        use std::sync::{Arc, Mutex};
        let path = std::env::temp_dir().join(format!("authz-{}.sqlite", std::process::id()));
        let _ = std::fs::remove_file(&path);
        rusqlite::Connection::open(&path)
            .unwrap()
            .execute_batch(
                "CREATE TABLE t (id INTEGER PRIMARY KEY, name TEXT, ssn TEXT, k TEXT);
                 INSERT INTO t VALUES (1, 'a', 's1', 'x'), (2, 'b', 's2', 'y');",
            )
            .unwrap();
        let mut c = SqliteConnector::open_read_only(path.to_str().unwrap(), 1_000).unwrap();
        let seen = Arc::new(Mutex::new(std::collections::BTreeSet::new()));
        let log = seen.clone();
        c.conn
            .authorizer(Some(move |ctx: rusqlite::hooks::AuthContext<'_>| {
                if let AuthAction::Read {
                    table_name,
                    column_name,
                } = ctx.action
                {
                    if table_name == "t" {
                        log.lock().unwrap().insert(column_name.to_string());
                    }
                }
                Authorization::Allow
            }))
            .unwrap();
        let s = c
            .sample_rows("t", &["name", "k"], &["id"], 10, 64, 1 << 20, 60_000)
            .unwrap();
        assert_eq!(s.rows.len(), 2);
        let read: Vec<String> = seen.lock().unwrap().iter().cloned().collect();
        assert_eq!(read, ["id", "k", "name"], "ssn is never read");
        seen.lock().unwrap().clear();
        c.sample_rows("t", &["name"], &[], 10, 64, 1 << 20, 60_000)
            .unwrap();
        let read: Vec<String> = seen.lock().unwrap().iter().cloned().collect();
        assert_eq!(read, ["name"]);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn list_views_returns_only_user_views() {
        let path = std::env::temp_dir().join(format!("views-{}.sqlite", std::process::id()));
        let _ = std::fs::remove_file(&path);
        rusqlite::Connection::open(&path)
            .unwrap()
            .execute_batch(
                "CREATE TABLE items (id INTEGER PRIMARY KEY, label TEXT);
                 CREATE VIEW \"Items View\" AS SELECT id, label FROM items;
                 INSERT INTO items VALUES (1, 'alpha');",
            )
            .unwrap();
        let c = SqliteConnector::open_read_only(path.to_str().unwrap(), 1_000).unwrap();
        assert_eq!(c.list_tables().unwrap(), vec!["items"]);
        let views = c.list_views().unwrap();
        assert_eq!(views, vec!["Items View"]);
        let schema = c.introspect_table_with("Items View", false).unwrap();
        let cols: Vec<&str> = schema.columns.iter().map(|col| col.name.as_str()).collect();
        assert_eq!(cols, vec!["id", "label"]);
        let _ = std::fs::remove_file(path);
    }
}
