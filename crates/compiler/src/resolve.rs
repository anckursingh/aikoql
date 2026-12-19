//! Semantic compilation: a query over an ontology class becomes one plan per mapped source, each
//! written in that source's physical names, plus what a caller needs to show canonical names
//! and explain the plan.

use crate::parser::ast::Statement;
use aikoql_kernel::ir::{AggCall, IrOp, IrPlan, JoinSide, Predicate, SortKey};
use aikoql_kernel::knowledge::ontology::{
    ClassName, MappingEntry, OntologyIdentity, OntologyRegistry,
};
use aikoql_kernel::lifecycle::schema::SchemaRegistry;
use aikoql_kernel::DefinitionStatus;
use aikoql_kernel::PropertyMap;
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
    /// The physical columns that identify one source row, in key order; empty when the
    /// source has no declared identity.
    pub identity: Vec<String>,
    /// The container's storage/execution mode (AIKOQL P1-1): `materialized`,
    /// `federated` or `cached`.
    pub storage: String,
    /// For a `cached` mapping: the cache TTL in seconds (`None`/`0` = never expires).
    pub ttl_secs: Option<u64>,
    /// For a `cached` mapping: the physical column whose value marks recency.
    pub watermark: Option<String>,
    /// Optional vocabulary-neutral policy domain (mapping overrides class).
    pub domain: Option<String>,
    /// Optional vocabulary-neutral classification hint (mapping overrides class).
    pub classification: Option<String>,
    /// Optional vocabulary-neutral sensitivity marker (mapping overrides class).
    pub sensitivity: Option<String>,
    /// Optional vocabulary-neutral authority/trust label.
    pub authority: Option<String>,
}

/// A source row in canonical names, and the physical columns whose names those took.
#[derive(Clone, Debug, PartialEq)]
pub struct Projected {
    pub properties: PropertyMap,
    /// Physical columns whose own name a canonical name took, under their physical names.
    pub shadowed: PropertyMap,
}

impl MappingUsed {
    /// `row` (this source's physical columns) in canonical names.
    pub fn project(&self, row: &PropertyMap) -> Projected {
        let canonical_of: BTreeMap<&str, &str> = self
            .physical_of
            .iter()
            .map(|(canonical, physical)| (physical.as_str(), canonical.as_str()))
            .collect();
        let mut out = Projected {
            properties: PropertyMap::new(),
            shadowed: PropertyMap::new(),
        };
        for (column, value) in row {
            if let Some(canonical) = canonical_of.get(column.as_str()) {
                out.properties
                    .insert((*canonical).to_string(), value.clone());
            } else if self.physical_of.contains_key(column) {
                // another column carries this canonical name
                out.shadowed.insert(column.clone(), value.clone());
            } else {
                out.properties.insert(column.clone(), value.clone());
            }
        }
        out
    }
}

/// The JOIN clause a plan's query wrote, canonically: the ON keys and the kind, as the AST
/// named them (PR 13: the provenance's join detail).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JoinUsed {
    pub kind: crate::parser::ast::JoinKind,
    pub on_left: String,
    pub on_right: String,
}

/// One `TRAVERSE` hop resolved against the ontology for scope proof (P1-5).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TraverseUsed {
    pub rel_type: String,
    pub depth: usize,
    pub target_class: Option<String>,
    pub targets: Vec<MappingUsed>,
}

/// One plan to run, and the mapping it reads through (None: the query named a physical type
/// or a class with no mappings, so the plan is exactly what was written).
#[derive(Clone, Debug, PartialEq)]
pub struct SemanticPlan {
    pub plan: IrPlan,
    pub mapping: Option<MappingUsed>,
    /// The mappings a JOIN's right-hand class reads, in the order its sources are joined
    /// (empty: the right side is a physical type, or there is no JOIN).
    pub joined: Vec<MappingUsed>,
    /// The JOIN clause the query wrote, when it wrote one.
    pub join: Option<JoinUsed>,
    /// Resolved `TRAVERSE` hops and their target class mappings (P1-5).
    pub traverses: Vec<TraverseUsed>,
    /// Sorted unique canonical property names referenced (or all class properties on `RETURN *`).
    pub properties: Vec<String>,
}

/// Something about the query worth telling its author; the query still runs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QueryWarning {
    pub code: &'static str,
    pub message: String,
}

