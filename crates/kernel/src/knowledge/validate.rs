//! The validation stages for an ontology's terms, metrics, dimensions, rules and constraints.
//!
//! Every finding is a [`Diagnostic`]: a stable code, the section and the item's position. None
//! carries a name, literal or stored value, so a finding may be shown to any caller.

use crate::knowledge::definitions::{Aggregation, ConstraintCheck, MetricDef, SemanticRef};
use crate::knowledge::diagnostics::{Diagnostic, Severity};
use crate::knowledge::kom::{KError, KResult};
use crate::knowledge::metric::{AggFunc, ArithOp, MetricExpr};
use crate::knowledge::ontology::OntologyDef;
use std::collections::{BTreeMap, BTreeSet};

/// The sections in their reporting order.
const ORDER: [&str; 8] = [
    "property_defs",
    "relationships",
    "mappings",
    "terms",
    "metrics",
    "dimensions",
    "rules",
    "constraints",
];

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
    let idx = Index::of(def);
    currency_properties(def, &mut f);
    relationships(def, &mut f);
    mappings(def, &mut f);
    structure(def, &idx, &mut f);
    let checked = crate::knowledge::metric_check::check(def);
    for (i, code) in checked.codes {
        f.add(code, "metrics", i);
    }
    for i in checked.cyclic {
        f.add("ONT-GRAPH-001", "metrics", i);
    }
    let shapes = crate::knowledge::metric_check::derived_shape(&def.metrics);
    for (i, shape) in shapes.into_iter().enumerate() {
        if crate::knowledge::metric_check::too_big(shape) {
            f.add("ONT-GRAPH-003", "metrics", i);
        }
    }
    hierarchies(def, &mut f);
    semantics(def, &idx, &mut f);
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

/// Whether no class lists its properties, the shape discovery writes: then every property
/// definition applies to every class, as the registry's `class_properties` says.
pub(crate) fn lists_no_properties(def: &OntologyDef) -> bool {
    def.classes.values().all(|c| c.properties.is_empty())
}

/// Whether `class` has `property`, itself or through its parents. `unlisted` is
/// [`lists_no_properties`] of `def`, computed once by the caller.
pub(crate) fn has_property(def: &OntologyDef, unlisted: bool, class: &str, property: &str) -> bool {
    if unlisted {
        return def.classes.contains_key(class) && def.property_defs.contains_key(property);
    }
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

/// The ids of each section, for lookups that stay cheap with thousands of items.
struct Index<'a> {
    /// The first metric with each id.
    metrics: BTreeMap<&'a str, &'a MetricDef>,
    dimensions: BTreeSet<&'a str>,
    constraints: BTreeSet<&'a str>,
    /// See [`lists_no_properties`].
    unlisted: bool,
}

impl<'a> Index<'a> {
    fn of(def: &'a OntologyDef) -> Self {
        let mut metrics = BTreeMap::new();
        for m in &def.metrics {
            metrics.entry(m.id.as_str()).or_insert(m);
        }
        Index {
            metrics,
            dimensions: def.dimensions.iter().map(|d| d.id.as_str()).collect(),
            constraints: def.constraints.iter().map(|c| c.id.as_str()).collect(),
            unlisted: lists_no_properties(def),
        }
    }
}

