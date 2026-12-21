//! One query path for every surface (REST, MCP, its stream): compile against the caller's
//! ontology, run each source's plan, and answer in canonical names unless raw output is asked
//! for.

/// How rows from an ontology class are answered.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Mode {
    /// Class property names, with the class and source of each row.
    #[default]
    Semantic,
    /// Each source's own column names, as stored.
    Raw,
}

impl Mode {
    /// The mode a request names (absent: semantic).
    pub(crate) fn parse(text: Option<&str>) -> Result<Mode, String> {
        match text {
            None | Some("") | Some("semantic") => Ok(Mode::Semantic),
            Some("raw") => Ok(Mode::Raw),
            // the value is the caller's text: name the argument, not what was sent
            Some(_) => Err(format!(
                "{}: aikoql: argument 'mode' must be one of \"semantic\", \"raw\"",
                crate::tool_registry::INVALID_ARGUMENT
            )),
        }
    }
}

use crate::helpers::value_to_json;
use aikoql_compiler::resolve::{MappingUsed, QueryWarning, SemanticCompile, SemanticPlan};
use aikoql_kernel::{Kernel, KnowledgeObject, OntologyRegistry, PropertyMap, Subject};
use serde_json::{json, Map, Value as J};

/// The warning for source columns kept apart because a canonical name took theirs.
const SHADOWED: &str = "AIKOQL1051";
/// A query named a metric or dimension: MATCH reads classes; metric_query computes metrics.
pub(crate) const NOT_COMPUTED: &str = "AIKOQL1053";
/// The warning for `mode: semantic` asked of a query no ontology class covers (AIKOQL-003).
const SEMANTIC_NOT_APPLIED: &str = "AIKOQL1054";

/// When a caller asked for semantic mode and `c` reads no ontology class, the warning that
/// says so: the rows are as stored, nothing was projected.
pub(crate) fn semantic_not_applied(c: &SemanticCompile) -> Option<QueryWarning> {
    if c.class.is_some() {
        return None;
    }
    let read = c
        .plans
        .iter()
        .flat_map(|p| &p.plan.operators)
        .find_map(|op| match op {
            aikoql_kernel::ir::IrOp::Scan { type_name, .. } => Some(type_name.as_str()),
            _ => None,
        })
        .unwrap_or("the query");
    Some(QueryWarning {
        code: SEMANTIC_NOT_APPLIED,
        message: format!(
            "mode semantic: '{read}' is not an ontology class, so no ontology was applied; the \
             rows are as stored"
        ),
    })
}

/// ("metric" or "dimension", the name the query used) when the unknown type of `error`
/// (AIKOQL1030) names one: by its id, its name, an alias, or a term that means it.
fn not_computed(ont: &OntologyRegistry, error: &str) -> Option<(&'static str, String)> {
    use aikoql_kernel::knowledge::definitions::SemanticRef;
    let name = error.split("unknown type '").nth(1)?.split('\'').next()?;
    let def = ont.definition();
    let named =
        |id: &str, own: &str, aliases: &[aikoql_kernel::knowledge::definitions::TermAlias]| {
            id == name || own == name || aliases.iter().any(|a| a.text == name)
        };
    let term_means = |want: &dyn Fn(&SemanticRef) -> bool| {
        def.terms.iter().any(|t| {
            want(&t.refers_to) && (t.label == name || t.aliases.iter().any(|a| a.text == name))
        })
    };
    let metric = def
        .metrics
        .iter()
        .any(|m| named(&m.id, &m.name, &m.aliases))
        || term_means(&|r| matches!(r, SemanticRef::Metric(_)));
    let dimension = def
        .dimensions
        .iter()
        .any(|d| named(&d.id, &d.name, &d.aliases))
        || term_means(&|r| matches!(r, SemanticRef::Dimension(_)));
    match (metric, dimension) {
        (true, _) => Some(("metric", name.to_string())),
        (_, true) => Some(("dimension", name.to_string())),
        _ => None,
    }
}

/// What a surface's rows carry beyond the shared fields.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Shape {
    /// The epistemic extensions of each object row (MCP and its stream).
    pub extensions: bool,
    /// Opt-in per-row provenance: each mapped object row also carries its
    /// source mapping and source row id (AIKOQL-002, P1-3).
    pub per_row_provenance: bool,
}

