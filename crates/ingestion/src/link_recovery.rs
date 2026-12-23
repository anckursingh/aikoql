//! A bounded second pass for complete observed domains. It may add evidence after the
//! first-choice candidates were contradicted, or discover a key on a keyless table.

use crate::link_candidates::{affinity, name_match, name_tokens, Affinity};
use crate::link_verify::{child_values, ChildValues};
use crate::ontology_suggest::{class_tokens, GENERIC};
use crate::{ContainerInfo, FieldInfo, KeyProbe, LinkCandidate, Verified, VerifyInput};
use std::collections::{BTreeMap, BTreeSet};
use std::time::Instant;

const MAX_RECOVERY_KEYS: usize = 256;
const MAX_RECOVERY_PAIRS: usize = 50_000;
const MAX_RECOVERY_CELLS: usize = 128_000;
const MAX_KEY_WIDTH: usize = 8;
const MIN_COMPLETE_VALUES: usize = 4;

#[derive(Default)]
pub struct RecoveryPlan {
    pub candidates: Vec<LinkCandidate>,
    pub limited: bool,
}

impl RecoveryPlan {
    fn limited() -> Self {
        Self {
            candidates: Vec::new(),
            limited: true,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum KeyKind {
    Primary,
    Alternate,
    Observed,
}

struct ParentKey<'a> {
    table: &'a ContainerInfo,
    cols: Vec<String>,
    kind: KeyKind,
    values: Option<ChildValues>,
}

struct CellBudget {
    remaining: usize,
    limited: bool,
}

impl CellBudget {
    fn charge(&mut self, rows: usize, columns: usize, deadline: Instant) -> bool {
        let cells = rows.saturating_mul(columns);
        if self.limited || cells > self.remaining || Instant::now() >= deadline {
            self.limited = true;
            return false;
        }
        self.remaining -= cells;
        true
    }
}

fn complete_values(
    input: &VerifyInput,
    table: &str,
    cols: &[String],
    budget: &mut CellBudget,
) -> Option<ChildValues> {
    if cols.iter().any(|col| (input.excluded)(table, col)) {
        return None;
    }
    let rows = input.kept.get(table)?;
    if !rows.complete || !budget.charge(rows.rows.len(), cols.len(), input.deadline) {
        return None;
    }
    let values = child_values(rows, cols, input.max_chars)?;
    (values.uncut && values.distinct.len() >= MIN_COMPLETE_VALUES).then_some(values)
}

fn complete_key(
    input: &VerifyInput,
    table: &str,
    cols: &[String],
    budget: &mut CellBudget,
) -> Option<ChildValues> {
    let values = complete_values(input, table, cols, budget)?;
    let row_count = input.kept.get(table)?.rows.len();
    (!values.repeats && values.distinct.len() == row_count).then_some(values)
}

/// Infer only a distinctive integer identifier on a table with no declared identity.
/// A full, uncut, non-null, unique domain is required; sampled uniqueness is insufficient.
fn observed_key<'a>(
    input: &VerifyInput,
    table: &'a ContainerInfo,
    budget: &mut CellBudget,
) -> Option<ParentKey<'a>> {
    let mut found = None;
    let table_tokens = name_tokens(&table.name);
    let class = class_tokens(&table.name);
    for field in &table.fields {
        let name = name_tokens(&field.name).concat();
        let Some(stem) = name.strip_suffix("id") else {
            continue;
        };
        let entity_named = class.concat() == stem
            || table_tokens.concat() == stem
            || class
                .iter()
                .chain(&table_tokens)
                .any(|token| token.starts_with(stem));
        if stem.len() < 3 || !entity_named || affinity(&field.data_type) != Affinity::Int {
            continue;
        }
        let cols = vec![field.name.clone()];
        let Some(values) = complete_key(input, &table.name, &cols, budget) else {
            continue;
        };
        if !values.distinct.iter().all(|tuple| {
            tuple[0]
                .parse::<i64>()
                .is_ok_and(|n| n.to_string() == tuple[0])
        }) {
            continue;
        }
        if found.is_some() {
            return None; // two observed identifier-like keys: no authoritative choice
        }
        found = Some(ParentKey {
            table,
            cols,
            kind: KeyKind::Observed,
            values: Some(values),
        });
    }
    found
}

fn is_scoped_secondary_id(table: &ContainerInfo, primary: &[String], field: &FieldInfo) -> bool {
    let entity = class_tokens(&table.name);
    let tokens = name_tokens(&field.name);
    !entity.is_empty()
        && !primary.contains(&field.name)
        && !table
            .unique_groups
            .iter()
            .any(|key| key.len() == 1 && key[0] == field.name)
        && tokens.starts_with(&entity)
        && tokens.len() > entity.len() + 1
        && tokens.last().is_some_and(|t| t == "id")
        && affinity(&field.data_type) == Affinity::Int
}

/// A complete observed secondary identifier can be used when the name is scoped
/// to its owning table and contains a meaningful qualifier (e.g. asset_external_id).
fn observed_alternates<'a>(
    input: &VerifyInput<'a>,
    table: &'a ContainerInfo,
    primary: &[String],
    budget: &mut CellBudget,
) -> Vec<ParentKey<'a>> {
    table
        .fields
        .iter()
        .filter_map(|field| {
            if !is_scoped_secondary_id(table, primary, field) {
                return None;
            }
            let cols = vec![field.name.clone()];
            let values = complete_key(input, &table.name, &cols, budget)?;
            Some(ParentKey {
                table,
                cols,
                kind: KeyKind::Observed,
                values: Some(values),
            })
        })
        .collect()
}

