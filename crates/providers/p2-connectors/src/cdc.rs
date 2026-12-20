//! Shared incremental / watermark / CDC cursor contract for P2 connectors.

use crate::{is_safe_ident, ConnectorError};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum SyncMode {
    /// Full bounded snapshot scan.
    Full,
    /// Incremental pull using a strictly validated watermark column.
    Incremental {
        watermark_column: String,
        since: Option<String>,
    },
    /// Change-data-capture offset cursor (connector-specific opaque token).
    Cdc { offset: Option<String> },
}

impl SyncMode {
    pub fn validate(&self) -> Result<(), ConnectorError> {
        match self {
            Self::Full => Ok(()),
            Self::Incremental {
                watermark_column,
                since,
            } => {
                if !is_safe_ident(watermark_column) {
                    return Err(ConnectorError::InvalidConfig(
                        "watermark_column must be a safe ASCII identifier".into(),
                    ));
                }
                if let Some(s) = since {
                    if s.is_empty() || s.len() > 256 || s.chars().any(char::is_control) {
                        return Err(ConnectorError::InvalidConfig(
                            "incremental watermark 'since' must be 1..=256 printable chars".into(),
                        ));
                    }
                }
                Ok(())
            }
            Self::Cdc { offset } => {
                if let Some(o) = offset {
                    if o.is_empty() || o.len() > 1024 || o.chars().any(char::is_control) {
                        return Err(ConnectorError::InvalidConfig(
                            "CDC offset must be 1..=1024 printable chars".into(),
                        ));
                    }
                }
                Ok(())
            }
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CursorState {
    pub source: String,
    pub container: String,
    pub watermark_column: Option<String>,
    pub last_value: Option<String>,
    pub cdc_offset: Option<String>,
    pub rows_seen: u64,
}

impl CursorState {
    /// Advance a watermark cursor monotonically (rejects backwards regression).
    pub fn advance_watermark(&mut self, next: &str) -> Result<(), ConnectorError> {
        if next.is_empty() || next.len() > 256 || next.chars().any(char::is_control) {
            return Err(ConnectorError::InvalidConfig(
                "next watermark value must be 1..=256 printable chars".into(),
            ));
        }
        if let Some(prev) = &self.last_value {
            if next < prev.as_str() {
                return Err(ConnectorError::InvalidConfig(
                    "watermark cursor regression refused".into(),
                ));
            }
        }
        self.last_value = Some(next.to_owned());
        Ok(())
    }
}
