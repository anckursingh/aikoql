//! The validation stages for an ontology's terms, metrics, dimensions, rules and constraints.
//!
//! Every finding is a [`Diagnostic`]: a stable code, the section and the item's position. None
//! carries a name, literal or stored value, so a finding may be shown to any caller.

use crate::knowledge::definitions::{ConstraintCheck, SemanticRef};
use crate::knowledge::diagnostics::{Diagnostic, Severity};
use crate::knowledge::kom::{KError, KResult};
use crate::knowledge::metric::MetricExpr;
use crate::knowledge::ontology::OntologyDef;
use std::collections::BTreeSet;

/// The sections in their reporting order.
const ORDER: [&str; 5] = ["terms", "metrics", "dimensions", "rules", "constraints"];

/// Collects findings, one per (code, section, item).
struct Findings(BTreeSet<(usize, usize, &'static str)>);

impl Findings {
    fn add(&mut self, code: &'static str, section: &str, item: usize) {
        let s = ORDER
            .iter()
            .position(|x| *x == section)
            .expect("a section in the order");
        self.0.insert((s, item, code));
    }
}

/// Every finding, ordered by section, then item, then code.
pub(crate) fn diagnostics(def: &OntologyDef) -> Vec<Diagnostic> {
    let mut f = Findings(BTreeSet::new());
    structure(def, &mut f);
    for (i, code) in crate::knowledge::metric_check::check(def).codes {
        f.add(code, "metrics", i);
    }
    f.0.into_iter()
        .map(|(s, i, code)| {
            Diagnostic::new(code, None, ORDER[s])
                .expect("a code and section in the table")
                .at(i)
        })
        .collect()
}

/// `Err` naming the first error, when there is one.
pub(crate) fn refuse_errors(ds: &[Diagnostic]) -> KResult<()> {
    let errors: Vec<&Diagnostic> = ds
        .iter()
        .filter(|d| d.severity() == Severity::Error)
        .collect();
    match errors.as_slice() {
        [] => Ok(()),
        [one] => Err(KError::InvalidObject(one.to_string())),
        [first, rest @ ..] => Err(KError::InvalidObject(format!(
            "{first} (and {} more)",
            rest.len()
        ))),
    }
}

// ---- stage 1: structure ----------------------------------------------------------------------

fn well_formed_id(id: &str) -> bool {
    let mut b = id.bytes();
    id.len() <= 128
        && b.next().is_some_and(|c| c.is_ascii_alphabetic())
        && b.all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'.' | b':' | b'-'))
}

fn blank(s: &str) -> bool {
    s.trim().is_empty()
}

/// Whether `class` has `property`, itself or through its parents.
pub(crate) fn has_property(def: &OntologyDef, class: &str, property: &str) -> bool {
    let mut seen = BTreeSet::new();
    let mut cur = Some(class);
    while let Some(c) = cur {
        if !seen.insert(c) {
            return false;
        }
        let Some(cd) = def.classes.get(c) else {
            return false;
        };
        if cd.properties.iter().any(|p| p == property) {
            return true;
        }
        cur = cd.parent.as_deref();
    }
    false
}

pub(crate) fn resolves(def: &OntologyDef, r: &SemanticRef) -> bool {
    match r {
        SemanticRef::Class(c) => def.classes.contains_key(c),
        SemanticRef::Property { class, property } => has_property(def, class, property),
        SemanticRef::Relationship { name, domain } => match domain {
            Some(_) => def.relationship(name, domain.as_deref()).is_some(),
            None => def.relationships_named(name).next().is_some(),
        },
        SemanticRef::Metric(id) => def.metrics.iter().any(|m| &m.id == id),
        SemanticRef::Dimension(id) => def.dimensions.iter().any(|d| &d.id == id),
    }
}

/// Every node of an expression, without recursion.
pub(crate) fn nodes(e: &MetricExpr) -> Vec<&MetricExpr> {
    let mut out = Vec::new();
    let mut stack = vec![e];
    while let Some(n) = stack.pop() {
        out.push(n);
        match n {
            MetricExpr::Arith { left, right, .. } | MetricExpr::Compare { left, right, .. } => {
                stack.push(right);
                stack.push(left);
            }
            MetricExpr::And(args) | MetricExpr::Or(args) | MetricExpr::Call { args, .. } => {
                stack.extend(args.iter().rev())
            }
            MetricExpr::Not(a) => stack.push(a),
            MetricExpr::If {
                cond,
                then,
                otherwise,
            } => {
                stack.push(otherwise);
                stack.push(then);
                stack.push(cond);
            }
            MetricExpr::Agg { arg, filter, .. } => {
                if let Some(f) = filter {
                    stack.push(f);
                }
                stack.push(arg);
            }
            MetricExpr::Property { .. } | MetricExpr::Literal { .. } | MetricExpr::Metric(_) => {}
        }
    }
    out
}