fn parent_keys<'a>(input: &VerifyInput<'a>, budget: &mut CellBudget) -> Option<Vec<ParentKey<'a>>> {
    let mut result = Vec::new();
    let mut fields_examined = 0usize;
    for table in &input.meta.containers {
        fields_examined = fields_examined.saturating_add(table.fields.len());
        if fields_examined > MAX_RECOVERY_PAIRS || Instant::now() >= input.deadline {
            return None;
        }
        let primary = input.keys.get(&table.name);
        for (cols, kind) in primary.into_iter().map(|k| (k, KeyKind::Primary)).chain(
            table
                .unique_groups
                .iter()
                .filter(|k| Some(*k) != primary)
                .map(|k| (k, KeyKind::Alternate)),
        ) {
            if cols.is_empty() || cols.len() > MAX_KEY_WIDTH {
                continue;
            }
            result.push(ParentKey {
                table,
                cols: cols.clone(),
                kind,
                values: complete_key(input, &table.name, cols, budget),
            });
            if result.len() > MAX_RECOVERY_KEYS {
                return None;
            }
        }
        if let Some(key) = primary {
            result.extend(observed_alternates(input, table, key, budget));
            if result.len() > MAX_RECOVERY_KEYS {
                return None;
            }
        } else {
            if let Some(key) = observed_key(input, table, budget) {
                result.push(key);
                if result.len() > MAX_RECOVERY_KEYS {
                    return None;
                }
            }
        }
    }
    (!budget.limited).then_some(result)
}

type Group = (String, Vec<String>);

fn group(table: &str, cols: &[String]) -> Group {
    let mut cols = cols.to_vec();
    cols.sort();
    (table.to_string(), cols)
}

fn qualified(source: &str, table: &str, cols: &[String]) -> Vec<String> {
    cols.iter()
        .map(|col| format!("{source}.{table}.{col}"))
        .collect()
}

fn blocked_groups(
    input: &VerifyInput,
    initial: &[LinkCandidate],
    verified: &Verified,
) -> BTreeSet<Group> {
    let rejected: BTreeSet<_> = verified
        .rejected
        .iter()
        .filter_map(|link| link.detail.as_ref())
        .map(|detail| (detail.join_from.clone(), detail.join_to.clone()))
        .collect();
    initial
        .iter()
        .filter(|c| {
            !rejected.contains(&(
                qualified(input.source, &c.child, &c.child_cols),
                qualified(input.source, &c.parent, &c.parent_cols),
            ))
        })
        .map(|c| group(&c.child, &c.child_cols))
        .collect()
}

fn same_declared_kind(child: &FieldInfo, parent: &FieldInfo) -> bool {
    let kind = affinity(&child.data_type);
    kind != Affinity::Unknown && kind != Affinity::Bytes && kind == affinity(&parent.data_type)
}

fn single_match(child: &FieldInfo, parent: &ParentKey<'_>) -> Option<(Vec<String>, f64, String)> {
    let [key] = parent.cols.as_slice() else {
        return None;
    };
    let field = parent.table.fields.iter().find(|f| f.name == *key)?;
    if !same_declared_kind(child, field) {
        return None;
    }
    let c = name_tokens(&child.name);
    let k = name_tokens(key);
    if parent.kind == KeyKind::Observed
        && (c != k || k.iter().all(|t| GENERIC.contains(&t.as_str())))
    {
        return None;
    }
    let (rule, score, predicate) = name_match(
        &c,
        &class_tokens(&parent.table.name),
        &name_tokens(&parent.table.name),
        &k,
    )?;
    if !matches!(rule, "class_key" | "same_key" | "role_key" | "class_name") {
        return None;
    }
    Some((vec![child.name.clone()], score, predicate))
}

/// Component mappings are exact or explicitly parent-qualified. Never guess a permutation
/// or treat the individual components of a composite key as independent unique keys.
fn composite_match(child: &ContainerInfo, parent: &ParentKey<'_>) -> Option<Vec<String>> {
    if parent.cols.len() < 2 {
        return None;
    }
    let class = class_tokens(&parent.table.name);
    let label = name_tokens(&parent.table.name);
    let mut cols = Vec::new();
    for key in &parent.cols {
        let k = name_tokens(key);
        let p = parent.table.fields.iter().find(|f| f.name == *key)?;
        let qualified_class = [class.as_slice(), k.as_slice()].concat();
        let qualified_table = [label.as_slice(), k.as_slice()].concat();
        let mut matches = child.fields.iter().filter(|f| {
            let tokens = name_tokens(&f.name);
            same_declared_kind(f, p)
                && (tokens == k || tokens == qualified_class || tokens == qualified_table)
        });
        let matched = matches.next()?;
        if matches.next().is_some() || cols.contains(&matched.name) {
            return None;
        }
        cols.push(matched.name.clone());
    }
    Some(cols)
}

#[derive(Default)]
struct Possibility {
    count: usize,
    candidate: Option<LinkCandidate>,
}

