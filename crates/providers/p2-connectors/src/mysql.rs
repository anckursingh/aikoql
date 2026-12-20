//! MySQL / MariaDB read-only schema discovery & bounded table reader (`mysql 28`).

use crate::{is_safe_ident, map_sql_type, scrub_secret, ColumnSchema, ConnectorError, TableSchema};
use mysql::prelude::Queryable;
use mysql::{OptsBuilder, Pool, Value as MyVal};
use serde_json::{Number, Value};
use std::collections::BTreeMap;

#[derive(Clone, Debug)]
pub struct MySqlConfig {
    pub host: String,
    pub port: u16,
    pub database: String,
    pub user: String,
    /// Password loaded from an environment variable by caller.
    pub password: String,
}

pub struct MySqlConnector {
    pool: Pool,
    database: String,
    password: String,
}

impl MySqlConnector {
    pub fn connect(cfg: MySqlConfig) -> Result<Self, ConnectorError> {
        if cfg.host.trim().is_empty()
            || cfg.database.trim().is_empty()
            || !is_safe_ident(&cfg.database)
        {
            return Err(ConnectorError::InvalidConfig(
                "host and safe ASCII database name are required".into(),
            ));
        }
        let opts = OptsBuilder::new()
            .ip_or_hostname(Some(cfg.host))
            .tcp_port(cfg.port)
            .db_name(Some(cfg.database.clone()))
            .user(Some(cfg.user))
            .pass(Some(cfg.password.clone()));
        let pool = Pool::new(opts)
            .map_err(|e| ConnectorError::Network(scrub_secret(&e.to_string(), &[&cfg.password])))?;
        Ok(Self {
            pool,
            database: cfg.database,
            password: cfg.password,
        })
    }

    pub fn discover_tables(&self) -> Result<Vec<TableSchema>, ConnectorError> {
        let mut conn = self.pool.get_conn().map_err(|e| {
            ConnectorError::Network(scrub_secret(&e.to_string(), &[&self.password]))
        })?;
        let tables: Vec<(String, Option<u64>)> = conn
            .exec(
                "SELECT TABLE_NAME, TABLE_ROWS FROM INFORMATION_SCHEMA.TABLES \
                 WHERE TABLE_SCHEMA = ? AND TABLE_TYPE = 'BASE TABLE' ORDER BY TABLE_NAME",
                (&self.database,),
            )
            .map_err(|e| {
                ConnectorError::QueryFailed(scrub_secret(&e.to_string(), &[&self.password]))
            })?;

        let mut out = Vec::with_capacity(tables.len());
        for (table_name, row_est) in tables {
            let cols: Vec<(String, String, String, String)> = conn
                .exec(
                    "SELECT COLUMN_NAME, DATA_TYPE, IS_NULLABLE, COLUMN_KEY \
                     FROM INFORMATION_SCHEMA.COLUMNS \
                     WHERE TABLE_SCHEMA = ? AND TABLE_NAME = ? ORDER BY ORDINAL_POSITION",
                    (&self.database, &table_name),
                )
                .map_err(|e| {
                    ConnectorError::QueryFailed(scrub_secret(&e.to_string(), &[&self.password]))
                })?;
            let mut primary_key = Vec::new();
            let columns = cols
                .into_iter()
                .map(|(name, dtype, nullable, ckey)| {
                    let is_pk = ckey == "PRI";
                    if is_pk {
                        primary_key.push(name.clone());
                    }
                    ColumnSchema {
                        name,
                        canonical_type: map_sql_type(&dtype).to_owned(),
                        source_type: dtype,
                        nullable: nullable == "YES",
                        in_primary_key: is_pk,
                    }
                })
                .collect();
            out.push(TableSchema {
                name: table_name,
                columns,
                primary_key,
                row_count_estimate: row_est,
            });
        }
        Ok(out)
    }

    pub fn read_table(
        &self,
        table: &str,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<BTreeMap<String, Value>>, ConnectorError> {
        if !is_safe_ident(table) {
            return Err(ConnectorError::InvalidConfig(
                "table name must be a safe ASCII identifier".into(),
            ));
        }
        let sql = format!(
            "SELECT * FROM `{}`.`{}` LIMIT ? OFFSET ?",
            self.database, table
        );
        let mut conn = self.pool.get_conn().map_err(|e| {
            ConnectorError::Network(scrub_secret(&e.to_string(), &[&self.password]))
        })?;
        let rows: Vec<mysql::Row> =
            conn.exec(&sql, (limit as u64, offset as u64))
                .map_err(|e| {
                    ConnectorError::QueryFailed(scrub_secret(&e.to_string(), &[&self.password]))
                })?;
        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            let mut map = BTreeMap::new();
            for (idx, col) in row.columns_ref().iter().enumerate() {
                let name = col.name_str().into_owned();
                let val =
                    mysql_to_json(row.get_opt(idx).and_then(Result::ok).unwrap_or(MyVal::NULL));
                map.insert(name, val);
            }
            out.push(map);
        }
        Ok(out)
    }
}

fn mysql_to_json(v: MyVal) -> Value {
    match v {
        MyVal::NULL => Value::Null,
        MyVal::Bytes(b) => Value::String(String::from_utf8_lossy(&b).into_owned()),
        MyVal::Int(i) => Value::Number(i.into()),
        MyVal::UInt(u) => Value::Number(u.into()),
        MyVal::Float(f) => Number::from_f64(f as f64)
            .map(Value::Number)
            .unwrap_or(Value::Null),
        MyVal::Double(d) => Number::from_f64(d)
            .map(Value::Number)
            .unwrap_or(Value::Null),
        MyVal::Date(y, m, d, h, min, s, _) => {
            Value::String(format!("{y:04}-{m:02}-{d:02}T{h:02}:{min:02}:{s:02}Z"))
        }
        MyVal::Time(neg, d, h, m, s, _) => {
            let sign = if neg { "-" } else { "" };
            Value::String(format!("{sign}{d}d {h:02}:{m:02}:{s:02}"))
        }
    }
}

/// Safe SQL builder for unit testing without requiring a live MySQL server.
pub fn build_read_sql(database: &str, table: &str) -> Result<String, ConnectorError> {
    if !is_safe_ident(database) || !is_safe_ident(table) {
        return Err(ConnectorError::InvalidConfig(
            "database and table must be safe ASCII identifiers".into(),
        ));
    }
    Ok(format!(
        "SELECT * FROM `{database}`.`{table}` LIMIT ? OFFSET ?"
    ))
}