/// What applies to the rows of several plans once they are merged, in canonical names.
#[derive(Clone, Debug, PartialEq)]
pub struct Merge {
    pub order: Vec<SortKey>,
    pub offset: usize,
    pub limit: Option<usize>,
}

/// A compiled query: its plans, the class it named, warnings, and the ontology version.
#[derive(Clone, Debug, PartialEq)]
pub struct SemanticCompile {
    pub plans: Vec<SemanticPlan>,
    /// The class MATCH named, by its name or a term's (None: a physical type or no ontology).
    pub class: Option<String>,
    pub warnings: Vec<QueryWarning>,
    pub ontology: Option<OntologyIdentity>,
    /// Set when several plans' rows must be ordered or limited together.
    pub merge: Option<Merge>,
    /// The GROUP BY's aggregate calls as the query wrote them, in order: each plan's Aggregate
    /// holds the same calls in its source's names, position for position.
    pub aggregates: Vec<AggCall>,
}

/// The warning for a class named through a term.
pub const CLASS_TERM: &str = "AIKOQL1050";
/// The warning for a class named through a deprecated term, such as the old name of a renamed
/// class.
pub const DEPRECATED_CLASS_NAME: &str = "AIKOQL1052";

/// Compile `source` against `ontology` for the caller, resolving classes and their terms.
pub fn compile_semantic(
    source: &str,
    subject: &str,
    roles: &[String],
    tenant: Option<&str>,
    registry: &SchemaRegistry,
    ontology: &OntologyRegistry,
) -> Result<SemanticCompile, String> {
    let stmt = crate::parser::parse(source)?;
    crate::semantic::SemanticAnalyzer::new(registry)
        .with_ontology(ontology)
        .analyze(&stmt)
        .map_err(|e| e.to_string())?;
    let mut plan = crate::parser::ast_to_ir_scoped(&stmt, subject, roles, tenant)?;
    let mut out = SemanticCompile {
        plans: vec![],
        class: None,
        warnings: vec![],
        ontology: ontology.identity().cloned(),
        merge: None,
        aggregates: plan
            .operators
            .iter()
            .find_map(|op| match op {
                IrOp::Aggregate { aggs, .. } => Some(aggs.clone()),
                _ => None,
            })
            .unwrap_or_default(),
    };
    let join_info = match &stmt {
        Statement::Match(m) => m.join.as_ref().map(|j| JoinUsed {
            kind: j.kind,
            on_left: j.on.left.clone(),
            on_right: j.on.right.clone(),
        }),
        _ => None,
    };
    let Statement::Match(m) = &stmt else {
        out.plans.push(SemanticPlan {
            plan,
            mapping: None,
            joined: vec![],
            join: None,
            traverses: vec![],
            properties: vec![],
        });
        return Ok(out);
    };
    // the JOIN's right side: a class (or term) reads every source mapped to it.
    // A physical type keeps `joined` empty so physical-type rows are not projected through
    // an ontology mapping; `explain()` still emits `join` so scope-proving callers fail closed.
    let mut joined = vec![];
    if let Some(j) = &m.join {
        if let Some(named) = ontology.resolve_class_name(&j.right_type) {
            warn_term(&mut out, ontology, &j.right_type, named);
            joined = sources(ontology, named.class)
                .into_iter()
                .map(|me| used(me, ontology))
                .collect();
            set_join(&mut plan, named.class, &joined);
        }
    }
    if let (Some(j), Some(left)) = (&m.join, ontology.resolve_class_name(&m.entity)) {
        if let Some(right) = ontology.resolve_class_name(&j.right_type) {
            joined_key_check(&plan, ontology, left.class, right.class)?;
        }
    }
    let Some(named) = ontology.resolve_class_name(&m.entity) else {
        let traverses = resolve_traverses(&plan, None, ontology);
        let properties = collect_properties(&plan, None, &joined, &traverses, ontology);
        out.plans.push(SemanticPlan {
            plan,
            mapping: None,
            joined,
            join: join_info.clone(),
            traverses,
            properties,
        });
        return Ok(out);
    };
    warn_term(&mut out, ontology, &m.entity, named);
    out.class = Some(named.class.to_string());
    let traverses = resolve_traverses(&plan, Some(named.class), ontology);
    let properties = collect_properties(&plan, Some(named.class), &joined, &traverses, ontology);
    let mappings = sources(ontology, named.class);
    if mappings.is_empty() {
        set_scan_type(&mut plan, named.class);
        out.plans.push(SemanticPlan {
            plan,
            mapping: None,
            joined,
            join: join_info,
            traverses,
            properties,
        });
        return Ok(out);
    }
    if mappings.len() > 1 {
        if plan
            .operators
            .iter()
            .any(|op| matches!(op, IrOp::Aggregate { .. }))
        {
            return Err(format!(
                "AIKOQL1036: GROUP BY or an aggregate over class '{}' reads {} sources and would \
                 give one group per source; query one source's type, or each source separately",
                named.class,
                mappings.len()
            ));
        }
        out.merge = merge_of(&plan);
    }
    for me in mappings {
        let mapping = used(me, ontology);
        let mut plan = plan.clone();
        set_scan_type(&mut plan, &me.physical_type);
        let to = |name: &mut String| {
            if let Some(physical) = mapping.physical_of.get(name.as_str()) {
                name.clone_from(physical);
            }
        };
        for op in &mut plan.operators {
            match op {
                IrOp::Filter { predicates } => predicates.iter_mut().for_each(|p| rename(p, &to)),
                IrOp::Sort { keys } => keys.iter_mut().for_each(|k| to(&mut k.field)),
                IrOp::Project { fields } => fields.iter_mut().for_each(to),
                IrOp::Aggregate { keys, aggs } => {
                    keys.iter_mut().for_each(to);
                    aggs.iter_mut()
                        .filter_map(|a| a.field.as_mut())
                        .for_each(to);
                }
                IrOp::Join { on_left, .. } => to(on_left),
                // each source returns the first offset + limit rows; the merge pages them
                IrOp::Limit { limit, offset } if out.merge.is_some() => {
                    *limit = limit.saturating_add(*offset);
                    *offset = 0;
                }
                _ => {}
            }
        }
        plan.description = Some(format!(
            "MATCH {} (mapped to {})",
            m.entity, me.physical_type
        ));
        out.plans.push(SemanticPlan {
            plan,
            mapping: Some(mapping),
            joined: joined.clone(),
            join: join_info.clone(),
            traverses: traverses.clone(),
            properties: properties.clone(),
        });
    }
    Ok(out)
}