struct Search<'a, 'b> {
    input: &'b VerifyInput<'a>,
    initial_groups: BTreeSet<Group>,
    blocked: BTreeSet<Group>,
    possible: BTreeMap<Group, Possibility>,
    child_values: BTreeMap<Group, Option<ChildValues>>,
    budget: CellBudget,
}

impl Search<'_, '_> {
    fn consider(
        &mut self,
        child: &ContainerInfo,
        cols: Vec<String>,
        parent: &ParentKey<'_>,
        score: f64,
        predicate: String,
    ) {
        let g = group(&child.name, &cols);
        if self.blocked.contains(&g) {
            return;
        }
        let values = self
            .child_values
            .entry((child.name.clone(), cols.clone()))
            .or_insert_with(|| complete_values(self.input, &child.name, &cols, &mut self.budget));
        let Some(values) = values.as_ref() else {
            return;
        };
        if cols.len() > 1 && values.distinct.len() < 10 {
            return;
        }
        let Some(key_values) = &parent.values else {
            self.possible.entry(g).or_default().count += 1; // a plausible but unexamined parent prevents recovery
            return;
        };
        if !values.distinct.is_subset(&key_values.distinct) {
            return;
        }
        let slot = self.possible.entry(g.clone()).or_default();
        slot.count += 1;
        let rule = match (parent.kind, cols.len()) {
            (_, n) if n > 1 => "qualified_composite",
            (KeyKind::Observed, _) => "observed_key",
            (KeyKind::Alternate, _) => "alternate_unique",
            (KeyKind::Primary, _) if self.initial_groups.contains(&g) => "recovered_parent",
            _ => return, // only reconsider an ordinary parent after its first choices failed
        };
        if cols.len() > 1
            && parent.kind == KeyKind::Primary
            && !self.initial_groups.contains(&g)
            && cols
                .iter()
                .zip(&parent.cols)
                .all(|(c, p)| c.eq_ignore_ascii_case(p))
        {
            return;
        }
        slot.candidate = Some(LinkCandidate {
            child: child.name.clone(),
            child_cols: cols,
            parent: parent.table.name.clone(),
            parent_cols: parent.cols.clone(),
            predicate,
            rule,
            score,
        });
    }
}

fn hierarchy_is_acyclic(
    rows: &crate::KeptRows,
    key: &str,
    reference: &str,
    max_chars: usize,
) -> bool {
    let (Some(key_at), Some(ref_at)) = (
        rows.columns.iter().position(|c| c == key),
        rows.columns.iter().position(|c| c == reference),
    ) else {
        return false;
    };
    let mut links = BTreeMap::new();
    for row in &rows.rows {
        let Some(id) = row.get(key_at).and_then(Option::as_deref) else {
            return false;
        };
        let Some(target) = row.get(ref_at) else {
            return false;
        };
        let target = target.as_deref();
        if id.chars().count() >= max_chars
            || target.is_some_and(|v| v.chars().count() >= max_chars)
            || links.insert(id, target).is_some()
        {
            return false;
        }
    }
    // A real rooted hierarchy has at least one root and every non-null parent exists.
    if !links.values().any(Option::is_none) {
        return false;
    }
    for node in links.keys() {
        let mut current = Some(*node);
        let mut seen = BTreeSet::new();
        while let Some(id) = current {
            if !seen.insert(id) {
                return false;
            }
            let Some(parent) = links.get(id) else {
                return false;
            };
            current = *parent;
        }
    }
    true
}

fn recover_hierarchies(input: &VerifyInput, initial: &[LinkCandidate]) -> Vec<LinkCandidate> {
    let mut result = Vec::new();
    for table in &input.meta.containers {
        let Some([key]) = input.keys.get(&table.name).map(Vec::as_slice) else {
            continue;
        };
        let Some(rows) = input
            .kept
            .get(&table.name)
            .filter(|r| r.complete && r.rows.len() <= 1000)
        else {
            continue;
        };
        if (input.excluded)(&table.name, key) {
            continue;
        }
        let Some(key_field) = table.fields.iter().find(|f| f.name == *key) else {
            continue;
        };
        for field in &table.fields {
            let compact = name_tokens(&field.name).concat();
            if !matches!(
                compact.as_str(),
                "reportsto" | "parentid" | "managerid" | "supervisorid"
            ) || &field.name == key
                || !same_declared_kind(field, key_field)
                || (input.excluded)(&table.name, &field.name)
                || initial
                    .iter()
                    .any(|c| c.child == table.name && c.child_cols == [field.name.clone()])
                || Instant::now() >= input.deadline
            {
                continue;
            }
            let cols = vec![field.name.clone()];
            if child_values(rows, &cols, input.max_chars)
                .is_some_and(|v| v.uncut && v.distinct.len() >= 3)
                && hierarchy_is_acyclic(rows, key, &field.name, input.max_chars)
            {
                result.push(LinkCandidate {
                    child: table.name.clone(),
                    child_cols: cols,
                    parent: table.name.clone(),
                    parent_cols: vec![key.clone()],
                    predicate: name_tokens(&field.name).join("_"),
                    rule: "hierarchy",
                    score: 0.9,
                });
            }
        }
    }
    result
}