/// A query's rows and what its author should know.
#[derive(Debug, Default)]
pub(crate) struct Answer {
    pub rows: Vec<J>,
    pub warnings: Vec<QueryWarning>,
    /// Row-set provenance of the executed plans (PR 13, AIKOQL-002): present only when a
    /// mapping was used; `ontology` inside is null for a bare registry.
    pub provenance: Option<J>,
}

impl Answer {
    /// `{"results": rows}`, plus `"warnings"` and `"provenance"` when there are any.
    pub(crate) fn to_json(&self) -> J {
        let mut out = json!({ "results": self.rows });
        if let Some(p) = &self.provenance {
            out["provenance"] = p.clone();
        }
        if !self.warnings.is_empty() {
            out["warnings"] = self
                .warnings
                .iter()
                .map(|w| json!({"code": w.code, "message": w.message}))
                .collect();
        }
        out
    }
}

/// `query` compiled for `subject` against its tenant's ontology (`fallback` when the server
/// holds none). A type no ontology or schema knows compiles as written, as before ontologies.
pub(crate) fn compile(
    query: &str,
    subject: &Subject,
    tenant: Option<&str>,
    fallback: &OntologyRegistry,
) -> Result<SemanticCompile, String> {
    let hot = crate::http::registry_for(subject.tenant.as_deref().or(tenant));
    compile_with_registry(query, subject, tenant, hot, fallback)
}

pub(crate) fn compile_with_registry(
    query: &str,
    subject: &Subject,
    _tenant: Option<&str>,
    hot: Option<std::sync::Arc<OntologyRegistry>>,
    fallback: &OntologyRegistry,
) -> Result<SemanticCompile, String> {
    let ont = hot.as_deref().unwrap_or(fallback);
    compile_at(query, subject, ont)
}

pub(crate) fn compile_at(
    query: &str,
    subject: &Subject,
    ont: &OntologyRegistry,
) -> Result<SemanticCompile, String> {
    match aikoql_compiler::resolve::compile_semantic(
        query,
        &subject.name,
        &subject.roles,
        subject.tenant.as_deref(),
        &aikoql_kernel::lifecycle::schema::SchemaRegistry::new(),
        ont,
    ) {
        Ok(c) => Ok(c),
        // a stored type nothing registers (AIKOQL1030) is still queryable by its name; a name
        // a class or term carries never reaches here, and a metric or dimension (metric_query
        // answers those) is refused
        Err(e) if e.starts_with("AIKOQL1030") => {
            if let Some((what, name)) = not_computed(ont, &e) {
                return Err(format!(
                    "{NOT_COMPUTED}: '{name}' is a {what} of the ontology: MATCH reads classes \
                     and stored types; ask metric_query for a metric"
                ));
            }
            let plan = aikoql_compiler::parser::compile_scoped(
                query,
                &subject.name,
                &subject.roles,
                subject.tenant.as_deref(),
            )?;
            Ok(SemanticCompile {
                plans: vec![SemanticPlan {
                    plan,
                    mapping: None,
                    joined: vec![],
                    join: None,
                    traverses: vec![],
                    properties: vec![],
                }],
                class: None,
                warnings: vec![],
                ontology: None,
                merge: None,
                // no mapping: group rows are returned as the runtime names them
                aggregates: vec![],
            })
        }
        Err(e) => Err(e),
    }
}

/// AIKOQL-004: an empty answer over a stored type nothing declares is an error, not `[]`.
/// Only plans compiled as written (no class, no mapping) are checked; the error is the same
/// for a type that never existed and for another tenant's.
pub(crate) fn check_known(k: &Kernel, c: &SemanticCompile, caller: &Subject) -> Result<(), String> {
    if c.class.is_some() {
        return Ok(());
    }
    for p in c.plans.iter().filter(|p| p.mapping.is_none()) {
        for op in &p.plan.operators {
            if let aikoql_kernel::ir::IrOp::Scan { type_name, .. } = op {
                if !k
                    .type_known_to(caller, type_name)
                    .map_err(|e| e.to_string())?
                {
                    return Err(format!(
                        "{}: '{type_name}' is not a class, schema or type you can read",
                        crate::error_codes::UNKNOWN_CONCEPT
                    ));
                }
            }
        }
    }
    Ok(())
}

/// Runs every plan of `c` and answers its rows: in canonical names in semantic mode, ordered
/// and limited once across sources when the query asks for it.
pub(crate) fn run(
    k: &Kernel,
    c: &SemanticCompile,
    mode: Mode,
    shape: Shape,
    tenant: Option<&str>,
) -> Result<Answer, String> {
    run_inner(k, c, mode, shape, tenant, None)
}