/// Whether every class, property and metric an expression names exists.
fn expr_resolves(def: &OntologyDef, e: &MetricExpr) -> bool {
    nodes(e).into_iter().all(|n| match n {
        MetricExpr::Property { class, property } => has_property(def, class, property),
        MetricExpr::Metric(id) => def.metrics.iter().any(|m| &m.id == id),
        _ => true,
    })
}

/// Ids: well formed, and unique within their section.
fn ids<'a>(f: &mut Findings, section: &str, ids: impl Iterator<Item = &'a str>) {
    let mut seen = BTreeSet::new();
    for (i, id) in ids.enumerate() {
        if !well_formed_id(id) {
            f.add("ONT-STRUCT-005", section, i);
        }
        if !seen.insert(id) {
            f.add("ONT-STRUCT-006", section, i);
        }
    }
}

fn structure(def: &OntologyDef, f: &mut Findings) {
    let dim = |id: &String| def.dimensions.iter().any(|d| &d.id == id);
    let missing = |r: &SemanticRef| !resolves(def, r);

    ids(f, "terms", def.terms.iter().map(|t| t.id.as_str()));
    for (i, t) in def.terms.iter().enumerate() {
        if blank(&t.label) || t.aliases.iter().any(|a| blank(&a.text)) {
            f.add("ONT-STRUCT-008", "terms", i);
        }
        if missing(&t.refers_to) {
            f.add("ONT-STRUCT-007", "terms", i);
        }
    }

    ids(f, "metrics", def.metrics.iter().map(|m| m.id.as_str()));
    for (i, m) in def.metrics.iter().enumerate() {
        if blank(&m.name) || m.aliases.iter().any(|a| blank(&a.text)) {
            f.add("ONT-STRUCT-008", "metrics", i);
        }
        let semi_over = match &m.aggregation {
            Some(crate::knowledge::definitions::Aggregation::SemiAdditive {
                non_additive_over,
            }) => non_additive_over.as_slice(),
            _ => &[],
        };
        if m.grain.iter().any(missing)
            || !m.dimensions.iter().all(dim)
            || !semi_over.iter().all(dim)
            || m.time.as_ref().is_some_and(|t| missing(&t.time))
            || !expr_resolves(def, &m.expression)
            || !m.filters.iter().all(|e| expr_resolves(def, e))
        {
            f.add("ONT-STRUCT-007", "metrics", i);
        }
        if m.aggregation.is_none() || m.on_empty.is_none() {
            f.add("ONT-METRIC-001", "metrics", i);
        }
    }

    ids(
        f,
        "dimensions",
        def.dimensions.iter().map(|d| d.id.as_str()),
    );
    for (i, d) in def.dimensions.iter().enumerate() {
        if blank(&d.name)
            || d.aliases.iter().any(|a| blank(&a.text))
            || d.levels.iter().any(|l| blank(&l.name))
        {
            f.add("ONT-STRUCT-008", "dimensions", i);
        }
        if missing(&d.property) || d.levels.iter().any(|l| missing(&l.property)) {
            f.add("ONT-STRUCT-007", "dimensions", i);
        }
    }

    ids(f, "rules", def.rules.iter().map(|r| r.id.as_str()));
    for (i, r) in def.rules.iter().enumerate() {
        if blank(&r.name) || blank(&r.statement) {
            f.add("ONT-STRUCT-008", "rules", i);
        }
        let known = |c: &String| def.constraints.iter().any(|k| &k.id == c);
        if missing(&r.applies_to) || !r.constraints.iter().all(known) {
            f.add("ONT-STRUCT-007", "rules", i);
        }
    }

    ids(
        f,
        "constraints",
        def.constraints.iter().map(|c| c.id.as_str()),
    );
    for (i, c) in def.constraints.iter().enumerate() {
        let (empty, unresolved) = match &c.check {
            ConstraintCheck::AllowedValues { property, values } => (
                values.is_empty() || values.iter().any(|v| blank(v)),
                missing(property),
            ),
            ConstraintCheck::Required { property } | ConstraintCheck::Range { property, .. } => {
                (false, missing(property))
            }
            ConstraintCheck::Unique { class, properties } => (
                properties.is_empty(),
                !def.classes.contains_key(class)
                    || !properties.iter().all(|p| has_property(def, class, p)),
            ),
            ConstraintCheck::MaxCardinality { relationship, .. } => (false, missing(relationship)),
            ConstraintCheck::RequiresMapping { class } => (false, !def.classes.contains_key(class)),
        };
        if empty {
            f.add("ONT-STRUCT-008", "constraints", i);
        }
        if unresolved {
            f.add("ONT-STRUCT-007", "constraints", i);
        }
    }
}