/// The mappings `class` is read through: one per physical type. A type holds one source's rows
/// (an import never writes another source's type), and the save refuses two mappings of one class
/// and type that differ in more than their source (ONT-MAP-004), so the first stands for all.
fn sources<'a>(ontology: &'a OntologyRegistry, class: &str) -> Vec<&'a MappingEntry> {
    let mut seen = std::collections::BTreeSet::new();
    ontology
        .mappings_for_class(class)
        .into_iter()
        .filter(|m| seen.insert(m.physical_type.as_str()))
        .collect()
}

/// A mapping as a plan reports it, inheriting `domain`, `classification` and `sensitivity`
/// from its class when omitted on the mapping.
fn used(me: &MappingEntry, ontology: &OntologyRegistry) -> MappingUsed {
    let cls = ontology.definition().classes.get(&me.class);
    MappingUsed {
        source: me.source.clone(),
        physical_type: me.physical_type.clone(),
        class: me.class.clone(),
        physical_of: me.physical_columns(),
        identity: me.identity.clone(),
        storage: me.storage().to_string(),
        ttl_secs: me.ttl_secs,
        watermark: me.watermark.clone(),
        domain: me
            .domain
            .clone()
            .or_else(|| cls.and_then(|c| c.domain.clone())),
        classification: me
            .classification
            .clone()
            .or_else(|| cls.and_then(|c| c.classification.clone())),
        sensitivity: me
            .sensitivity
            .clone()
            .or_else(|| cls.and_then(|c| c.sensitivity.clone())),
        authority: me.authority.clone(),
    }
}

