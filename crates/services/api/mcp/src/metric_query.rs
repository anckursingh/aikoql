//! Metric questions over the scope's published ontology: `metric_query` answers one,
//! `metric_answerable` says whether it could be answered without reading a row.
//!
//! Every outcome is a result, never an error: `answered`, `refused` (with the answerability
//! categories), `unsupported`, or `failed` (with a stable code). Only malformed arguments are
//! `INVALID_ARGUMENT`. The question names ontology ids only: no query text reaches the kernel.

use std::sync::OnceLock;

use aikoql_kernel::knowledge::metric::Literal;
use aikoql_kernel::knowledge::metric_eval::MetricValue;
use aikoql_kernel::knowledge::metric_plan::{FilterOp, Question, QuestionFilter, TimeWindow};
use aikoql_kernel::metric_exec::{self, Context, ExecError, Limits};
use aikoql_kernel::{Kernel, OntologyDef};
use serde_json::{json, Map, Value as J};

use crate::tool_registry::INVALID_ARGUMENT;

static LIMITS: OnceLock<Limits> = OnceLock::new();

/// Set once at startup from `[metric_query]`.
pub(crate) fn install(limits: Limits) {
    let _ = LIMITS.set(limits);
}

/// The server's limits: a question may lower them, never raise them.
fn server_limits() -> Limits {
    LIMITS.get().cloned().unwrap_or_default()
}

pub(crate) fn tool_metric_query(k: &Kernel, args: &J, db_path: &str) -> Result<J, String> {
    ask(k, args, db_path, true, &server_limits())
}

pub(crate) fn tool_metric_answerable(k: &Kernel, args: &J, db_path: &str) -> Result<J, String> {
    ask(k, args, db_path, false, &server_limits())
}

/// The audit event of one question, beside the tool-call line MCP writes for every call.
const AUDIT_EVENT: &str = "metric_question";

fn ask(k: &Kernel, args: &J, db_path: &str, run: bool, server: &Limits) -> Result<J, String> {
    let tool = if run {
        "metric_query"
    } else {
        "metric_answerable"
    };
    crate::session::reject_empty_tenant(args).map_err(|e| format!("{INVALID_ARGUMENT}: {e}"))?;
    let (q, asked) = parse(args).map_err(|e| format!("{INVALID_ARGUMENT}: {tool}: {e}"))?;
    // the session forces the tenant of a scoped caller; the subject carries it
    let subject = crate::session::subject_of(args);
    let tenant = subject.tenant.clone();
    // one moment for the whole answer: the ontology active at it and every row read at it
    let snap = k.snapshot_now();
    // the ontology lookup and the rows share one deadline and one cap on index entries
    let limits = server.lower(&asked);
    let mut budget = metric_exec::IndexBudget::start(&limits, None);
    let out = match crate::http::active_ontology_bounded(k, tenant.as_deref(), snap, &mut budget) {
        Err(e) => failure(&e),
        Ok(None) => refused(
            &["concept_absent"],
            vec![json!({"category": "concept_absent",
                        "message": "this scope has no published ontology"})],
        ),
        Ok(Some((ko, _))) => {
            let def = OntologyDef::from_ko(&ko).map_err(|e| format!("invalid ontology: {e}"))?;
            let zones = aikoql_runtime::zones::BundledZones;
            let ctx = Context {
                zones: Some(&zones),
                limits: budget.rest(),
                clock: None,
                ontology: Some((ko.koid, ko.version)),
                snapshot: Some(snap),
            };
            let t = tenant.as_deref();
            if run {
                match metric_exec::query(k, &subject, t, &def, &q, &ctx) {
                    Ok(a) => answered(&a),
                    Err(e) => failure(&e),
                }
            } else {
                match metric_exec::answerable(k, &subject, t, &def, &q, &ctx) {
                    Ok(p) => json!({"outcome": "answerable", "answerable": true,
                                    "metric": p.metric, "digest": p.digest}),
                    Err(e) => failure(&e),
                }
            }
        }
    };
    let outcome = out["outcome"].as_str().unwrap_or("failed");
    crate::observability::record_metric_query(outcome);
    // names the metric and the outcome, never a value or a filter
    let metric: String = q
        .metric
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        .take(64)
        .collect();
    let code = out["code"].as_str().unwrap_or("-");
    let detail = format!(
        "{tool} tenant={} metric={metric} code={code}",
        tenant.as_deref().unwrap_or("-")
    );
    crate::audit::audit_log(db_path, &subject.name, AUDIT_EVENT, outcome, &detail);
    Ok(out)
}

fn refused(categories: &[&str], findings: Vec<J>) -> J {
    json!({"outcome": "refused", "answerable": false, "code": "unanswerable",
           "categories": categories, "findings": findings})
}