/// A complete reference domain can disambiguate a role whose name is expressed
/// in a parent's title/role values (rather than in its entity name).
fn title_supports_role(
    rows: &crate::KeptRows,
    key: &str,
    title: &str,
    role: &[String],
    values: &ChildValues,
    max_chars: usize,
) -> bool {
    let (Some(key_at), Some(title_at)) = (
        rows.columns.iter().position(|c| c == key),
        rows.columns.iter().position(|c| c == title),
    ) else {
        return false;
    };
    let mut matched = BTreeSet::new();
    let mut contrasting = false;
    for row in &rows.rows {
        let (Some(id), Some(label)) = (
            row.get(key_at).and_then(Option::as_ref),
            row.get(title_at).and_then(Option::as_ref),
        ) else {
            continue;
        };
        if id.chars().count() >= max_chars || label.chars().count() >= max_chars {
            continue;
        }
        let tokens = name_tokens(label);
        let supports = role.iter().any(|r| {
            tokens.iter().any(|word| {
                word.len() >= 4 && (r == word || (r.len() >= word.len() + 2 && r.starts_with(word)))
            })
        });
        if values.distinct.contains(&vec![id.clone()]) {
            if !supports {
                return false;
            }
            matched.insert(id);
        } else if !supports {
            contrasting = true;
        }
    }
    contrasting && matched.len() == values.distinct.len()
}

fn role_title_candidates(
    input: &VerifyInput,
    child: &ContainerInfo,
    field: &FieldInfo,
    values: &ChildValues,
    role: &[String],
    budget: &mut usize,
) -> Option<Vec<LinkCandidate>> {
    let mut candidates = Vec::new();
    for parent in input
        .meta
        .containers
        .iter()
        .filter(|p| p.name != child.name)
    {
        if *budget == 0 || Instant::now() >= input.deadline {
            return None;
        }
        *budget -= 1;
        let Some([key]) = input.keys.get(&parent.name).map(Vec::as_slice) else {
            continue;
        };
        let Some(parent_key) = parent.fields.iter().find(|f| f.name == *key) else {
            continue;
        };
        let Some(rows) = input.kept.get(&parent.name).filter(|r| r.complete) else {
            continue;
        };
        if !same_declared_kind(field, parent_key) || (input.excluded)(&parent.name, key) {
            continue;
        }
        for title in &parent.fields {
            if *budget == 0 || Instant::now() >= input.deadline {
                return None;
            }
            *budget -= 1;
            if affinity(&title.data_type) != Affinity::Text
                || (input.excluded)(&parent.name, &title.name)
                || !matches!(
                    name_tokens(&title.name).concat().as_str(),
                    "title" | "jobtitle" | "role" | "position"
                )
            {
                continue;
            }
            if rows.rows.len() > *budget || Instant::now() >= input.deadline {
                return None;
            }
            *budget -= rows.rows.len();
            if title_supports_role(rows, key, &title.name, role, values, input.max_chars) {
                candidates.push(LinkCandidate {
                    child: child.name.clone(),
                    child_cols: vec![field.name.clone()],
                    parent: parent.name.clone(),
                    parent_cols: vec![key.clone()],
                    predicate: role.join("_"),
                    rule: "role_title",
                    score: 0.8,
                });
                break;
            }
        }
    }
    Some(candidates)
}

fn recover_role_titles(
    input: &VerifyInput,
    initial: &[LinkCandidate],
) -> Option<Vec<LinkCandidate>> {
    let mut result = Vec::new();
    let mut budget = MAX_RECOVERY_CELLS;
    for child in &input.meta.containers {
        let Some(rows) = input.kept.get(&child.name).filter(|r| r.complete) else {
            continue;
        };
        for field in &child.fields {
            let tokens = name_tokens(&field.name);
            let role = if tokens.last().is_some_and(|t| t == "id") && tokens.len() > 1 {
                tokens[..tokens.len() - 1].to_vec()
            } else if tokens.len() == 1 {
                let Some(stem) = tokens[0].strip_suffix("id").filter(|s| s.len() >= 6) else {
                    continue;
                };
                vec![stem.to_string()]
            } else {
                continue;
            };
            if field.is_primary_key
                || (input.excluded)(&child.name, &field.name)
                || initial
                    .iter()
                    .any(|c| c.child == child.name && c.child_cols == [field.name.clone()])
            {
                continue;
            }
            if rows.rows.len() > budget || Instant::now() >= input.deadline {
                return None;
            }
            budget -= rows.rows.len();
            let Some(values) =
                child_values(rows, std::slice::from_ref(&field.name), input.max_chars)
                    .filter(|v| v.uncut && v.distinct.len() >= 3)
            else {
                continue;
            };
            let candidates =
                role_title_candidates(input, child, field, &values, &role, &mut budget)?;
            if candidates.len() == 1 {
                result.extend(candidates);
            }
        }
    }
    Some(result)
}

/// A complete partition of externally assigned keys across several small
/// descriptive tables can establish subtype relationships even when the child
/// and parent entity names differ. Sequential IDs and overlapping groups abstain.
struct PartitionDomain<'a> {
    table: &'a ContainerInfo,
    key: String,
    values: BTreeSet<Vec<String>>,
    subtype: bool,
    supertype: bool,
}

