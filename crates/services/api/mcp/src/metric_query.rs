//! Metric questions over the scope's published ontology (C8: stubs for the RED step).

use aikoql_kernel::knowledge::metric::Literal;
use aikoql_kernel::knowledge::metric_plan::{FilterOp, Question};
use aikoql_kernel::metric_exec::Limits;
use aikoql_kernel::Kernel;
use serde_json::{json, Value as J};

use crate::tool_registry::INVALID_ARGUMENT;

pub(crate) fn install(_limits: Limits) {}

pub(crate) fn tool_metric_query(_k: &Kernel, _args: &J, _db_path: &str) -> Result<J, String> {
    Err("not implemented".into())
}

pub(crate) fn tool_metric_answerable(_k: &Kernel, _args: &J, _db_path: &str) -> Result<J, String> {
    Err("not implemented".into())
}

fn parse(_args: &J) -> Result<(Question, Limits), String> {
    Err("not implemented".into())
}

#[allow(dead_code)]
fn unused(_: FilterOp, _: Literal) -> J {
    json!(INVALID_ARGUMENT)
}

#[cfg(test)]
mod tests;
