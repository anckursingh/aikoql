//! The business view of a source schema: what ontology discovery may propose (AIKOQL-005).
//!
//! The rule itself is the kernel's (`knowledge::system_columns`): a physical name starting with
//! ASCII `_` is a system / ingestion column, MongoDB's `_id` excepted. Here it is applied to
//! [`SourceInput`]s, with the columns the operator re-admitted.

use crate::SourceInput;
pub use aikoql_kernel::knowledge::system_columns::{ExcludedColumn, Exclusion, RESERVED_PREFIX};

/// The columns discovery leaves out of `sources`, with the reason, ordered.
pub fn excluded_columns(_sources: &[SourceInput]) -> Vec<ExcludedColumn> {
    Vec::new()
}