fn sparse_integer_domain(values: &BTreeSet<Vec<String>>) -> bool {
    let numbers: Option<Vec<i64>> = values.iter().map(|t| t.first()?.parse().ok()).collect();
    let Some(numbers) = numbers else {
        return false;
    };
    let (Some(min), Some(max)) = (numbers.iter().min(), numbers.iter().max()) else {
        return false;
    };
    max.checked_sub(*min)
        .is_some_and(|span| span as u64 >= 2 * numbers.len() as u64)
}

fn partition_domains<'a>(input: &VerifyInput<'a>) -> Option<Vec<PartitionDomain<'a>>> {
    let mut budget = CellBudget {
        remaining: MAX_RECOVERY_CELLS,
        limited: false,
    };
    let mut result = Vec::new();
    for table in &input.meta.containers {
        let Some([key]) = input.keys.get(&table.name).map(Vec::as_slice) else {
            continue;
        };
        let Some(field) = table.fields.iter().find(|f| f.name == *key) else {
            continue;
        };
        let Some(rows) = input.kept.get(&table.name).filter(|r| r.complete) else {
            continue;
        };
        if affinity(&field.data_type) != Affinity::Int
            || (input.excluded)(&table.name, key)
            || rows.rows.len() < 2
        {
            continue;
        }
        if !budget.charge(rows.rows.len(), 1, input.deadline) {
            return None;
        }
        let cols = vec![key.clone()];
        let Some(values) = child_values(rows, &cols, input.max_chars) else {
            continue;
        };
        if !values.uncut || values.repeats || values.distinct.len() != rows.rows.len() {
            continue;
        }
        let subtype = table.fields.len() >= 2
            && table.fields.len() <= 3
            && table
                .fields
                .iter()
                .filter(|f| f.name != *key)
                .all(|f| affinity(&f.data_type) == Affinity::Text);
        let supertype = table.fields.len() >= 4
            && values.distinct.len() >= 8
            && sparse_integer_domain(&values.distinct);
        if subtype || supertype {
            result.push(PartitionDomain {
                table,
                key: key.clone(),
                values: values.distinct,
                subtype,
                supertype,
            });
        }
        if result.len() > MAX_RECOVERY_KEYS {
            return None;
        }
    }
    Some(result)
}

fn disjoint_partition(parent: &PartitionDomain, children: &[&PartitionDomain]) -> bool {
    if children.len() < 3 {
        return false;
    }
    let mut union = BTreeSet::new();
    for child in children {
        for value in &child.values {
            if !union.insert(value) {
                return false;
            }
        }
    }
    union.len() * 2 >= parent.values.len()
}

fn recover_subtype_partitions(
    input: &VerifyInput,
    verified: &Verified,
) -> Option<Vec<LinkCandidate>> {
    let domains = partition_domains(input)?;
    let mut children_by_parent: BTreeMap<usize, Vec<&PartitionDomain>> = BTreeMap::new();
    for child in domains.iter().filter(|d| d.subtype) {
        if Instant::now() >= input.deadline {
            return None;
        }
        let mut parents = domains.iter().enumerate().filter(|(_, parent)| {
            parent.supertype
                && parent.table.name != child.table.name
                && parent.values.len() > child.values.len()
                && child.values.is_subset(&parent.values)
        });
        let Some((index, _)) = parents.next() else {
            continue;
        };
        if parents.next().is_none() {
            children_by_parent.entry(index).or_default().push(child);
        }
    }
    let mut result = Vec::new();
    for (index, children) in children_by_parent {
        let parent = &domains[index];
        if !disjoint_partition(parent, &children) {
            continue;
        }
        for child in children {
            let from = format!("{}.{}.{}", input.source, child.table.name, child.key);
            if verified.links.iter().any(|link| link.from == from) {
                continue;
            }
            result.push(LinkCandidate {
                child: child.table.name.clone(),
                child_cols: vec![child.key.clone()],
                parent: parent.table.name.clone(),
                parent_cols: vec![parent.key.clone()],
                predicate: class_tokens(&parent.table.name).join("_"),
                rule: "partition_subtype",
                score: 0.85,
            });
        }
    }
    Some(result)
}