pub(crate) fn run_bounded_read(
    k: &Kernel,
    c: &SemanticCompile,
    candidates: usize,
    deadline: std::time::Instant,
) -> Result<Answer, String> {
    if c.plans.len() != 1 {
        return Err("bounded reads require a single source plan".into());
    }
    run_inner(
        k,
        c,
        Mode::Semantic,
        Shape {
            extensions: false,
            per_row_provenance: false,
        },
        None,
        Some((candidates, deadline)),
    )
}

fn run_inner(
    k: &Kernel,
    c: &SemanticCompile,
    mode: Mode,
    shape: Shape,
    tenant: Option<&str>,
    budget: Option<(usize, std::time::Instant)>,
) -> Result<Answer, String> {
    let started = std::time::Instant::now();
    let mut has_join = c.plans.iter().any(|p| p.join.is_some());
    let mut answer = Answer {
        rows: vec![],
        warnings: c.warnings.clone(),
        provenance: row_set_provenance(c, mode),
    };
    // P1-1: attach each mapping's recorded import freshness to the row-set provenance block,
    // when a source import recorded one — never invented.
    if let Some(block) = answer.provenance.as_mut() {
        enrich_provenance_freshness(k, tenant, block);
    }
    // (row, its values in canonical names for the merge)
    let mut rows: Vec<(J, PropertyMap)> = vec![];
    let mut shadowed: std::collections::BTreeMap<String, std::collections::BTreeSet<String>> =
        Default::default();
    let mut mapping_idx: usize = 0;
    for p in c.plans.iter() {
        let plan = aikoql_compiler::planner::Planner::optimize(&p.plan);
        let cur_mapping_idx = p.mapping.as_ref().map(|_| {
            let i = mapping_idx;
            mapping_idx += 1;
            i
        });
        let is_ext_fed = |m: &MappingUsed| {
            m.storage == "federated" && m.source != "kernel" && m.source != "native"
        };
        let is_external_federated = p.mapping.as_ref().is_some_and(is_ext_fed);
        let has_federated_right = p.joined.iter().any(is_ext_fed);
        let result = if is_external_federated || has_federated_right {
            let Some(m) = p.mapping.as_ref() else {
                crate::observability::record_semantic_query(true, started.elapsed(), 0);
                return Err("federated join requires a left mapping".into());
            };
            let outcome = {
                let _span = tracing::info_span!("aikoql.federated").entered();
                match crate::sources::federated::execute_pipeline(k, m, &p.joined, &plan, tenant) {
                    Ok(o) => o,
                    Err(e) => {
                        crate::observability::record_semantic_query(
                            has_join || p.join.is_some(),
                            started.elapsed(),
                            0,
                        );
                        return Err(e);
                    }
                }
            };
            if let Some(block) = answer.provenance.as_mut() {
                if let Some(mi) = cur_mapping_idx {
                    if let Some(arr) = block.get_mut("mappings").and_then(J::as_array_mut) {
                        if let Some(entry) = arr.get_mut(mi) {
                            if is_external_federated {
                                entry["execution"] = json!("federated");
                            }
                            if let Some(d) = outcome.left_dialect {
                                entry["dialect"] = json!(d);
                            }
                            if let Some(t) = outcome.left_table {
                                entry["table"] = json!(t);
                            }
                            entry["truncated"] = json!(outcome.left_truncated);
                            entry["row_count"] = json!(outcome.left_rows);
                            if let Some(je) = outcome.join_execution {
                                entry["join_execution"] = json!(je);
                            }
                            if let Some(ae) = outcome.aggregate_execution {
                                entry["aggregate_execution"] = json!(ae);
                            }
                        }
                    }
                }
                if !outcome.right_executions.is_empty() {
                    if let Some(joins) = block.get_mut("joins").and_then(J::as_array_mut) {
                        for join_entry in joins {
                            if let Some(joined_arr) =
                                join_entry.get_mut("joined").and_then(J::as_array_mut)
                            {
                                for jm in joined_arr {
                                    if let Some((_, dialect, _, table, rows)) = outcome
                                        .right_executions
                                        .iter()
                                        .find(|(src, _, pt, _, _)| {
                                            jm.get("source").and_then(J::as_str)
                                                == Some(src.as_str())
                                                && jm.get("physical_type").and_then(J::as_str)
                                                    == Some(pt.as_str())
                                        })
                                    {
                                        jm["execution"] = json!("federated");
                                        jm["dialect"] = json!(dialect);
                                        jm["table"] = json!(table);
                                        jm["row_count"] = json!(rows);
                                        jm["truncated"] = json!(false);
                                    }
                                }
                            }
                        }
                    }
                }
            }
            outcome.row_set
        } else {
            let _span = tracing::info_span!("aikoql.execute").entered();
            match match budget {
                Some((candidates, deadline)) => aikoql_runtime::Interpreter::execute_bounded_read(
                    k, &plan, candidates, deadline,
                ),
                None => aikoql_runtime::Interpreter::execute(k, &plan),
            } {
                Ok(r) => r,
                Err(e) => {
                    crate::observability::record_semantic_query(has_join, started.elapsed(), 0);
                    return Err(e.to_string());
                }
            }
        };
        if matches!(result, aikoql_runtime::RowSet::Joined(_)) {
            has_join = true;
        }
        let mut object = |ko: &KnowledgeObject, mapping: Option<&MappingUsed>, tenant: bool| {
            let (row, key, hidden) = object_row(ko, mapping, mode, shape, tenant);
            if let (Some(m), false) = (mapping, hidden.is_empty()) {
                shadowed
                    .entry(m.physical_type.clone())
                    .or_default()
                    .extend(hidden);
            }
            (row, key)
        };
        match result {
            aikoql_runtime::RowSet::Objects(kos) => {
                for ko in &kos {
                    rows.push(object(ko, p.mapping.as_ref(), true));
                }
            }
            aikoql_runtime::RowSet::Joined(pairs) => {
                for (l, r) in &pairs {
                    let (mut row, key) = object(l, p.mapping.as_ref(), false);
                    row.as_object_mut().unwrap().remove("extensions");
                    let right = r.as_ref().map(|ro| {
                        let m = p
                            .joined
                            .iter()
                            .find(|m| m.physical_type == ro.metadata.type_name);
                        let (mut j, _) = object(ro, m, false);
                        j.as_object_mut().unwrap().remove("extensions");
                        j
                    });
                    row["joined"] = right.unwrap_or(J::Null);
                    rows.push((row, key));
                }
            }
            aikoql_runtime::RowSet::Grouped(groups) => {
                for g in groups {
                    let props = match (mode, p.mapping.as_ref()) {
                        (Mode::Semantic, Some(m)) => canonical_group(&g, m, &p.plan, &c.aggregates),
                        _ => g,
                    };
                    rows.push((json!({ "properties": props_json(&props) }), props));
                }
            }
            aikoql_runtime::RowSet::Scored(scored) => {
                for (koid, score, tn, ver) in scored {
                    rows.push((
                        json!({"koid": koid.to_hex(), "score": score, "type_name": tn, "version": ver}),
                        PropertyMap::new(),
                    ));
                }
            }
            aikoql_runtime::RowSet::Traversal(hits) => {
                for (koid, rt, depth) in hits {
                    rows.push((
                        json!({"koid": koid.to_hex(), "rel_type": rt, "depth": depth}),
                        PropertyMap::new(),
                    ));
                }
            }
        }
    }
    if let Some(m) = &c.merge {
        // stable: rows equal on every key keep their source order
        rows.sort_by(|(_, a), (_, b)| aikoql_runtime::compare_by_keys(&m.order, a, b));
        let end = m.limit.map_or(rows.len(), |l| m.offset.saturating_add(l));
        rows = rows.into_iter().take(end).skip(m.offset).collect();
    }
    for (source, columns) in shadowed {
        answer.warnings.push(QueryWarning {
            code: SHADOWED,
            message: format!(
                "{source}'s columns {} are canonical property names another of its columns \
                 carries; they are under \"shadowed\" with their own names",
                columns.into_iter().collect::<Vec<_>>().join(", ")
            ),
        });
    }
    answer.rows = rows.into_iter().map(|(row, _)| row).collect();
    crate::observability::record_semantic_query(
        has_join,
        started.elapsed(),
        answer.rows.len() as u64,
    );
    Ok(answer)
}

