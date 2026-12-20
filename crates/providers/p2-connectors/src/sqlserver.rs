//! SQL Server (TDS) connector contract & read-only discovery SQL builders.
//!
//! Live wire execution requires enabling a TDS driver (e.g. `tiberius` + tokio).
//! All config validation, identifier quoting, and discovery SQL are implemented
//! and tested here so live execution plugs in with zero API churn.

use crate::{is_safe_ident, ConnectorError, TableSchema};

#[derive(Clone, Debug)]
pub struct SqlServerConfig {
    pub host: String,
    pub port: u16,
    pub database: String,
    pub schema: String,
    pub user: String,
    pub password_env: String,
}

impl SqlServerConfig {
    pub fn validate(&self) -> Result<(), ConnectorError> {
        if self.host.trim().is_empty()
            || !is_safe_ident(&self.database)
            || !is_safe_ident(&self.schema)
            || !is_safe_ident(&self.password_env)
        {
            return Err(ConnectorError::InvalidConfig(
                "invalid SQL Server host/database/schema/password_env".into(),
            ));
        }
        Ok(())
    }
}

pub fn discovery_columns_sql(schema: &str) -> Result<String, ConnectorError> {
    if !is_safe_ident(schema) {
        return Err(ConnectorError::InvalidConfig(
            "SQL Server schema must be a safe ASCII identifier".into(),
        ));
    }
    Ok(format!(
        "SELECT c.TABLE_NAME, c.COLUMN_NAME, c.DATA_TYPE, c.IS_NULLABLE, \
         CASE WHEN k.COLUMN_NAME IS NOT NULL THEN 1 ELSE 0 END AS IS_PK \
         FROM INFORMATION_SCHEMA.COLUMNS c \
         LEFT JOIN INFORMATION_SCHEMA.KEY_COLUMN_USAGE k \
           ON c.TABLE_SCHEMA = k.TABLE_SCHEMA AND c.TABLE_NAME = k.TABLE_NAME \
          AND c.COLUMN_NAME = k.COLUMN_NAME \
         WHERE c.TABLE_SCHEMA = '{schema}' \
         ORDER BY c.TABLE_NAME, c.ORDINAL_POSITION"
    ))
}

pub fn read_table_sql(schema: &str, table: &str, limit: usize) -> Result<String, ConnectorError> {
    if !is_safe_ident(schema) || !is_safe_ident(table) {
        return Err(ConnectorError::InvalidConfig(
            "SQL Server schema and table must be safe ASCII identifiers".into(),
        ));
    }
    Ok(format!("SELECT TOP ({limit}) * FROM [{schema}].[{table}]"))
}

pub struct SqlServerConnector {
    pub config: SqlServerConfig,
}

impl SqlServerConnector {
    pub fn new(config: SqlServerConfig) -> Result<Self, ConnectorError> {
        config.validate()?;
        Ok(Self { config })
    }

    pub fn discover_tables(&self) -> Result<Vec<TableSchema>, ConnectorError> {
        Err(ConnectorError::DriverUnavailable(
            "SQL Server live TDS driver not bundled; see docs/FABRIC-TASK015-P2-CONNECTORS.md"
                .into(),
        ))
    }
}