/// Build a conservative second-pass shortlist. The entire pass abstains if its key, pair,
/// deadline or output budget is exhausted, because an unseen alternative could be the right key.
pub fn recover_complete_candidates(
    input: &VerifyInput,
    initial: &[LinkCandidate],
    verified: &Verified,
    max: usize,
) -> RecoveryPlan {
    if max == 0 {
        return RecoveryPlan::limited();
    }
    let mut budget = CellBudget {
        remaining: MAX_RECOVERY_CELLS,
        limited: false,
    };
    let Some(parents) = parent_keys(input, &mut budget) else {
        return RecoveryPlan::limited();
    };
    let mut search = Search {
        input,
        initial_groups: initial
            .iter()
            .map(|c| group(&c.child, &c.child_cols))
            .collect(),
        blocked: blocked_groups(input, initial, verified),
        possible: BTreeMap::new(),
        child_values: BTreeMap::new(),
        budget,
    };
    let mut pairs = 0usize;
    for child in &input.meta.containers {
        if !input
            .kept
            .get(&child.name)
            .is_some_and(|rows| rows.complete)
        {
            continue;
        }
        search.child_values.clear();
        for parent in &parents {
            if child.name == parent.table.name {
                continue;
            }
            pairs += 1;
            if search.budget.limited
                || pairs > MAX_RECOVERY_PAIRS
                || Instant::now() >= input.deadline
            {
                return RecoveryPlan::limited();
            }
            if parent.cols.len() == 1 {
                for field in &child.fields {
                    pairs += 1;
                    if pairs > MAX_RECOVERY_PAIRS {
                        return RecoveryPlan::limited();
                    }
                    if input
                        .keys
                        .get(&child.name)
                        .is_some_and(|key| key.len() == 1 && key[0] == field.name)
                    {
                        continue;
                    }
                    if let Some((cols, score, predicate)) = single_match(field, parent) {
                        search.consider(child, cols, parent, score, predicate);
                    }
                }
            } else if let Some(cols) = composite_match(child, parent) {
                search.consider(
                    child,
                    cols,
                    parent,
                    0.9,
                    class_tokens(&parent.table.name).join("_"),
                );
            }
        }
    }
    let mut candidates: Vec<_> = search
        .possible
        .into_values()
        .filter(|p| p.count == 1)
        .filter_map(|p| p.candidate)
        .collect();
    candidates.extend(recover_hierarchies(input, initial));
    if let Some(partitions) = recover_subtype_partitions(input, verified) {
        candidates.extend(partitions);
    }
    if let Some(titles) = recover_role_titles(input, initial) {
        candidates.extend(titles);
    }
    if search.budget.limited || candidates.len() > max || Instant::now() >= input.deadline {
        return RecoveryPlan::limited();
    }
    RecoveryPlan {
        candidates,
        limited: false,
    }
}

/// A scoped secondary key in a partially profiled table must be proven unique
/// by the source engine before any relationship can be inferred from it.
#[derive(Default)]
pub struct SampledRecovery {
    pub candidates: Vec<LinkCandidate>,
    pub probes: usize,
    pub limited: bool,
}

fn sampled_child_matches(
    input: &VerifyInput,
    child: &ContainerInfo,
    field: &FieldInfo,
    parent: &FieldInfo,
) -> bool {
    if field.is_primary_key
        || !same_declared_kind(field, parent)
        || name_tokens(&field.name) != name_tokens(&parent.name)
        || (input.excluded)(&child.name, &field.name)
    {
        return false;
    }
    let cols = vec![field.name.clone()];
    input
        .kept
        .get(&child.name)
        .and_then(|rows| child_values(rows, &cols, input.max_chars))
        .is_some_and(|v| v.uncut && v.distinct.len() >= 3)
}

fn sampled_shortlist(input: &VerifyInput, blocked: &BTreeSet<Group>) -> Option<Vec<LinkCandidate>> {
    let mut by_child: BTreeMap<Group, Vec<LinkCandidate>> = BTreeMap::new();
    let mut pairs = 0usize;
    for parent in &input.meta.containers {
        let Some(primary) = input.keys.get(&parent.name) else {
            continue;
        };
        let Some(rows) = input.kept.get(&parent.name).filter(|r| !r.complete) else {
            continue;
        };
        for field in &parent.fields {
            if !is_scoped_secondary_id(parent, primary, field)
                || (input.excluded)(&parent.name, &field.name)
            {
                continue;
            }
            let cols = vec![field.name.clone()];
            if !child_values(rows, &cols, input.max_chars)
                .is_some_and(|v| v.uncut && !v.repeats && v.distinct.len() >= 10)
            {
                continue;
            }
            for child in input
                .meta
                .containers
                .iter()
                .filter(|c| c.name != parent.name)
            {
                for cf in &child.fields {
                    pairs += 1;
                    if pairs > MAX_RECOVERY_PAIRS || Instant::now() >= input.deadline {
                        return None;
                    }
                    let g = group(&child.name, std::slice::from_ref(&cf.name));
                    if blocked.contains(&g) || !sampled_child_matches(input, child, cf, field) {
                        continue;
                    }
                    by_child.entry(g).or_default().push(LinkCandidate {
                        child: child.name.clone(),
                        child_cols: vec![cf.name.clone()],
                        parent: parent.name.clone(),
                        parent_cols: cols.clone(),
                        predicate: class_tokens(&parent.name).join("_"),
                        rule: "observed_full_key",
                        score: 0.9,
                    });
                }
            }
        }
    }
    Some(
        by_child
            .into_values()
            .filter(|v| v.len() == 1)
            .flatten()
            .collect(),
    )
}

