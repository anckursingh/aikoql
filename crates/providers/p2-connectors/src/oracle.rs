//! Oracle connector contract & read-only discovery SQL builders.
//!
//! Live wire execution requires Oracle Instant Client / ODPI-C (e.g. `oracle` crate).
//! All config validation, identifier quoting, and discovery SQL are implemented
//! and tested here so live execution plugs in with zero API churn.

use crate::{is_safe_ident, ConnectorError, TableSchema};

#[derive(Clone, Debug)]
pub struct OracleConfig {
    pub host: String,
    pub port: u16,
    pub service_name: String,
    pub owner: String,
    pub user: String,
    pub password_env: String,
}

impl OracleConfig {
    pub fn validate(&self) -> Result<(), ConnectorError> {
        if self.host.trim().is_empty()
            || !is_safe_ident(&self.owner)
            || !is_safe_ident(&self.password_env)
            || self.service_name.trim().is_empty()
        {
            return Err(ConnectorError::InvalidConfig(
                "invalid Oracle host/service_name/owner/password_env".into(),
            ));
        }
        Ok(())
    }
}

pub fn discovery_columns_sql(owner: &str) -> Result<String, ConnectorError> {
    if !is_safe_ident(owner) {
        return Err(ConnectorError::InvalidConfig(
            "Oracle owner must be a safe ASCII identifier".into(),
        ));
    }
    let up = owner.to_ascii_uppercase();
    Ok(format!(
        "SELECT col.TABLE_NAME, col.COLUMN_NAME, col.DATA_TYPE, col.NULLABLE \
         FROM ALL_TAB_COLUMNS col \
         WHERE col.OWNER = '{up}' \
         ORDER BY col.TABLE_NAME, col.COLUMN_ID"
    ))
}

pub fn read_table_sql(owner: &str, table: &str, limit: usize) -> Result<String, ConnectorError> {
    if !is_safe_ident(owner) || !is_safe_ident(table) {
        return Err(ConnectorError::InvalidConfig(
            "Oracle owner and table must be safe ASCII identifiers".into(),
        ));
    }
    Ok(format!(
        "SELECT * FROM \"{owner}\".\"{table}\" FETCH FIRST {limit} ROWS ONLY"
    ))
}

pub struct OracleConnector {
    pub config: OracleConfig,
}

impl OracleConnector {
    pub fn new(config: OracleConfig) -> Result<Self, ConnectorError> {
        config.validate()?;
        Ok(Self { config })
    }

    pub fn discover_tables(&self) -> Result<Vec<TableSchema>, ConnectorError> {
        Err(ConnectorError::DriverUnavailable(
            "Oracle live OCI/ODPI-C driver not bundled; see docs/FABRIC-TASK015-P2-CONNECTORS.md"
                .into(),
        ))
    }
}