fn props_json(p: &PropertyMap) -> J {
    J::Object(
        p.iter()
            .map(|(k, v)| (k.clone(), value_to_json(v)))
            .collect::<Map<_, _>>(),
    )
}

/// One object row: its JSON, its values in canonical names, and the columns kept apart.
fn object_row(
    ko: &KnowledgeObject,
    mapping: Option<&MappingUsed>,
    mode: Mode,
    shape: Shape,
    tenant: bool,
) -> (J, PropertyMap, Vec<String>) {
    let projected = mapping.map(|m| m.project(&ko.properties));
    let canonical = projected
        .as_ref()
        .map_or_else(|| ko.properties.clone(), |p| p.properties.clone());
    let mut row = Map::new();
    row.insert("koid".into(), json!(ko.koid.to_hex()));
    row.insert("type_name".into(), json!(ko.metadata.type_name));
    row.insert("version".into(), json!(ko.version));
    if tenant {
        row.insert("tenant".into(), json!(ko.metadata.tenant));
    }
    let mut hidden = vec![];
    match (mode, mapping, &projected) {
        (Mode::Semantic, Some(m), Some(p)) => {
            row.insert("class".into(), json!(m.class));
            row.insert("source".into(), json!(m.source));
            row.insert("properties".into(), props_json(&p.properties));
            if !p.shadowed.is_empty() {
                row.insert("shadowed".into(), props_json(&p.shadowed));
                hidden = p.shadowed.keys().cloned().collect();
            }
        }
        _ => {
            row.insert("properties".into(), props_json(&ko.properties));
        }
    }
    if shape.extensions {
        row.insert("extensions".into(), props_json(&ko.extensions));
    }
    if shape.per_row_provenance {
        if let (Mode::Semantic, Some(m)) = (mode, mapping) {
            row.insert(
                "source_mapping".into(),
                json!({"source": m.source, "physical_type": m.physical_type, "class": m.class}),
            );
            // Every declared identity column must be present and non-null: a partial
            // row id is not a row id (it can collide), so a missing part omits the id.
            let mut id_parts: Vec<String> = Vec::with_capacity(m.identity.len());
            let mut complete = true;
            for c in &m.identity {
                match ko.properties.get(c) {
                    Some(v) => {
                        let j = value_to_json(v);
                        if j.is_null() {
                            complete = false;
                            break;
                        }
                        id_parts.push(match j {
                            J::String(s) => s,
                            j => j.to_string(),
                        });
                    }
                    None => {
                        complete = false;
                        break;
                    }
                }
            }
            if complete && !id_parts.is_empty() {
                row.insert("source_row_id".into(), json!(id_parts.join("|")));
            }
        }
    }
    (J::Object(row), canonical, hidden)
}