/// A one-character entity initial is too weak to select a parent by itself.
/// Try every matching declared ID domain after ordinary discovery; only a
/// unique complete, exact inclusion across at least 50 values may survive.
fn initial_shortlist(input: &VerifyInput, verified: &Verified) -> Option<Vec<Vec<LinkCandidate>>> {
    let mut groups = Vec::new();
    let mut examined = 0usize;
    for child in &input.meta.containers {
        for field in &child.fields {
            let tokens = name_tokens(&field.name);
            let [initial, suffix] = tokens.as_slice() else {
                continue;
            };
            if initial.len() != 1
                || !initial.bytes().all(|b| b.is_ascii_alphabetic())
                || suffix != "id"
                || (input.excluded)(&child.name, &field.name)
            {
                continue;
            }
            let from = format!("{}.{}.{}", input.source, child.name, field.name);
            if verified.links.iter().any(|link| link.from == from) {
                continue;
            }
            let mut candidates = Vec::new();
            for parent in input
                .meta
                .containers
                .iter()
                .filter(|p| p.name != child.name)
            {
                examined += 1;
                if examined > MAX_RECOVERY_PAIRS || Instant::now() >= input.deadline {
                    return None;
                }
                let class = class_tokens(&parent.name);
                let [entity] = class.as_slice() else {
                    continue;
                };
                let Some([key]) = input.keys.get(&parent.name).map(Vec::as_slice) else {
                    continue;
                };
                if entity.len() < 4
                    || !entity.starts_with(initial)
                    || name_tokens(key) != ["id"]
                    || (input.excluded)(&parent.name, key)
                {
                    continue;
                }
                let Some(parent_field) = parent.fields.iter().find(|f| f.name == *key) else {
                    continue;
                };
                if !same_declared_kind(field, parent_field) {
                    continue;
                }
                let to = format!("{}.{}.{}", input.source, parent.name, key);
                if verified
                    .links
                    .iter()
                    .any(|link| link.from == to && link.to == from)
                {
                    continue;
                }
                candidates.push(LinkCandidate {
                    child: child.name.clone(),
                    child_cols: vec![field.name.clone()],
                    parent: parent.name.clone(),
                    parent_cols: vec![key.clone()],
                    predicate: entity.clone(),
                    rule: "short_initial",
                    score: 0.85,
                });
            }
            if !candidates.is_empty() {
                groups.push(candidates);
            }
        }
    }
    Some(groups)
}

fn recover_initial_abbreviations(
    input: &VerifyInput,
    verified: &Verified,
    probe: &mut dyn KeyProbe,
    max_probes: usize,
    max_candidates: usize,
) -> SampledRecovery {
    let Some(groups) = initial_shortlist(input, verified) else {
        return SampledRecovery {
            limited: true,
            ..Default::default()
        };
    };
    let mut out = SampledRecovery::default();
    for group in groups {
        let mut exact = Vec::new();
        let mut unknown = false;
        for c in group {
            let left = input.deadline.saturating_duration_since(Instant::now());
            if left.is_zero() || out.probes >= max_probes {
                out.limited = true;
                return out;
            }
            let ms = u64::try_from(left.as_millis())
                .unwrap_or(u64::MAX)
                .min(input.ms);
            out.probes += 1;
            match probe.full_relationship(&c, ms) {
                Some((checked, found)) if checked >= 50 && found == checked => exact.push(c),
                Some(_) => {}
                None => unknown = true,
            }
        }
        if !unknown && exact.len() == 1 {
            if out.candidates.len() >= max_candidates {
                out.limited = true;
                return out;
            }
            out.candidates.extend(exact);
        }
    }
    out
}

pub fn recover_sampled_alternates(
    input: &VerifyInput,
    initial: &[LinkCandidate],
    verified: &Verified,
    probe: &mut dyn KeyProbe,
    max_probes: usize,
    max_candidates: usize,
) -> SampledRecovery {
    let Some(candidates) = sampled_shortlist(input, &blocked_groups(input, initial, verified))
    else {
        return SampledRecovery {
            limited: true,
            ..Default::default()
        };
    };
    if candidates.len() > max_candidates {
        return SampledRecovery {
            limited: true,
            ..Default::default()
        };
    }
    let mut out = SampledRecovery::default();
    let mut checked = BTreeMap::new();
    for candidate in candidates {
        let left = input.deadline.saturating_duration_since(Instant::now());
        if left.is_zero() || out.probes >= max_probes {
            out.limited = true;
            break;
        }
        let key = (candidate.parent.clone(), candidate.parent_cols[0].clone());
        let unique = *checked.entry(key).or_insert_with(|| {
            out.probes += 1;
            let ms = u64::try_from(left.as_millis())
                .unwrap_or(u64::MAX)
                .min(input.ms);
            probe.unique_key(&candidate.parent, &candidate.parent_cols[0], ms)
        });
        if unique == Some(true) {
            out.candidates.push(candidate);
        }
    }
    let initials = recover_initial_abbreviations(
        input,
        verified,
        probe,
        max_probes.saturating_sub(out.probes),
        max_candidates.saturating_sub(out.candidates.len()),
    );
    out.probes += initials.probes;
    out.limited |= initials.limited;
    out.candidates.extend(initials.candidates);
    out
}

/// Repeated role groups (e.g. actor_id/actor_label and reviewer_id/reviewer_label)
/// can identify an entity even when the roles omit its name. The matching
/// companion attribute must corroborate each key on the same parent row.
struct RoleProof {
    candidate: LinkCandidate,
    child_companion: String,
    parent_companion: String,
}