/// Resolve `IrOp::Traverse` hops against the ontology's relationships so `explain()` /
/// `query_plan` expose every reachable target class and physical mapping (P1-5).
fn resolve_traverses(
    plan: &IrPlan,
    start_class: Option<&str>,
    ontology: &OntologyRegistry,
) -> Vec<TraverseUsed> {
    let def = ontology.definition();
    let mut out = Vec::new();
    for op in &plan.operators {
        let IrOp::Traverse {
            rel_type, depth, ..
        } = op
        else {
            continue;
        };
        let Some(rel) = rel_type.as_deref() else {
            // Untyped wildcard traversal: emit an entry with empty targets so
            // scope-proving callers (e.g. fabric verifyScopePayload) fail closed.
            out.push(TraverseUsed {
                rel_type: "*".to_string(),
                depth: *depth,
                target_class: None,
                targets: Vec::new(),
            });
            continue;
        };
        let rd = start_class
            .and_then(|sc| def.relationship(rel, Some(sc)))
            .or_else(|| def.relationship(rel, None))
            .or_else(|| def.relationships_named(rel).next());
        let target_class = rd.and_then(|r| r.range.clone());
        let mut seen_types: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
        let mut targets: Vec<MappingUsed> = Vec::new();
        if let Some(ref tc) = target_class {
            let mut visited: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
            let mut queue: std::collections::VecDeque<(String, usize)> =
                std::collections::VecDeque::new();
            queue.push_back((tc.clone(), 1));
            visited.insert(tc.clone());
            let max_depth = (*depth).max(1);
            while let Some((cls, d)) = queue.pop_front() {
                for me in sources(ontology, &cls) {
                    if seen_types.insert(me.physical_type.clone()) {
                        targets.push(used(me, ontology));
                    }
                }
                if d < max_depth {
                    for next_rel in def.relationships.values() {
                        if next_rel.domain.as_deref() == Some(cls.as_str()) {
                            if let Some(ref next_cls) = next_rel.range {
                                if visited.insert(next_cls.clone()) {
                                    queue.push_back((next_cls.clone(), d + 1));
                                }
                            }
                        }
                    }
                }
            }
        }
        out.push(TraverseUsed {
            rel_type: rel.to_string(),
            depth: *depth,
            target_class,
            targets,
        });
    }
    out
}

/// Collect sorted unique canonical property names referenced by a plan (before physical
/// renaming). On `RETURN *` (no `IrOp::Project`), expands to all declared class properties
/// of the left, joined, and traversed classes.
fn collect_properties(
    plan: &IrPlan,
    class: Option<&str>,
    joined: &[MappingUsed],
    traverses: &[TraverseUsed],
    ontology: &OntologyRegistry,
) -> Vec<String> {
    let mut props: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    let mut has_project = false;
    for op in &plan.operators {
        match op {
            IrOp::Filter { predicates } => {
                for p in predicates {
                    collect_predicate_fields(p, &mut props);
                }
            }
            IrOp::Project { fields } => {
                has_project = true;
                for f in fields {
                    props.insert(f.clone());
                }
            }
            IrOp::Sort { keys } => {
                for k in keys {
                    props.insert(k.field.clone());
                }
            }
            IrOp::Aggregate { keys, aggs } => {
                for k in keys {
                    props.insert(k.clone());
                }
                for a in aggs {
                    if let Some(ref f) = a.field {
                        props.insert(f.clone());
                    }
                }
            }
            IrOp::Join {
                on_left, on_right, ..
            } => {
                props.insert(on_left.clone());
                props.insert(on_right.clone());
            }
            _ => {}
        }
    }
    if !has_project {
        let mut add_class_props = |cls: &str| {
            for pd in ontology.class_properties(cls) {
                props.insert(pd.name.clone());
            }
        };
        if let Some(c) = class {
            add_class_props(c);
        }
        for j in joined {
            add_class_props(&j.class);
        }
        for t in traverses {
            if let Some(ref tc) = t.target_class {
                add_class_props(tc);
            }
            for tm in &t.targets {
                add_class_props(&tm.class);
            }
        }
    }
    props.into_iter().collect()
}

fn collect_predicate_fields(p: &Predicate, out: &mut std::collections::BTreeSet<String>) {
    match p {
        Predicate::Cmp { property, .. } => {
            out.insert(property.clone());
        }
        Predicate::And(a, b) | Predicate::Or(a, b) => {
            collect_predicate_fields(a, out);
            collect_predicate_fields(b, out);
        }
    }
}