fn resolves(def: &OntologyDef, idx: &Index, r: &SemanticRef) -> bool {
    match r {
        SemanticRef::Class(c) => def.classes.contains_key(c),
        SemanticRef::Property { class, property } => {
            has_property(def, idx.unlisted, class, property)
        }
        SemanticRef::Relationship { name, domain } => match domain {
            Some(_) => def.relationship(name, domain.as_deref()).is_some(),
            None => def.relationships_named(name).next().is_some(),
        },
        SemanticRef::Metric(id) => idx.metrics.contains_key(id.as_str()),
        SemanticRef::Dimension(id) => idx.dimensions.contains(id.as_str()),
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
fn expr_resolves(def: &OntologyDef, idx: &Index, e: &MetricExpr) -> bool {
    nodes(e).into_iter().all(|n| match n {
        MetricExpr::Property { class, property } => {
            has_property(def, idx.unlisted, class, property)
        }
        MetricExpr::Metric(id) => idx.metrics.contains_key(id.as_str()),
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

/// A physical type holds one set of rows (an import never writes another source's type), so a
/// class reads it one way: a later mapping of the same class and physical type must equal the
/// first apart from its source.
/// A per-row currency names a Text property listed by every class that lists the amount, on a
/// numeric amount with no fixed currency.
fn currency_properties(def: &OntologyDef, f: &mut Findings) {
    for (i, pd) in def.property_defs.values().enumerate() {
        let Some(code) = &pd.currency_property else {
            continue;
        };
        let text = def
            .property_defs
            .get(code)
            .is_some_and(|c| c.value_type == "Text");
        let numeric = matches!(pd.value_type.as_str(), "Int" | "Float");
        let listed = def
            .classes
            .values()
            .filter(|c| c.properties.contains(&pd.name))
            .all(|c| c.properties.contains(code));
        if !text || !numeric || !listed || pd.currency.is_some() {
            f.add("ONT-STRUCT-011", "property_defs", i);
        }
    }
}

fn mappings(def: &OntologyDef, f: &mut Findings) {
    let mut first: std::collections::BTreeMap<(&str, &str), &crate::MappingEntry> =
        std::collections::BTreeMap::new();
    let mut by_container: std::collections::BTreeMap<(&str, &str), &crate::MappingEntry> =
        std::collections::BTreeMap::new();
    let mut target_classes: std::collections::BTreeMap<(&str, &str), BTreeSet<&str>> =
        std::collections::BTreeMap::new();
    for m in &def.mappings {
        target_classes
            .entry((m.source.as_str(), m.physical_type.as_str()))
            .or_default()
            .insert(m.class.as_str());
    }
    for (i, m) in def.mappings.iter().enumerate() {
        let seen = *first
            .entry((m.class.as_str(), m.physical_type.as_str()))
            .or_insert(m);
        let same = crate::MappingEntry {
            source: m.source.clone(),
            ..seen.clone()
        };
        if same != *m {
            f.add("ONT-MAP-004", "mappings", i);
        }
        // RG-P11-01 / ONT-MAP-007: ttl_secs/watermark only belong on cached mappings,
        // and two mappings of one (source, physical_type) must agree on storage semantics.
        if m.storage() != "cached" && (m.ttl_secs.is_some() || m.watermark.is_some()) {
            f.add("ONT-MAP-007", "mappings", i);
        }
        let prior = *by_container
            .entry((m.source.as_str(), m.physical_type.as_str()))
            .or_insert(m);
        if prior.storage() != m.storage()
            || prior.ttl_secs != m.ttl_secs
            || prior.watermark != m.watermark
            || prior.allow_duplicates != m.allow_duplicates
        {
            f.add("ONT-MAP-007", "mappings", i);
        }
        // ONT-REL-007: link uniqueness, declared relationship match, and range class fit.
        let mut link_names = BTreeSet::new();
        for l in &m.links {
            if !link_names.insert(l.name.as_str()) {
                f.add("ONT-REL-007", "mappings", i);
                continue;
            }
            let rel = def
                .relationship(&l.name, Some(&m.class))
                .or_else(|| def.relationship(&l.name, None));
            let Some(rel) = rel else {
                // Warn rather than error so legacy link-only stored ontologies continue to load.
                f.add("ONT-REL-009", "mappings", i);
                continue;
            };
            if let Some(range) = rel.range.as_deref() {
                if let Some(classes) =
                    target_classes.get(&(l.target_source.as_str(), l.target_type.as_str()))
                {
                    if !classes.contains(range) {
                        f.add("ONT-REL-007", "mappings", i);
                    }
                }
            }
        }
    }
}

fn relationships(def: &OntologyDef, f: &mut Findings) {
    use crate::knowledge::ontology::Cardinality;
    let mut unscoped = BTreeSet::new();
    let mut scoped = BTreeSet::new();
    let mut adj: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for (i, rd) in def.relationships.values().enumerate() {
        // ONT-REL-006: cardinality vs max_count consistency.
        if let Some(max) = rd.max_count {
            let bad = max == 0
                || (matches!(
                    rd.cardinality,
                    Some(Cardinality::OneToOne | Cardinality::ManyToOne)
                ) && max > 1);
            if bad {
                f.add("ONT-REL-006", "relationships", i);
            }
        }
        // ONT-REL-009: missing domain/range or mixed scoped/unscoped definitions of one name.
        if rd.domain.is_none() || rd.range.is_none() {
            f.add("ONT-REL-009", "relationships", i);
        }
        match rd.domain.as_deref() {
            None => {
                unscoped.insert(rd.name.as_str());
            }
            Some(d) => {
                scoped.insert(rd.name.as_str());
                if let Some(r) = rd.range.as_deref() {
                    adj.entry(d).or_default().push(r);
                }
            }
        }
    }
    for (i, rd) in def.relationships.values().enumerate() {
        if unscoped.contains(rd.name.as_str()) && scoped.contains(rd.name.as_str()) {
            f.add("ONT-REL-009", "relationships", i);
        }
        // ONT-REL-008: cycle or self-loop reachable from this relationship's domain.
        if let (Some(d), Some(r)) = (rd.domain.as_deref(), rd.range.as_deref()) {
            if d == r || reaches(&adj, r, d) {
                f.add("ONT-REL-008", "relationships", i);
            }
        }
    }
}

fn reaches(adj: &BTreeMap<&str, Vec<&str>>, start: &str, goal: &str) -> bool {
    let mut visited = BTreeSet::new();
    let mut stack = vec![start];
    while let Some(node) = stack.pop() {
        if node == goal {
            return true;
        }
        if visited.insert(node) {
            if let Some(nexts) = adj.get(node) {
                stack.extend(nexts.iter().copied());
            }
        }
    }
    false
}

/// A text two terms of one domain and locale give two meanings (compared without case or
/// surrounding space; a text with no locale is in every locale), and a term with two preferred
/// aliases in one locale: each reported on the later term. Nothing picks one of the meanings.
fn ambiguous_texts(def: &OntologyDef, f: &mut Findings) {
    use std::collections::BTreeMap;
    // per text: each locale's first two meanings (a third adds nothing: any new meaning already
    // differs from one of two), so a text many terms share costs its locales, not its terms
    type Seen<'a> = BTreeMap<Option<&'a str>, Vec<&'a SemanticRef>>;
    let mut seen: BTreeMap<(Option<&str>, String), Seen<'_>> = BTreeMap::new();
    for (i, t) in def.terms.iter().enumerate() {
        let own = t.locale.as_deref();
        let texts = std::iter::once((t.label.as_str(), own)).chain(
            t.aliases
                .iter()
                .map(|a| (a.text.as_str(), a.locale.as_deref().or(own))),
        );
        let mut flagged = false;
        for (text, locale) in texts {
            let key = (t.domain.as_deref(), text.trim().to_lowercase());
            let earlier = seen.entry(key).or_default();
            let overlaps = |l: Option<&str>| l.is_none() || locale.is_none() || l == locale;
            flagged |= earlier
                .iter()
                .any(|(l, means)| overlaps(*l) && means.iter().any(|m| *m != &t.refers_to));
            let here = earlier.entry(locale).or_default();
            if here.len() < 2 && !here.contains(&&t.refers_to) {
                here.push(&t.refers_to);
            }
        }
        let mut preferred: BTreeMap<Option<&str>, u32> = BTreeMap::new();
        for a in t.aliases.iter().filter(|a| a.preferred) {
            *preferred.entry(a.locale.as_deref().or(own)).or_default() += 1;
        }
        if flagged || preferred.values().any(|n| *n > 1) {
            f.add("ONT-STRUCT-010", "terms", i);
        }
    }
}

fn structure(def: &OntologyDef, idx: &Index, f: &mut Findings) {
    let dim = |id: &String| idx.dimensions.contains(id.as_str());
    let missing = |r: &SemanticRef| !resolves(def, idx, r);

    ids(f, "terms", def.terms.iter().map(|t| t.id.as_str()));
    for (i, t) in def.terms.iter().enumerate() {
        if blank(&t.label) || t.aliases.iter().any(|a| blank(&a.text)) {
            f.add("ONT-STRUCT-008", "terms", i);
        }
        if missing(&t.refers_to) {
            f.add("ONT-STRUCT-007", "terms", i);
        }
    }
    // a text means one class: the class of that name, or the one every class term using it means
    let mut named: std::collections::BTreeMap<&str, &str> = std::collections::BTreeMap::new();
    for (i, t) in def.terms.iter().enumerate() {
        let Some((class, texts)) = crate::knowledge::ontology::class_term(t) else {
            continue;
        };
        let mut clash = false;
        for text in texts {
            let means = match def.classes.get_key_value(text) {
                Some((own, _)) => own.as_str(),
                None => named.entry(text).or_insert(class),
            };
            clash |= means != class;
        }
        if clash {
            f.add("ONT-STRUCT-009", "terms", i);
        }
    }

    ambiguous_texts(def, f);

    ids(f, "metrics", def.metrics.iter().map(|m| m.id.as_str()));
    for (i, m) in def.metrics.iter().enumerate() {
        if blank(&m.name) || m.aliases.iter().any(|a| blank(&a.text)) {
            f.add("ONT-STRUCT-008", "metrics", i);
        }
        let semi_over = match &m.aggregation {
            Some(Aggregation::SemiAdditive {
                non_additive_over, ..
            }) => non_additive_over.as_slice(),
            _ => &[],
        };
        if m.grain.iter().any(missing)
            || !m.dimensions.iter().all(dim)
            || !semi_over.iter().all(|d| d == TIME || dim(d))
            || m.time.as_ref().is_some_and(|t| missing(&t.time))
            || !expr_resolves(def, idx, &m.expression)
            || !m.filters.iter().all(|e| expr_resolves(def, idx, e))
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
        let known = |c: &String| idx.constraints.contains(c.as_str());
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
                    || !properties
                        .iter()
                        .all(|p| has_property(def, idx.unlisted, class, p)),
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

// ---- stage 3: graph --------------------------------------------------------------------------

/// Dimension hierarchies: unique level names, parents that exist, and no level above itself.
fn hierarchies(def: &OntologyDef, f: &mut Findings) {
    for (i, d) in def.dimensions.iter().enumerate() {
        let mut parent: BTreeMap<&str, Option<&str>> = BTreeMap::new();
        let mut bad = false;
        for l in &d.levels {
            bad |= parent
                .insert(l.name.as_str(), l.parent.as_deref())
                .is_some();
        }
        // from each level, walking up must reach a top level within as many steps as levels
        for l in &d.levels {
            let mut cur = Some(l.name.as_str());
            let mut steps = 0;
            while let Some(c) = cur {
                match parent.get(c) {
                    Some(p) if steps <= d.levels.len() => cur = *p,
                    _ => {
                        bad = true;
                        break;
                    }
                }
                steps += 1;
            }
        }
        if bad {
            f.add("ONT-GRAPH-002", "dimensions", i);
        }
    }
}

// ---- stage 6: metric semantics -------------------------------------------------------------

fn agg_class<'a>(idx: &Index<'a>, id: &str) -> Option<&'a Aggregation> {
    idx.metrics.get(id).and_then(|m| m.aggregation.as_ref())
}

/// Whether an expression sums or counts rows, or adds such sums up, so it can be summed again.
/// Walks only through `+`, `-` and scaling by a constant.
fn additive(idx: &Index, e: &MetricExpr) -> bool {
    let mut stack = vec![e];
    while let Some(n) = stack.pop() {
        let ok = match n {
            MetricExpr::Agg { func, .. } => matches!(func, AggFunc::Sum | AggFunc::Count),
            MetricExpr::Arith {
                op: ArithOp::Add | ArithOp::Sub,
                left,
                right,
            } => {
                stack.push(left);
                stack.push(right);
                true
            }
            MetricExpr::Arith {
                op: ArithOp::Mul,
                left,
                right,
            } => match (left.as_ref(), right.as_ref()) {
                (MetricExpr::Literal { .. }, other) | (other, MetricExpr::Literal { .. }) => {
                    stack.push(other);
                    true
                }
                _ => false,
            },
            // an unknown metric is reported by the structure stage
            MetricExpr::Metric(id) => agg_class(idx, id).is_none_or(|a| {
                matches!(a, Aggregation::Additive | Aggregation::SemiAdditive { .. })
            }),
            _ => false,
        };
        if !ok {
            return false;
        }
    }
    true
}

/// In `non_additive_over`, the metric's own time rather than a dimension.
const TIME: &str = "time";

fn semantics(def: &OntologyDef, idx: &Index, f: &mut Findings) {
    for (i, m) in def.metrics.iter().enumerate() {
        let sliced = |d: &str| m.dimensions.iter().any(|x| x == d);
        let grain_ok = !m.grain.is_empty()
            && m.grain.iter().all(|g| match g {
                SemanticRef::Class(_) | SemanticRef::Property { .. } => true,
                SemanticRef::Dimension(d) => sliced(d),
                SemanticRef::Metric(_) | SemanticRef::Relationship { .. } => false,
            });
        if !grain_ok {
            f.add("ONT-METRIC-003", "metrics", i);
        }

        let all = nodes(&m.expression);
        let refs: Vec<&str> = all
            .iter()
            .filter_map(|n| match n {
                MetricExpr::Metric(r) => Some(r.as_str()),
                _ => None,
            })
            .collect();
        let class_ok = match &m.aggregation {
            None | Some(Aggregation::NonAdditive) => true,
            Some(Aggregation::Additive) | Some(Aggregation::SemiAdditive { .. }) => {
                additive(idx, &m.expression)
            }
            Some(Aggregation::Derived) => {
                !refs.is_empty() && !all.iter().any(|n| matches!(n, MetricExpr::Agg { .. }))
            }
        };
        if !class_ok {
            f.add("ONT-METRIC-006", "metrics", i);
        }

        if let Some(Aggregation::SemiAdditive {
            non_additive_over, ..
        }) = &m.aggregation
        {
            if !non_additive_over.iter().all(|d| d == TIME || sliced(d)) {
                f.add("ONT-METRIC-005", "metrics", i);
            }
            // over time: the metric has a time, and its entity is a property of its one grain
            // class, so each entity's rows can be ordered and picked
            if let Some(Aggregation::SemiAdditive { entity, .. }) = &m.aggregation {
                // the grain's one class (dimensions in the grain aside)
                let classes: Vec<&String> = m
                    .grain
                    .iter()
                    .filter_map(|g| match g {
                        SemanticRef::Class(c) => Some(c),
                        _ => None,
                    })
                    .collect();
                let entity_ok = match (entity, classes.as_slice()) {
                    (SemanticRef::Property { class, property }, [grain]) => {
                        class == *grain
                            && def
                                .classes
                                .get(class)
                                .is_some_and(|c| c.properties.iter().any(|p| p == property))
                    }
                    _ => false,
                };
                let timed = !non_additive_over.iter().any(|d| d == TIME) || m.time.is_some();
                if !entity_ok || !timed {
                    f.add("ONT-METRIC-008", "metrics", i);
                }
            }
        }
        // summing or averaging a metric again: never a non-additive or derived one, and a
        // semi-additive one only per each dimension it cannot sum over
        let in_grain = |d: &str| {
            m.grain
                .iter()
                .any(|g| matches!(g, SemanticRef::Dimension(x) if x == d))
        };
        for n in &all {
            let MetricExpr::Agg {
                func: AggFunc::Sum | AggFunc::Avg,
                arg,
                ..
            } = n
            else {
                continue;
            };
            for inner in nodes(arg) {
                let MetricExpr::Metric(r) = inner else {
                    continue;
                };
                match agg_class(idx, r) {
                    Some(Aggregation::NonAdditive) | Some(Aggregation::Derived) => {
                        f.add("ONT-METRIC-004", "metrics", i)
                    }
                    Some(Aggregation::SemiAdditive {
                        non_additive_over, ..
                    }) if !non_additive_over.iter().all(|d| in_grain(d)) => {
                        f.add("ONT-METRIC-005", "metrics", i)
                    }
                    _ => {}
                }
            }
        }

        if m.aggregation == Some(Aggregation::Derived) {
            let grains: BTreeSet<BTreeSet<&SemanticRef>> = refs
                .iter()
                .filter_map(|r| idx.metrics.get(r))
                .map(|x| x.grain.iter().collect())
                .collect();
            if grains.len() > 1 {
                f.add("ONT-METRIC-007", "metrics", i);
            }
        }
    }
}