/// A group row in the query's names: its keys through the mapping, and each aggregate under the
/// name of the call the query wrote at that position (its physical twin is what the runtime
/// computed, under the physical name).
fn canonical_group(
    g: &PropertyMap,
    m: &MappingUsed,
    plan: &aikoql_kernel::ir::IrPlan,
    written: &[aikoql_kernel::ir::AggCall],
) -> PropertyMap {
    let Some(aikoql_kernel::ir::IrOp::Aggregate { keys, aggs }) = plan
        .operators
        .iter()
        .find(|op| matches!(op, aikoql_kernel::ir::IrOp::Aggregate { .. }))
    else {
        return m.project(g).properties;
    };
    let key_values: PropertyMap = keys
        .iter()
        .filter_map(|k| g.get(k).map(|v| (k.clone(), v.clone())))
        .collect();
    let mut out = m.project(&key_values).properties;
    for (physical, canonical) in aggs.iter().zip(written) {
        if let Some(v) = g.get(&aikoql_runtime::agg_name(&physical.func, &physical.field)) {
            out.insert(
                aikoql_runtime::agg_name(&canonical.func, &canonical.field),
                v.clone(),
            );
        }
    }
    out
}

/// PR 13 (AIKOQL-002): the row-set provenance of the plans a query executes — the granularity
/// label, the response shape's version, the ontology that supplied the mappings (null for a
/// bare registry), and every mapping a plan reads, in plan order. Omitted entirely when no
/// mapping was used (raw, physical type, TRAVERSE, a class with no mappings): nothing is ever
/// fabricated.
fn row_set_provenance(c: &SemanticCompile, mode: Mode) -> Option<J> {
    // a raw query applies no mappings: its response stays exactly as it always was
    if mode == Mode::Raw {
        return None;
    }
    let mut mappings: Vec<J> = Vec::new();
    let mut joins: Vec<J> = Vec::new();
    for p in &c.plans {
        if let Some(m) = &p.mapping {
            mappings.push(mapping_json(m));
        }
        if let Some(j) = &p.join {
            if !p.joined.is_empty() {
                let record = json!({
                    "kind": match j.kind {
                        aikoql_compiler::parser::ast::JoinKind::Inner => "inner",
                        aikoql_compiler::parser::ast::JoinKind::Left => "left",
                    },
                    "on_left": j.on_left,
                    "on_right": j.on_right,
                    "joined": p.joined.iter().map(mapping_json).collect::<Vec<_>>(),
                });
                // one join clause, however many left plans execute it: the record is emitted once
                if !joins.contains(&record) {
                    joins.push(record);
                }
            }
        }
    }
    // no MappingUsed anywhere — not on the left plans, not under a join — means no provenance
    if mappings.is_empty() && joins.is_empty() {
        return None;
    }
    let ontology = c.ontology.as_ref().map_or(J::Null, |id| {
        json!({
            "koid": id.koid.to_hex(),
            "version": id.version,
            "semantic_version": id.semantic_version,
        })
    });
    let mut block = json!({
        "schema_version": 1,
        "granularity": "row_set",
        "ontology": ontology,
        "mappings": mappings,
    });
    if !joins.is_empty() {
        block["joins"] = json!(joins);
    }
    Some(block)
}