fn warn_term(
    out: &mut SemanticCompile,
    ontology: &OntologyRegistry,
    written: &str,
    named: ClassName<'_>,
) {
    let Some(term) = named.term else { return };
    let class = named.class;
    let deprecated = ontology
        .definition()
        .terms
        .iter()
        .find(|t| t.id == term)
        .is_some_and(|t| t.status == DefinitionStatus::Deprecated);
    out.warnings.push(if deprecated {
        QueryWarning {
            code: DEPRECATED_CLASS_NAME,
            message: format!(
                "'{written}' is a deprecated name for class '{class}'; the query reads {class}, \
                 and should name it"
            ),
        }
    } else {
        QueryWarning {
            code: CLASS_TERM,
            message: format!("'{written}' is a term for class '{class}'; the query reads {class}"),
        }
    });
}

/// The JOIN reads `class`'s sources, each on its own column (the class itself when it has
/// none).
fn set_join(plan: &mut IrPlan, class: &str, sources: &[MappingUsed]) {
    for op in &mut plan.operators {
        if let IrOp::Join {
            right_type,
            on_right,
            also,
            ..
        } = op
        {
            let side = |m: &MappingUsed| JoinSide {
                right_type: m.physical_type.clone(),
                on_right: m
                    .physical_of
                    .get(on_right.as_str())
                    .unwrap_or(on_right)
                    .clone(),
            };
            let mut sides = sources.iter().map(side);
            match sides.next() {
                Some(first) => {
                    *also = sides.collect();
                    *right_type = first.right_type;
                    *on_right = first.on_right;
                }
                None => *right_type = class.to_string(),
            }
        }
    }
}

/// The canonical and physical field names `class` reads.
fn fields_of<'a>(
    ontology: &'a OntologyRegistry,
    class: &str,
) -> std::collections::BTreeSet<&'a str> {
    let mut out: std::collections::BTreeSet<&str> = ontology
        .class_properties(class)
        .into_iter()
        .map(|p| p.name.as_str())
        .collect();
    for m in ontology.mappings_for_class(class) {
        for (physical, canonical) in &m.property_map {
            out.insert(physical);
            out.insert(canonical);
        }
    }
    out
}

/// After a JOIN, sorting and grouping read the left row: a key (or aggregate field) only the
/// joined class has would read null on every row, so it is refused.
fn joined_key_check(
    plan: &IrPlan,
    ontology: &OntologyRegistry,
    left: &str,
    right: &str,
) -> Result<(), String> {
    let (mine, theirs) = (fields_of(ontology, left), fields_of(ontology, right));
    let mut keys: Vec<&str> = vec![];
    for op in &plan.operators {
        match op {
            IrOp::Sort { keys: k } => keys.extend(k.iter().map(|k| k.field.as_str())),
            IrOp::Aggregate { keys: k, aggs } => {
                keys.extend(k.iter().map(String::as_str));
                keys.extend(aggs.iter().filter_map(|a| a.field.as_deref()));
            }
            _ => {}
        }
    }
    match keys
        .into_iter()
        .find(|k| !mine.contains(k) && theirs.contains(k))
    {
        Some(k) => Err(format!(
            "AIKOQL1037: '{k}' is a field of the joined class '{right}', not of '{left}'; after a \
             JOIN, ORDER BY and GROUP BY read the left row's fields"
        )),
        None => Ok(()),
    }
}

/// The ORDER BY and LIMIT of `plan` (in the names the query used), when it has either.
fn merge_of(plan: &IrPlan) -> Option<Merge> {
    let mut merge = Merge {
        order: vec![],
        offset: 0,
        limit: None,
    };
    for op in &plan.operators {
        match op {
            IrOp::Sort { keys } => merge.order.clone_from(keys),
            IrOp::Limit { limit, offset } => {
                merge.limit = Some(*limit);
                merge.offset = *offset;
            }
            _ => {}
        }
    }
    (!merge.order.is_empty() || merge.limit.is_some()).then_some(merge)
}

/// The first Scan reads `type_name`.
fn set_scan_type(plan: &mut IrPlan, to: &str) {
    if let Some(IrOp::Scan { type_name, .. }) = plan
        .operators
        .iter_mut()
        .find(|op| matches!(op, IrOp::Scan { .. }))
    {
        *type_name = to.to_string();
    }
}

fn rename(p: &mut Predicate, to: &impl Fn(&mut String)) {
    match p {
        Predicate::Cmp { property, .. } => to(property),
        Predicate::And(a, b) | Predicate::Or(a, b) => {
            rename(a, to);
            rename(b, to);
        }
    }
}