fn failure(e: &ExecError) -> J {
    let findings = e.findings();
    if !findings.is_empty() {
        let mut cats: Vec<&str> = findings.iter().map(|f| f.category.as_str()).collect();
        cats.sort_unstable();
        cats.dedup();
        let findings = findings
            .iter()
            .map(|f| json!({"category": f.category.as_str(), "message": f.message}))
            .collect();
        let mut out = refused(&cats, findings);
        out["code"] = json!(e.code());
        return out;
    }
    let outcome = match e {
        ExecError::Unsupported(_) => "unsupported",
        _ => "failed",
    };
    json!({"outcome": outcome, "answerable": false, "code": e.code(), "message": message(e)})
}

/// What went wrong, in words that name definitions, never a stored value.
fn message(e: &ExecError) -> String {
    match e {
        ExecError::Invalid(m) => m.clone(),
        ExecError::ManyEdges {
            class,
            relationship,
        } => format!(
            "a {class} row holds several {relationship} edges: joining would count it twice"
        ),
        ExecError::SemiAdditiveTie { at } => {
            format!("two rows of one entity share the latest {at} of a period")
        }
        ExecError::SemiAdditiveEntity { at } => format!("a row has no {at}"),
        ExecError::Unsupported(m) => m.to_string(),
        // the cap counts every tenant's objects: the message names no count and no tenant
        ExecError::IndexEntries => {
            "the question would examine more stored objects than this server allows".into()
        }
        ExecError::Eval(e) => e.to_string(),
        // the kernel's own error may name what the caller does not see
        _ => "the query could not be run".into(),
    }
}

fn answered(a: &metric_exec::Answer) -> J {
    let groups: Vec<J> = a
        .groups
        .iter()
        .map(|g| {
            let key: Map<String, J> = g
                .key
                .iter()
                .map(|(d, v)| (d.clone(), crate::helpers::value_to_json(v)))
                .collect();
            let mut out = json!({"key": key, "value": value(&g.value), "rows": g.rows});
            if !g.warnings.is_empty() {
                out["warnings"] = json!(g
                    .warnings
                    .iter()
                    .map(|_| "division_by_zero")
                    .collect::<Vec<_>>());
            }
            out
        })
        .collect();
    let u = &a.usage;
    let p = &a.provenance;
    json!({
        "outcome": "answered",
        "answerable": true,
        "groups": groups,
        "usage": {"rows_read": u.rows_read, "bytes": u.bytes, "groups": u.groups,
                  "max_group_rows": u.max_group_rows, "rate_lookups": u.rate_lookups},
        "provenance": {
            "ontology": p.ontology.map(|(koid, v)| json!({"koid": koid.to_hex(), "version": v})),
            "metrics": p.metrics.iter().map(|(id, d)| json!({"id": id, "digest": d})).collect::<Vec<_>>(),
            "snapshot": p.snapshot,
            "tz_database": p.tz_database,
            "rate_rows": p.rate_rows.iter()
                .map(|(t, koid, v)| json!({"table": t, "koid": koid.to_hex(), "version": v}))
                .collect::<Vec<_>>(),
        },
    })
}

/// A decimal stays exact as text; an integer and a float are numbers.
fn value(v: &MetricValue) -> J {
    match v {
        MetricValue::Null => J::Null,
        MetricValue::Bool(b) => json!(b),
        MetricValue::Int(i) => json!(i),
        MetricValue::Float(f) => json!(f),
        other => json!(other.to_string()),
    }
}

