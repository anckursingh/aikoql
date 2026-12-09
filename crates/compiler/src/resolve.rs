//! Semantic compilation: a query over an ontology class becomes one plan per mapped source, each
//! written in that source's physical names, plus what a caller needs to show canonical names
//! and explain the plan.

use aikoql_kernel::ir::IrPlan;
use aikoql_kernel::knowledge::ontology::{OntologyIdentity, OntologyRegistry};
use aikoql_kernel::lifecycle::schema::SchemaRegistry;
use std::collections::BTreeMap;

/// The source a plan reads and how its names relate to the class's.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MappingUsed {
    pub source: String,
    pub physical_type: String,
    pub class: String,
    /// Canonical property → this source's physical column. When several columns claim one
    /// canonical name, the lexicographically first is the one the plan reads.
    pub physical_of: BTreeMap<String, String>,
}

/// One plan to run, and the mapping it reads through (None: the query named a physical type
/// or a class with no mappings, so the plan is exactly what was written).
#[derive(Clone, Debug, PartialEq)]
pub struct SemanticPlan {
    pub plan: IrPlan,
    pub mapping: Option<MappingUsed>,
}

/// Something about the query worth telling its author; the query still runs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QueryWarning {
    pub code: &'static str,
    pub message: String,
}

/// A compiled query: its plans, the class it named, warnings, and the ontology version.
#[derive(Clone, Debug, PartialEq)]
pub struct SemanticCompile {
    pub plans: Vec<SemanticPlan>,
    /// The class MATCH named, by its name or a term's (None: a physical type or no ontology).
    pub class: Option<String>,
    pub warnings: Vec<QueryWarning>,
    pub ontology: Option<OntologyIdentity>,
}

/// Compile `source` against `ontology` for the caller, resolving classes and their terms.
pub fn compile_semantic(
    source: &str,
    subject: &str,
    roles: &[String],
    tenant: Option<&str>,
    registry: &SchemaRegistry,
    ontology: &OntologyRegistry,
) -> Result<SemanticCompile, String> {
    let plans = crate::parser::compile_with_ontology_scoped(
        source,
        subject,
        roles,
        tenant,
        registry,
        Some(ontology),
    )?;
    Ok(SemanticCompile {
        plans: plans
            .into_iter()
            .map(|plan| SemanticPlan {
                plan,
                mapping: None,
            })
            .collect(),
        class: None,
        warnings: vec![],
        ontology: None,
    })
}