fn mapping_json(m: &MappingUsed) -> J {
    let mut j = json!({
        "source": m.source,
        "physical_type": m.physical_type,
        "class": m.class,
        "names": m.physical_of,
        "storage": m.storage,
    });
    if let Some(ttl) = m.ttl_secs {
        j["ttl_secs"] = json!(ttl);
    }
    if let Some(w) = &m.watermark {
        j["watermark"] = json!(w);
    }
    if let Some(d) = &m.domain {
        j["domain"] = json!(d);
    }
    if let Some(c) = &m.classification {
        j["classification"] = json!(c);
    }
    if let Some(s) = &m.sensitivity {
        j["sensitivity"] = json!(s);
    }
    if let Some(a) = &m.authority {
        j["authority"] = json!(a);
    }
    j
}

/// P1-1: enrich a provenance block's `mappings` (and each join's `joined` mappings) with their
/// recorded import freshness, where a source import recorded one.
fn enrich_provenance_freshness(k: &Kernel, tenant: Option<&str>, block: &mut J) {
    for m in block
        .get_mut("mappings")
        .and_then(|m| m.as_array_mut())
        .into_iter()
        .flatten()
    {
        attach_freshness(k, tenant, m);
    }
    if let Some(joins) = block.get_mut("joins").and_then(|j| j.as_array_mut()) {
        for join in joins {
            if let Some(joined) = join.get_mut("joined").and_then(|j| j.as_array_mut()) {
                for m in joined {
                    attach_freshness(k, tenant, m);
                }
            }
        }
    }
}

/// Attach a mapping's recorded freshness (and a `stale` flag when it is `cached` and past its
/// TTL) to one provenance mapping entry.
fn attach_freshness(k: &Kernel, tenant: Option<&str>, m: &mut J) {
    let (Some(source), Some(pt)) = (
        m.get("source").and_then(|s| s.as_str()),
        m.get("physical_type").and_then(|p| p.as_str()),
    ) else {
        return;
    };
    let Some(mut fresh) =
        crate::sources::import::container_freshness(k, &read_subject(tenant), source, pt)
    else {
        return;
    };
    let ttl = m.get("ttl_secs").and_then(|v| v.as_u64());
    if m.get("storage").and_then(|s| s.as_str()) == Some("cached")
        && crate::sources::import::freshness_is_stale(&fresh, ttl, crate::sources::import::now_ms())
    {
        fresh["stale"] = json!(true);
    }
    m["freshness"] = fresh;
}

/// The internal reader subject `enrich_provenance_freshness` uses to read a freshness record.
fn read_subject(tenant: Option<&str>) -> Subject {
    let s = Subject::with_roles("provenance", &["admin"]).internal();
    match tenant {
        Some(t) => s.in_tenant(t),
        None => s,
    }
}