fn parse(args: &J) -> Result<(Question, Limits), String> {
    let metric = args
        .get("metric")
        .and_then(J::as_str)
        .filter(|m| !m.is_empty())
        .ok_or("metric must be a non-empty string")?
        .to_string();
    let group_by = match args.get("group_by") {
        None | Some(J::Null) => Vec::new(),
        Some(J::Array(a)) => a
            .iter()
            .map(|g| g.as_str().map(String::from))
            .collect::<Option<_>>()
            .ok_or("group_by must list dimension ids")?,
        Some(_) => return Err("group_by must list dimension ids".into()),
    };
    let filters = match args.get("filters") {
        None | Some(J::Null) => Vec::new(),
        Some(J::Array(a)) => a.iter().map(filter).collect::<Result<_, _>>()?,
        Some(_) => return Err("filters must be a list".into()),
    };
    let time = match args.get("time") {
        None | Some(J::Null) => None,
        Some(t) => {
            let o = only(t, &["from", "to", "grain"], "time")?;
            let s = |k: &str| match o.get(k) {
                None | Some(J::Null) => Ok(None),
                Some(J::String(s)) => Ok(Some(s.clone())),
                Some(_) => Err(format!("time.{k} must be a string")),
            };
            Some(TimeWindow {
                from: s("from")?,
                to: s("to")?,
                grain: s("grain")?,
            })
        }
    };
    // nothing asked lowers nothing
    let mut limits = Limits {
        max_rows_read: usize::MAX,
        max_rows_per_group: usize::MAX,
        max_groups: usize::MAX,
        max_bytes: usize::MAX,
        deadline_ms: None,
        max_index_entries: usize::MAX,
    };
    if let Some(l) = args.get("limits").filter(|l| !l.is_null()) {
        let keys = [
            "max_rows_read",
            "max_rows_per_group",
            "max_groups",
            "max_bytes",
            "deadline_ms",
        ];
        let o = only(l, &keys, "limits")?;
        for (key, v) in o {
            let n = v
                .as_u64()
                .filter(|n| *n > 0)
                .ok_or_else(|| format!("limits.{key} must be a positive integer"))?;
            let n_usize = usize::try_from(n).unwrap_or(usize::MAX);
            match key.as_str() {
                "max_rows_read" => limits.max_rows_read = n_usize,
                "max_rows_per_group" => limits.max_rows_per_group = n_usize,
                "max_groups" => limits.max_groups = n_usize,
                "max_bytes" => limits.max_bytes = n_usize,
                _ => limits.deadline_ms = Some(n),
            }
        }
    }
    Ok((
        Question {
            metric,
            group_by,
            filters,
            time,
        },
        limits,
    ))
}

/// `j` as an object holding no key but `keys`.
fn only<'j>(j: &'j J, keys: &[&str], what: &str) -> Result<&'j Map<String, J>, String> {
    let o = j.as_object().ok_or(format!("{what} must be an object"))?;
    if let Some(k) = o.keys().find(|k| !keys.contains(&k.as_str())) {
        // the key is the caller's own text: named only when it is plain
        let plain = k.len() <= 64 && k.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_');
        return Err(if plain {
            format!("{what} has an unknown key '{k}'")
        } else {
            format!("{what} has an unknown key")
        });
    }
    Ok(o)
}

fn filter(f: &J) -> Result<QuestionFilter, String> {
    let o = only(f, &["dimension", "op", "value"], "a filter")?;
    let dimension = o
        .get("dimension")
        .and_then(J::as_str)
        .filter(|d| !d.is_empty())
        .ok_or("a filter's dimension must be a non-empty string")?
        .to_string();
    let op = match o.get("op").and_then(J::as_str) {
        Some("=") => FilterOp::Eq,
        Some("!=") => FilterOp::Ne,
        Some("<") => FilterOp::Lt,
        Some("<=") => FilterOp::Le,
        Some(">") => FilterOp::Gt,
        Some(">=") => FilterOp::Ge,
        _ => return Err("a filter's op must be one of = != < <= > >=".into()),
    };
    let value = literal(o.get("value").ok_or("a filter needs a value")?)?;
    Ok(QuestionFilter {
        dimension,
        op,
        value,
    })
}

/// A JSON value as a metric literal. A string is text; `{"date": …}`, `{"timestamp": …}` and
/// `{"decimal": …}` name those kinds. A number with a fraction is a decimal as JSON prints it
/// (`2.50` arrives as `2.5`); one in exponent form must be sent as `{"decimal": …}`.
fn literal(v: &J) -> Result<Literal, String> {
    Ok(match v {
        J::Null => Literal::Null,
        J::Bool(b) => Literal::Bool(*b),
        J::String(s) => Literal::Text(s.clone()),
        J::Number(n) => match n.as_i64() {
            Some(i) => Literal::Int(i),
            None if n.is_f64() => {
                let t = n.to_string();
                let plain = t.strip_prefix('-').unwrap_or(&t);
                let digits = |d: &str| !d.is_empty() && d.bytes().all(|b| b.is_ascii_digit());
                match plain.split_once('.') {
                    Some((i, f)) if digits(i) && digits(f) => Literal::Decimal(t),
                    _ => return Err("send this number as {\"decimal\": text}".into()),
                }
            }
            None => return Err("a filter value is out of range".into()),
        },
        J::Object(_) => {
            let o = only(v, &["date", "timestamp", "decimal"], "a filter value")?;
            let (kind, text) = match o.iter().next() {
                Some((k, J::String(s))) if o.len() == 1 => (k.as_str(), s.clone()),
                _ => return Err("a typed filter value names one kind with a string".into()),
            };
            match kind {
                "date" => Literal::Date(text),
                "timestamp" => Literal::Timestamp(text),
                _ => Literal::Decimal(text),
            }
        }
        J::Array(_) => return Err("a filter value is one value, not a list".into()),
    })
}

#[cfg(test)]
mod tests;