fn roles_for_companion(
    input: &VerifyInput,
    child: &ContainerInfo,
    parent: &ContainerInfo,
    key: &FieldInfo,
    companion: &FieldInfo,
) -> Vec<RoleProof> {
    let suffix = name_tokens(&companion.name);
    if affinity(&companion.data_type) != Affinity::Text
        || (input.excluded)(&parent.name, &companion.name)
    {
        return Vec::new();
    }
    child
        .fields
        .iter()
        .filter_map(|field| {
            let tokens = name_tokens(&field.name);
            let (last, role) = tokens.split_last()?;
            if last != "id"
                || role.is_empty()
                || field.is_primary_key
                || !same_declared_kind(field, key)
                || (input.excluded)(&child.name, &field.name)
            {
                return None;
            }
            let expected = [role, suffix.as_slice()].concat();
            let other = child.fields.iter().find(|f| {
                name_tokens(&f.name) == expected
                    && same_declared_kind(f, companion)
                    && !(input.excluded)(&child.name, &f.name)
            })?;
            Some(RoleProof {
                candidate: LinkCandidate {
                    child: child.name.clone(),
                    child_cols: vec![field.name.clone()],
                    parent: parent.name.clone(),
                    parent_cols: vec![key.name.clone()],
                    predicate: role.join("_"),
                    rule: "role_companion",
                    score: 0.8,
                },
                child_companion: other.name.clone(),
                parent_companion: companion.name.clone(),
            })
        })
        .collect()
}

fn role_shortlist(
    input: &VerifyInput,
    blocked: &BTreeSet<Group>,
) -> Option<BTreeMap<Group, Vec<RoleProof>>> {
    let mut groups: BTreeMap<Group, Vec<RoleProof>> = BTreeMap::new();
    let mut pairs = 0usize;
    for parent in &input.meta.containers {
        let Some([key_name]) = input.keys.get(&parent.name).map(Vec::as_slice) else {
            continue;
        };
        let Some(key) = parent.fields.iter().find(|f| &f.name == key_name) else {
            continue;
        };
        let key_tokens = name_tokens(key_name);
        let class = class_tokens(&parent.name);
        if !key_tokens.starts_with(&class)
            || key_tokens.len() <= class.len()
            || key_tokens.last().is_none_or(|t| t != "id")
            || (input.excluded)(&parent.name, key_name)
        {
            continue;
        }
        for child in input
            .meta
            .containers
            .iter()
            .filter(|c| c.name != parent.name)
        {
            for companion in &parent.fields {
                if affinity(&companion.data_type) != Affinity::Text {
                    continue;
                }
                pairs = pairs.saturating_add(child.fields.len().saturating_mul(child.fields.len()));
                if pairs > MAX_RECOVERY_PAIRS || Instant::now() >= input.deadline {
                    return None;
                }
                let roles = roles_for_companion(input, child, parent, key, companion);
                if roles.len() < 2 {
                    continue;
                }
                for proof in roles {
                    let g = group(&child.name, &proof.candidate.child_cols);
                    if !blocked.contains(&g) {
                        groups.entry(g).or_default().push(proof);
                    }
                }
            }
        }
    }
    Some(groups)
}

fn companion_tuples(input: &VerifyInput, proof: &RoleProof) -> Option<Vec<Vec<String>>> {
    let rows = input.kept.get(&proof.candidate.child)?;
    let values = child_values(
        rows,
        &[
            proof.candidate.child_cols[0].clone(),
            proof.child_companion.clone(),
        ],
        input.max_chars,
    )?;
    if !values.uncut {
        return None;
    }
    let tuples: Vec<_> = values
        .distinct
        .into_iter()
        .filter(|t| !t[1].trim().is_empty())
        .collect();
    let labels: BTreeSet<_> = tuples.iter().map(|t| &t[1]).collect();
    (tuples.len() >= 10 && labels.len() >= 2).then_some(tuples)
}

pub fn recover_role_companions(
    input: &VerifyInput,
    initial: &[LinkCandidate],
    verified: &Verified,
    probe: &mut dyn KeyProbe,
    max_probes: usize,
    max_candidates: usize,
) -> SampledRecovery {
    let Some(groups) = role_shortlist(input, &blocked_groups(input, initial, verified)) else {
        return SampledRecovery {
            limited: true,
            ..Default::default()
        };
    };
    if groups.len() > max_candidates {
        return SampledRecovery {
            limited: true,
            ..Default::default()
        };
    }
    let mut out = SampledRecovery::default();
    for proofs in groups.into_values() {
        if proofs
            .iter()
            .any(|p| p.candidate.parent != proofs[0].candidate.parent)
        {
            continue;
        }
        for proof in proofs {
            let Some(tuples) = companion_tuples(input, &proof) else {
                continue;
            };
            let left = input.deadline.saturating_duration_since(Instant::now());
            if left.is_zero() || out.probes >= max_probes {
                out.limited = true;
                return out;
            }
            let ms = u64::try_from(left.as_millis())
                .unwrap_or(u64::MAX)
                .min(input.ms);
            let cols = vec![
                proof.candidate.parent_cols[0].clone(),
                proof.parent_companion,
            ];
            out.probes += 1;
            if probe.probe(&proof.candidate.parent, &cols, &tuples, ms)
                == crate::Probed::Found(tuples.len() as u64)
            {
                out.candidates.push(proof.candidate);
                break;
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn cell_budget_abstains_before_an_excessive_copy() {
        let deadline = Instant::now() + Duration::from_secs(60);
        let mut budget = CellBudget {
            remaining: 100,
            limited: false,
        };
        assert!(budget.charge(10, 5, deadline));
        assert!(!budget.charge(51, 1, deadline));
        assert!(budget.limited);
        assert_eq!(budget.remaining, 50);
        assert!(!budget.charge(1, 1, deadline));
    }
}