/// What a compile resolved, for explain: the ontology version, the class, each plan's source
/// and operators, the sources a JOIN or TRAVERSE reads, referenced properties, aggregated scope
/// metadata for composed PDPs, the merge and the warnings.
pub(crate) fn explain(c: &SemanticCompile) -> J {
    let mut scope_sources = std::collections::BTreeSet::new();
    let mut scope_physical = std::collections::BTreeSet::new();
    let mut scope_classes = std::collections::BTreeSet::new();
    let mut scope_props = std::collections::BTreeSet::new();
    let mut scope_domains = std::collections::BTreeSet::new();
    let mut scope_classifications = std::collections::BTreeSet::new();
    let mut scope_sensitivities = std::collections::BTreeSet::new();
    let mut record = |m: &MappingUsed| {
        scope_sources.insert(m.source.clone());
        scope_physical.insert(m.physical_type.clone());
        scope_classes.insert(m.class.clone());
        if let Some(d) = &m.domain {
            scope_domains.insert(d.clone());
        }
        if let Some(cl) = &m.classification {
            scope_classifications.insert(cl.clone());
        }
        if let Some(s) = &m.sensitivity {
            scope_sensitivities.insert(s.clone());
        }
    };
    let plans: Vec<J> = c
        .plans
        .iter()
        .map(|p| {
            let optimized = aikoql_compiler::planner::Planner::optimize(&p.plan);
            let mut j = p.mapping.as_ref().map_or_else(|| json!({}), mapping_json);
            if let Some(m) = &p.mapping {
                record(m);
            }
            for jm in &p.joined {
                record(jm);
            }
            for t in &p.traverses {
                for tm in &t.targets {
                    record(tm);
                }
            }
            for prop in &p.properties {
                scope_props.insert(prop.clone());
            }
            j["description"] = json!(p.plan.description);
            j["operators"] = json!(aikoql_compiler::planner::Planner::physicalize(&optimized)
                .operators
                .iter()
                .map(|po| format!("{:?}", po.op))
                .collect::<Vec<_>>());
            j["joined"] = p.joined.iter().map(mapping_json).collect();
            j["properties"] = json!(p.properties);
            let is_ext_fed = |m: &MappingUsed| {
                m.storage == "federated" && m.source != "kernel" && m.source != "native"
            };
            if p.mapping.as_ref().is_some_and(is_ext_fed) || p.joined.iter().any(is_ext_fed) {
                if p.mapping.as_ref().is_some_and(is_ext_fed) {
                    j["execution"] = json!("federated");
                }
                match crate::sources::federated::is_pipeline_eligible(&optimized) {
                    Ok(mode) => {
                        j["pushdown_eligible"] = json!(true);
                        j["federated_mode"] = json!(mode);
                    }
                    Err(e) => {
                        j["pushdown_eligible"] = json!(false);
                        j["pushdown_error"] = json!(e);
                    }
                }
            }
            if let Some(join) = &p.join {
                j["join"] = json!({
                    "kind": format!("{:?}", join.kind),
                    "on_left": join.on_left,
                    "on_right": join.on_right,
                });
            }
            if !p.traverses.is_empty() {
                j["traverses"] = json!(p
                    .traverses
                    .iter()
                    .map(|t| json!({
                        "rel_type": t.rel_type,
                        "depth": t.depth,
                        "target_class": t.target_class,
                        "targets": t.targets.iter().map(mapping_json).collect::<Vec<_>>(),
                    }))
                    .collect::<Vec<_>>());
            }
            j
        })
        .collect();
    json!({
        "ontology": c.ontology.as_ref().map(|o| json!({
            "koid": o.koid.to_hex(),
            "version": o.version,
            "semantic_version": o.semantic_version,
        })),
        "class": c.class,
        "plans": plans,
        "scope": {
            "sources": scope_sources.into_iter().collect::<Vec<_>>(),
            "physical_types": scope_physical.into_iter().collect::<Vec<_>>(),
            "classes": scope_classes.into_iter().collect::<Vec<_>>(),
            "properties": scope_props.into_iter().collect::<Vec<_>>(),
            "domains": scope_domains.into_iter().collect::<Vec<_>>(),
            "classifications": scope_classifications.into_iter().collect::<Vec<_>>(),
            "sensitivities": scope_sensitivities.into_iter().collect::<Vec<_>>(),
        },
        "merge": c.merge.as_ref().map(|m| json!({
            "order": m.order.iter().map(|k| json!({"field": k.field, "desc": k.desc})).collect::<Vec<_>>(),
            "offset": m.offset,
            "limit": m.limit,
        })),
        "warnings": c.warnings.iter().map(|w| json!({"code": w.code, "message": w.message})).collect::<Vec<_>>(),
    })
}

#[cfg(test)]
mod provenance_fuzz_tests {
    use super::*;
    use aikoql_compiler::resolve::JoinUsed;
    use aikoql_kernel::ir::IrPlan;
    use aikoql_kernel::knowledge::ontology::OntologyIdentity;
    use aikoql_kernel::KOID;
    use std::collections::BTreeMap;

    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 = self
                .0
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            self.0 >> 11
        }
    }

    fn mapping(r: &mut Rng) -> MappingUsed {
        MappingUsed {
            source: format!("s{}", r.next() % 3),
            physical_type: format!("t{}", r.next() % 5),
            class: format!("c{}", r.next() % 4),
            physical_of: BTreeMap::new(),
            identity: vec![],
            storage: "materialized".into(),
            ttl_secs: None,
            watermark: None,
            domain: None,
            classification: None,
            sensitivity: None,
            authority: None,
        }
    }

    /// PR 13 C5: any compile output — hostile or not — yields either no block or a well-formed
    /// one: schema_version 1, the row_set label, mappings only from the plans, and the ontology
    /// only from the identity. Never a panic, never an invented id.
    #[test]
    fn any_compile_output_builds_a_well_formed_block_or_none() {
        let mut r = Rng(0xC4_13);
        for _ in 0..20_000 {
            let plans = (0..r.next() % 5)
                .map(|_| SemanticPlan {
                    plan: IrPlan {
                        description: None,
                        version: 1,
                        operators: vec![],
                    },
                    mapping: (r.next().is_multiple_of(2)).then(|| mapping(&mut r)),
                    join: (r.next().is_multiple_of(2)).then(|| JoinUsed {
                        kind: if r.next().is_multiple_of(2) {
                            aikoql_compiler::parser::ast::JoinKind::Inner
                        } else {
                            aikoql_compiler::parser::ast::JoinKind::Left
                        },
                        on_left: format!("l{}", r.next() % 9),
                        on_right: format!("r{}", r.next() % 9),
                    }),
                    // the resolver's invariant: a joined list rides a join clause only
                    joined: Vec::new(),
                    traverses: Vec::new(),
                    properties: Vec::new(),
                })
                .collect::<Vec<_>>();
            let plans = plans
                .into_iter()
                .map(|mut p| {
                    if p.join.is_some() {
                        p.joined = vec![mapping(&mut r), mapping(&mut r)];
                    }
                    p
                })
                .collect();
            let c = SemanticCompile {
                plans,
                class: None,
                warnings: vec![],
                ontology: (!r.next().is_multiple_of(3)).then(|| OntologyIdentity {
                    koid: KOID([7; 16]),
                    version: r.next(),
                    semantic_version: Some("1.0.0".into()),
                }),
                merge: None,
                aggregates: vec![],
            };
            for mode in [Mode::Semantic, Mode::Raw] {
                let p = row_set_provenance(&c, mode);
                match p {
                    None => {
                        let any_mapping = c
                            .plans
                            .iter()
                            .any(|p| p.mapping.is_some() || !p.joined.is_empty());
                        assert!(
                            mode == Mode::Raw || !any_mapping,
                            "a mapping somewhere demands a block: {c:?}"
                        );
                    }
                    Some(block) => {
                        assert_ne!(mode, Mode::Raw, "raw never carries provenance");
                        assert_eq!(block["schema_version"], json!(1), "{block}");
                        assert_eq!(block["granularity"], json!("row_set"), "{block}");
                        let mappings = block["mappings"].as_array().unwrap();
                        let planned: usize = c
                            .plans
                            .iter()
                            .map(|p| usize::from(p.mapping.is_some()))
                            .sum();
                        assert_eq!(mappings.len(), planned, "{block}");
                        match &c.ontology {
                            Some(id) => {
                                assert_eq!(block["ontology"]["koid"], json!(id.koid.to_hex()));
                                assert_eq!(block["ontology"]["version"], json!(id.version));
                            }
                            None => assert!(block["ontology"].is_null(), "{block}"),
                        }
                        // the mapping fields are exactly the compiled ones, never invented
                        let mut planned: Vec<&MappingUsed> = c
                            .plans
                            .iter()
                            .flat_map(|p| p.mapping.iter().chain(p.joined.iter()))
                            .collect();
                        planned.dedup_by(|a, b| {
                            (a.source.as_str(), a.physical_type.as_str())
                                == (b.source.as_str(), b.physical_type.as_str())
                        });
                        for m in block["mappings"].as_array().unwrap() {
                            assert!(
                                planned.iter().any(|p| {
                                    p.source == m["source"] && p.physical_type == m["physical_type"]
                                }),
                                "an invented mapping: {block}"
                            );
                        }
                    }
                }
            }
        }
    }
}
