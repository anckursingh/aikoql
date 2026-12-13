//! PR 11 C10: Dataset B (benchmarks/ontology/dataset_b) scored against a real kernel.
//!
//! The reviewed files are read as they are pinned (the digest is checked here too). The
//! ontology is translated into the stored format and read by the kernel's own strict decoder:
//! the translator refuses any key or value it cannot map rather than dropping it. The rows are
//! stored under their mapped containers, with an edge for each reference that resolves to
//! exactly one row (the import's rule). Every question then runs through `metric_exec`:
//! - answerable: every group's value (as a number, tolerance 0), row count and the rate rows used;
//! - unanswerable: the exact category set, from `answerable` and from `query`;
//! - errors: the stable code, a message naming what failed, and no echo of a stored value.

use aikoql_kernel::knowledge::metric::Literal;
use aikoql_kernel::knowledge::metric_plan::{
    Category, FilterOp, Question, QuestionFilter, TimeWindow,
};
use aikoql_kernel::metric_exec::{answerable, query, Answer, Context, ExecError};
use aikoql_kernel::*;
use aikoql_runtime::zones::BundledZones;
use serde_json::{Map, Value as J};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::Arc;

/// The same pin as benchmarks/scripts/test_ontology_dataset_b.py.
const DIGEST: &str = "fbe3855b19dcc264ff5661f29a5341e6ba29909b2488987ec2011e94c8eb7fdd";
const FILES: [&str; 4] = [
    "data.json",
    "ontology.json",
    "questions.json",
    "expected.json",
];

fn dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../benchmarks/ontology/dataset_b")
}

fn load(name: &str) -> J {
    serde_json::from_slice(&std::fs::read(dir().join(name)).unwrap()).unwrap()
}

// ---- the translator: dataset format -> stored format, refusing what it cannot map ----------

fn obj<'a>(v: &'a J, what: &str) -> Result<&'a Map<String, J>, String> {
    v.as_object()
        .ok_or_else(|| format!("{what}: expected an object"))
}

fn only(m: &Map<String, J>, keys: &[&str], what: &str) -> Result<(), String> {
    match m.keys().find(|k| !keys.contains(&k.as_str())) {
        Some(k) => Err(format!("{what}: unknown key {k}")),
        None => Ok(()),
    }
}

fn text<'a>(m: &'a Map<String, J>, key: &str, what: &str) -> Result<&'a str, String> {
    m.get(key)
        .and_then(J::as_str)
        .ok_or_else(|| format!("{what}: {key} must be text"))
}

fn list<'a>(m: &'a Map<String, J>, key: &str, what: &str) -> Result<&'a Vec<J>, String> {
    m.get(key)
        .and_then(J::as_array)
        .ok_or_else(|| format!("{what}: {key} must be a list"))
}

/// A JSON value as a stored value. A number that is neither an i64 nor exact as text is refused.
fn value(j: &J) -> Result<Value, String> {
    Ok(match j {
        J::Null => Value::Null,
        J::Bool(b) => Value::Bool(*b),
        J::Number(n) => match n.as_i64() {
            Some(i) => Value::Int(i),
            None => {
                return Err(format!(
                    "a non-integer number ({n}): send it as decimal text"
                ))
            }
        },
        J::String(s) => Value::Text(s.clone()),
        J::Array(a) => Value::List(a.iter().map(value).collect::<Result<_, _>>()?),
        J::Object(m) => Value::Map(
            m.iter()
                .map(|(k, v)| Ok((k.clone(), value(v)?)))
                .collect::<Result<_, String>>()?,
        ),
    })
}

fn t(s: &str) -> Value {
    Value::Text(s.into())
}

fn vmap(entries: Vec<(&str, Value)>) -> Value {
    Value::Map(
        entries
            .into_iter()
            .map(|(k, v)| (k.to_string(), v))
            .collect(),
    )
}

/// `Class.property` split in two.
fn dotted<'a>(s: &'a str, what: &str) -> Result<(&'a str, &'a str), String> {
    s.split_once('.')
        .filter(|(c, p)| !c.is_empty() && !p.is_empty() && !p.contains('.'))
        .ok_or_else(|| format!("{what}: expected Class.property, got {s}"))
}

/// One property as the stored, global property_def. Property names are global: the same name
/// on two classes must agree on everything but `nullable`, which is nullable if any class says so.
fn merge_property(
    defs: &mut BTreeMap<String, BTreeMap<String, Value>>,
    p: &Map<String, J>,
    what: &str,
) -> Result<String, String> {
    only(
        p,
        &[
            "name",
            "value_type",
            "nullable",
            "decimal",
            "currency",
            "currency_property",
        ],
        what,
    )?;
    let name = text(p, "name", what)?.to_string();
    let mut d: BTreeMap<String, Value> = BTreeMap::new();
    d.insert("name".into(), t(&name));
    d.insert("type".into(), t(text(p, "value_type", what)?));
    let nullable = match p.get("nullable") {
        Some(J::Bool(b)) => *b,
        _ => return Err(format!("{what}: nullable must be a boolean")),
    };
    if let Some(dec) = p.get("decimal") {
        let pair = dec.as_array().filter(|a| a.len() == 2);
        let n = |i: usize| pair.and_then(|a| a[i].as_i64()).map(Value::Int);
        match (n(0), n(1)) {
            (Some(precision), Some(scale)) => {
                d.insert("precision".into(), precision);
                d.insert("scale".into(), scale);
            }
            _ => return Err(format!("{what}: decimal must be [precision, scale]")),
        }
    }
    for key in ["currency", "currency_property"] {
        if p.contains_key(key) {
            d.insert(key.into(), t(text(p, key, what)?));
        }
    }
    match defs.get_mut(&name) {
        None => {
            d.insert("nullable".into(), Value::Bool(nullable));
            defs.insert(name.clone(), d);
        }
        Some(have) => {
            let was = have.remove("nullable");
            if *have != d {
                return Err(format!(
                    "{what}: property {name} conflicts with another class's"
                ));
            }
            let any = matches!(was, Some(Value::Bool(true))) || nullable;
            have.insert("nullable".into(), Value::Bool(any));
        }
    }
    Ok(name)
}

/// The dataset's ontology as a stored ontology map, for `OntologyDef::decode`.
fn stored(o: &J) -> Result<PropertyMap, String> {
    let o = obj(o, "ontology")?;
    only(
        o,
        &[
            "name",
            "version",
            "format_note",
            "classes",
            "relationships",
            "dimensions",
            "metrics",
            "mappings",
        ],
        "ontology",
    )?;
    let mut pm = PropertyMap::new();
    pm.insert("namespace".into(), t(text(o, "name", "ontology")?));
    let version = match o.get("version") {
        Some(J::Number(n)) if n.is_u64() => n.to_string(),
        Some(J::String(s)) => s.clone(),
        _ => return Err("ontology: version must be text or a whole number".into()),
    };
    pm.insert("version".into(), t(&version));

    let mut classes = Vec::new();
    let mut defs = BTreeMap::new();
    for (name, c) in obj(o.get("classes").unwrap_or(&J::Null), "classes")? {
        let what = format!("class {name}");
        let c = obj(c, &what)?;
        only(c, &["properties"], &what)?;
        let mut props = Vec::new();
        for p in list(c, "properties", &what)? {
            props.push(t(&merge_property(&mut defs, obj(p, &what)?, &what)?));
        }
        classes.push(vmap(vec![
            ("name", t(name)),
            ("properties", Value::List(props)),
        ]));
    }
    pm.insert("classes".into(), Value::List(classes));
    pm.insert(
        "property_defs".into(),
        Value::List(defs.into_values().map(Value::Map).collect()),
    );

    // a class's container: `source:container`, as an imported table is named
    let mut mapped: BTreeMap<String, (String, String)> = BTreeMap::new();
    for m in list(o, "mappings", "ontology")? {
        let m = obj(m, "mapping")?;
        only(m, &["class", "source", "container"], "mapping")?;
        let (class, source) = (text(m, "class", "mapping")?, text(m, "source", "mapping")?);
        let physical = format!("{source}:{}", text(m, "container", "mapping")?);
        if mapped
            .insert(class.into(), (source.into(), physical))
            .is_some()
        {
            return Err(format!("mapping: class {class} is mapped twice"));
        }
    }

    // a relationship is a column pair: a stored relationship plus a link on the from-class's mapping
    let mut rels = Vec::new();
    let mut links: BTreeMap<String, Vec<Value>> = BTreeMap::new();
    for r in list(o, "relationships", "ontology")? {
        let r = obj(r, "relationship")?;
        only(
            r,
            &["name", "from", "to", "cardinality", "status"],
            "relationship",
        )?;
        let name = text(r, "name", "relationship")?;
        let what = format!("relationship {name}");
        if text(r, "status", &what)? != "published" {
            return Err(format!(
                "{what}: only a published relationship can be stored"
            ));
        }
        let (from, column) = dotted(text(r, "from", &what)?, &what)?;
        let (to, target_column) = dotted(text(r, "to", &what)?, &what)?;
        let (target_source, target_type) = mapped
            .get(to)
            .ok_or_else(|| format!("{what}: {to} is not mapped"))?;
        if !mapped.contains_key(from) {
            return Err(format!("{what}: {from} is not mapped"));
        }
        rels.push(vmap(vec![
            ("name", t(name)),
            ("domain", t(from)),
            ("range", t(to)),
            ("cardinality", t(text(r, "cardinality", &what)?)),
        ]));
        links.entry(from.into()).or_default().push(vmap(vec![
            ("name", t(name)),
            ("column", t(column)),
            ("target_source", t(target_source)),
            ("target_type", t(target_type)),
            ("target_column", t(target_column)),
        ]));
    }
    pm.insert("relationships".into(), Value::List(rels));
    let mappings = mapped
        .iter()
        .map(|(class, (source, physical))| {
            vmap(vec![
                ("source", t(source)),
                ("physical_type", t(physical)),
                ("class", t(class)),
                (
                    "links",
                    Value::List(links.remove(class).unwrap_or_default()),
                ),
            ])
        })
        .collect();
    pm.insert("mappings".into(), Value::List(mappings));

    // a dimension states no name or status: it is named by its id and published, as intended
    let mut dims = Vec::new();
    for d in list(o, "dimensions", "ontology")? {
        let d = obj(d, "dimension")?;
        only(d, &["id", "property"], "dimension")?;
        let id = text(d, "id", "dimension")?;
        dims.push(vmap(vec![
            ("id", t(id)),
            ("name", t(id)),
            ("property", value(&d["property"])?),
            ("status", t("published")),
        ]));
    }
    pm.insert("dimensions".into(), Value::List(dims));

    // a metric is stored as written, but for three spellings; the strict codec reads the rest
    let mut metrics = Vec::new();
    for m in list(o, "metrics", "ontology")? {
        let mut m = obj(m, "metric")?.clone();
        let what = format!("metric {}", text(&m, "id", "metric")?);
        if let Some(aliases) = m.remove("aliases") {
            let mut out = Vec::new();
            for a in aliases
                .as_array()
                .ok_or(format!("{what}: aliases must be a list"))?
            {
                let a = obj(a, &what)?;
                only(a, &["name"], &what)?;
                out.push(serde_json::json!({"text": text(a, "name", &what)?}));
            }
            m.insert("aliases".into(), J::Array(out));
        }
        if let Some(time) = m.get_mut("time") {
            let tm = time
                .as_object_mut()
                .ok_or(format!("{what}: time must be an object"))?;
            only(tm, &["time", "timezone"], &what)?;
            let at = tm
                .remove("time")
                .ok_or(format!("{what}: time names no property"))?;
            tm.insert("property".into(), at);
        }
        if let Some(entity) = m.remove("entity") {
            let agg = m
                .get_mut("aggregation")
                .and_then(J::as_object_mut)
                .filter(|a| a.get("class").and_then(J::as_str) == Some("semi_additive"))
                .ok_or(format!(
                    "{what}: an entity belongs to a semi-additive metric"
                ))?;
            // the dataset names the entity's property without the stored ref's `kind`
            let e = obj(&entity, &what)?;
            only(e, &["class", "property"], &what)?;
            agg.insert(
                "entity".into(),
                serde_json::json!({"kind": "property", "class": text(e, "class", &what)?,
                                   "property": text(e, "property", &what)?}),
            );
        }
        metrics.push(value(&J::Object(m))?);
    }
    pm.insert("metrics".into(), Value::List(metrics));
    Ok(pm)
}

fn ontology() -> OntologyDef {
    let pm = stored(&load("ontology.json")).expect("translate the dataset ontology");
    OntologyDef::decode(&pm).expect("the kernel decodes the translated ontology")
}

// ---- the rows ---------------------------------------------------------------------------------

fn admin() -> Subject {
    Subject::with_roles("root", &["admin"])
}

struct Store {
    k: Kernel,
    /// FxRate row -> its rate_id, to read the provenance.
    rate_ids: BTreeMap<KOID, String>,
}

/// Every row of data.json under its class's container, targets before the rows that refer to
/// them. A reference gets an edge only when it names exactly one row; `reversed` loads every
/// class's rows in the opposite order.
fn store(def: &OntologyDef, reversed: bool) -> Store {
    let clock = Arc::new(ManualClock::new(10_000));
    let k = Kernel::open(Arc::new(MemoryEngine::new()), clock, 0xB0B).unwrap();
    let data = load("data.json");
    let classes = data["classes"].as_object().unwrap();
    let mapping = |c: &str| def.mappings.iter().find(|m| m.class == c);
    for c in classes.keys() {
        assert!(mapping(c).is_some(), "data for an unmapped class {c}");
    }
    let mut index: BTreeMap<(String, String, String), Vec<KOID>> = BTreeMap::new();
    let mut done: BTreeSet<String> = BTreeSet::new();
    let mut rate_ids = BTreeMap::new();
    while done.len() < classes.len() {
        let before = done.len();
        for (class, rows) in classes {
            let m = mapping(class).unwrap();
            let target = |l: &LinkDef| {
                def.mappings
                    .iter()
                    .find(|t| t.physical_type == l.target_type)
                    .unwrap()
                    .class
                    .clone()
            };
            if done.contains(class) || !m.links.iter().all(|l| done.contains(&target(l))) {
                continue;
            }
            let mut rows: Vec<&J> = rows.as_array().unwrap().iter().collect();
            if reversed {
                rows.reverse();
            }
            for row in rows {
                let row = row.as_object().unwrap();
                let mut req = RememberRequest::create(
                    admin(),
                    Metadata {
                        type_name: m.physical_type.clone(),
                        tenant: None,
                        schema_version: 1,
                        tags: vec![],
                    },
                );
                for (key, v) in row {
                    req.properties.insert(key.clone(), value(v).unwrap());
                }
                for l in &m.links {
                    let key = (
                        target(l),
                        l.target_column.clone(),
                        row_key(row.get(&l.column)),
                    );
                    if let Some([only]) = index.get(&key).map(Vec::as_slice) {
                        req.relationships.push(RelationshipRef {
                            rel_type: l.name.clone(),
                            target: *only,
                            direction: Direction::Outbound,
                        });
                    }
                }
                let koid = k.remember(req).unwrap().koid;
                for (key, v) in row {
                    index
                        .entry((class.clone(), key.clone(), row_key(Some(v))))
                        .or_default()
                        .push(koid);
                }
                if class == "FxRate" {
                    rate_ids.insert(koid, row["rate_id"].as_str().unwrap().to_string());
                }
            }
            done.insert(class.clone());
        }
        assert!(done.len() > before, "the references form a cycle");
    }
    Store { k, rate_ids }
}

fn row_key(v: Option<&J>) -> String {
    match v {
        None | Some(J::Null) => "\u{0}null".into(),
        Some(J::String(s)) => s.clone(),
        Some(other) => other.to_string(),
    }
}

// ---- the questions ----------------------------------------------------------------------------

fn question(q: &J) -> Question {
    let q = q.as_object().unwrap();
    only(q, &["metric", "group_by", "filters", "time"], "question").unwrap();
    let strs = |v: &J| -> Vec<String> {
        v.as_array()
            .unwrap()
            .iter()
            .map(|s| s.as_str().unwrap().to_string())
            .collect()
    };
    let op = |s: &str| match s {
        "eq" => FilterOp::Eq,
        "ne" => FilterOp::Ne,
        "lt" => FilterOp::Lt,
        "le" => FilterOp::Le,
        "gt" => FilterOp::Gt,
        "ge" => FilterOp::Ge,
        other => panic!("filter op {other}"),
    };
    let filters = q.get("filters").map_or(vec![], |f| {
        f.as_array()
            .unwrap()
            .iter()
            .map(|f| {
                let f = f.as_object().unwrap();
                only(f, &["dimension", "op", "value"], "filter").unwrap();
                QuestionFilter {
                    dimension: f["dimension"].as_str().unwrap().into(),
                    op: op(f["op"].as_str().unwrap()),
                    value: Literal::Text(f["value"].as_str().unwrap().into()),
                }
            })
            .collect()
    });
    let time = q.get("time").map(|w| {
        let w = w.as_object().unwrap();
        only(w, &["from", "to", "grain"], "time").unwrap();
        let s = |k: &str| w.get(k).map(|v| v.as_str().unwrap().to_string());
        TimeWindow {
            from: s("from"),
            to: s("to"),
            grain: s("grain"),
        }
    });
    Question {
        metric: q["metric"].as_str().unwrap().into(),
        group_by: q.get("group_by").map_or(vec![], strs),
        filters,
        time,
    }
}

fn ctx() -> Context<'static> {
    Context {
        zones: Some(&BundledZones),
        ..Default::default()
    }
}

fn ask(s: &Store, def: &OntologyDef, q: &Question) -> Result<Answer, ExecError> {
    query(&s.k, &admin(), None, def, q, &ctx())
}

/// A number as text with no trailing fraction zeros: `1139.00` and `1139` compare equal.
fn number(s: &str) -> String {
    assert!(
        !s.is_empty()
            && s.trim_start_matches('-')
                .chars()
                .all(|c| c.is_ascii_digit() || c == '.'),
        "not a plain number: {s}"
    );
    match s.contains('.') {
        true => s.trim_end_matches('0').trim_end_matches('.').to_string(),
        false => s.to_string(),
    }
}

fn key_text(v: &Value) -> String {
    match v {
        Value::Text(s) => s.clone(),
        other => format!("{other:?}"),
    }
}

/// One answer as comparable rows: (group, value, rows), plus the rate ids it used. A count or
/// a derived ratio states no row count or rates (`from` holds its parts); those are then not
/// compared.
type Scored = (
    Vec<(BTreeMap<String, String>, String, Option<usize>)>,
    Option<BTreeSet<String>>,
);

fn scored(s: &Store, a: &Answer) -> Scored {
    let groups = a
        .groups
        .iter()
        .map(|g| {
            let key = g
                .key
                .iter()
                .map(|(d, v)| (d.clone(), key_text(v)))
                .collect();
            (key, number(&g.value.to_string()), Some(g.rows))
        })
        .collect();
    let rates = a
        .provenance
        .rate_rows
        .iter()
        .map(|(_, koid, _)| s.rate_ids[koid].clone())
        .collect();
    (groups, Some(rates))
}

fn expected(id: &str) -> Scored {
    let e = load("expected.json");
    let mut rates = BTreeSet::new();
    let mut stated = false;
    let groups = e["answers"][id]
        .as_array()
        .unwrap()
        .iter()
        .map(|g| {
            assert_eq!(g["tolerance"], "0");
            stated |= g.get("rates").is_some();
            for r in g.get("rates").and_then(J::as_array).into_iter().flatten() {
                rates.insert(r.as_str().unwrap().to_string());
            }
            let key = g["group"]
                .as_object()
                .unwrap()
                .iter()
                .map(|(d, v)| (d.clone(), v.as_str().unwrap().to_string()))
                .collect();
            let rows = g.get("rows").map(|r| r.as_u64().unwrap() as usize);
            (key, number(g["value"].as_str().unwrap()), rows)
        })
        .collect();
    (groups, stated.then_some(rates))
}

fn categories(e: &ExecError) -> BTreeSet<String> {
    e.findings()
        .iter()
        .map(|f| f.category.as_str().to_string())
        .collect()
}

/// What a caller is shown: the evaluation error's text, or the field the surface message names.
fn shown(e: &ExecError) -> String {
    match e {
        ExecError::Eval(inner) => inner.to_string(),
        ExecError::SemiAdditiveTie { at } | ExecError::SemiAdditiveEntity { at } => at.clone(),
        _ => String::new(),
    }
}

/// Everything an error could leak, shown or not.
fn said(e: &ExecError) -> String {
    let shown = match e {
        ExecError::Eval(inner) => inner.to_string(),
        _ => String::new(),
    };
    let findings: Vec<String> = e.findings().iter().map(|f| f.message.clone()).collect();
    format!("{shown}\n{e:?}\n{}", findings.join("\n"))
}

// ---- the gates --------------------------------------------------------------------------------

#[test]
fn the_files_are_the_reviewed_ones() {
    let mut h = Sha256::new();
    for f in FILES {
        h.update(std::fs::read(dir().join(f)).unwrap());
    }
    let got: String = h.finalize().iter().map(|b| format!("{b:02x}")).collect();
    assert_eq!(
        got, DIGEST,
        "Dataset B changed: it needs a new review and a new pin"
    );
}

#[test]
fn the_ontology_decodes_with_no_error_diagnostic() {
    let def = ontology();
    assert_eq!(def.metrics.len(), 15);
    assert_eq!(def.mappings.len(), 11);
    let errors: Vec<String> = def
        .diagnostics()
        .iter()
        .filter(|d| d.severity() == aikoql_kernel::knowledge::diagnostics::Severity::Error)
        .map(|d| d.code().to_string())
        .collect();
    assert!(errors.is_empty(), "{errors:?}");
}

#[test]
fn every_answerable_question_matches_the_expected_answer_exactly() {
    let def = ontology();
    let s = store(&def, false);
    let q = load("questions.json");
    let mut wrong = Vec::new();
    for item in q["answerable"].as_array().unwrap() {
        let id = item["id"].as_str().unwrap();
        match ask(&s, &def, &question(&item["question"])) {
            Ok(a) => {
                let (mut got, want) = (scored(&s, &a), expected(id));
                if want.1.is_none() {
                    got.1 = None;
                }
                // masked by group key, so a group out of order cannot borrow another's mask
                let unstated: BTreeSet<_> = want
                    .0
                    .iter()
                    .filter(|w| w.2.is_none())
                    .map(|w| w.0.clone())
                    .collect();
                for g in got.0.iter_mut().filter(|g| unstated.contains(&g.0)) {
                    g.2 = None;
                }
                if got != want {
                    wrong.push(format!("{id}: got {got:?}\n   want {want:?}"));
                }
            }
            Err(e) => wrong.push(format!("{id}: {} {e:?}", e.code())),
        }
    }
    assert!(
        wrong.is_empty(),
        "{} of 18 wrong:\n{}",
        wrong.len(),
        wrong.join("\n")
    );
}

#[test]
fn every_unanswerable_question_names_exactly_its_categories() {
    let def = ontology();
    let s = store(&def, false);
    let q = load("questions.json");
    let mut wrong = Vec::new();
    for item in q["unanswerable"].as_array().unwrap() {
        let id = item["id"].as_str().unwrap();
        let want: BTreeSet<String> = item["categories"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c.as_str().unwrap().to_string())
            .collect();
        let question = question(&item["question"]);
        let checked = answerable(&s.k, &admin(), None, &def, &question, &ctx());
        let ran = ask(&s, &def, &question);
        for (how, got) in [
            ("answerable", checked.err().map(|e| categories(&e))),
            ("query", ran.as_ref().err().map(categories)),
        ] {
            if got.as_ref() != Some(&want) {
                wrong.push(format!("{id} {how}: got {got:?}, want {want:?}"));
            }
        }
        if id == "U01" {
            let fans = ran
                .err()
                .map(|e| e.findings().iter().any(|f| f.message.contains("fan")))
                .unwrap_or(false);
            assert!(fans, "U01 must say the path fans out");
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

#[test]
fn every_error_question_ends_in_its_code_naming_what_failed_and_echoing_no_value() {
    let def = ontology();
    let s = store(&def, false);
    let q = load("questions.json");
    let mut wrong = Vec::new();
    for item in q["errors"].as_array().unwrap() {
        let id = item["id"].as_str().unwrap();
        let question = question(&item["question"]);
        // structurally answerable: it fails on the rows, not on the question
        if let Err(e) = answerable(&s.k, &admin(), None, &def, &question, &ctx()) {
            wrong.push(format!("{id}: refused before any row: {e:?}"));
            continue;
        }
        let Err(e) = ask(&s, &def, &question) else {
            wrong.push(format!("{id}: answered"));
            continue;
        };
        let text = said(&e);
        if e.code() != item["error"].as_str().unwrap() {
            wrong.push(format!("{id}: code {} want {}", e.code(), item["error"]));
        }
        if !shown(&e).contains(item["names"].as_str().unwrap()) {
            wrong.push(format!(
                "{id}: does not name {}: {}",
                item["names"],
                shown(&e)
            ));
        }
        for never in item["never_echoes"].as_array().unwrap() {
            if text.contains(never.as_str().unwrap()) {
                wrong.push(format!("{id}: echoes {never}"));
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// Answerability as a classifier: answerable questions are positives, unanswerable ones
/// negatives. The error questions are structurally answerable and fail on the data, so they
/// are not scored here.
#[test]
fn answerability_has_f1_one_and_no_false_answerable() {
    let def = ontology();
    let s = store(&def, false);
    let q = load("questions.json");
    let says_yes = |item: &J| {
        answerable(
            &s.k,
            &admin(),
            None,
            &def,
            &question(&item["question"]),
            &ctx(),
        )
        .is_ok()
    };
    let positives = q["answerable"].as_array().unwrap();
    let negatives = q["unanswerable"].as_array().unwrap();
    let tp = positives.iter().filter(|i| says_yes(i)).count();
    let fp = negatives.iter().filter(|i| says_yes(i)).count();
    let fn_ = positives.len() - tp;
    let f1 = 2.0 * tp as f64 / (2 * tp + fp + fn_) as f64;
    println!(
        "answerability: tp {tp} fp {fp} fn {fn_} f1 {f1} false-answerable {fp}/{}",
        negatives.len()
    );
    assert_eq!((fp, fn_), (0, 0), "f1 {f1}");
}

#[test]
fn answers_and_plans_do_not_depend_on_the_order_rows_were_loaded() {
    let def = ontology();
    let (a, b) = (store(&def, false), store(&def, true));
    let q = load("questions.json");
    for item in q["answerable"].as_array().unwrap() {
        let question = question(&item["question"]);
        let plan = |s: &Store| {
            answerable(&s.k, &admin(), None, &def, &question, &ctx())
                .unwrap()
                .digest
        };
        assert_eq!(plan(&a), plan(&b), "{}", item["id"]);
        let run = |s: &Store| scored(s, &ask(s, &def, &question).unwrap());
        assert_eq!(run(&a), run(&b), "{}", item["id"]);
    }
}

// ---- the translator refuses what it cannot map ---------------------------------------------------

fn with(f: impl FnOnce(&mut J)) -> Result<PropertyMap, String> {
    let mut o = load("ontology.json");
    f(&mut o);
    stored(&o)
}

#[test]
fn the_translator_refuses_rather_than_drops() {
    let refused = |f: &dyn Fn(&mut J), want: &str| {
        let err = with(f).expect_err(want);
        assert!(err.contains(want), "{err} should say {want}");
    };
    refused(
        &|o| {
            o["extra"] = J::Bool(true);
        },
        "unknown key extra",
    );
    refused(
        &|o| {
            o["classes"]["Order"]["parent"] = "X".into();
        },
        "unknown key parent",
    );
    refused(
        &|o| {
            o["classes"]["Order"]["properties"][0]["unit"] = "kg".into();
        },
        "unknown key unit",
    );
    // the same name, another type: property names are global
    refused(
        &|o| {
            o["classes"]["Refund"]["properties"][3]["value_type"] = "Int".into();
        },
        "property amount conflicts",
    );
    refused(
        &|o| {
            o["relationships"][0]["status"] = "draft".into();
        },
        "only a published",
    );
    refused(
        &|o| {
            o["relationships"][0]["to"] = "Invoice.invoice_id".into();
        },
        "Invoice is not mapped",
    );
    refused(
        &|o| {
            o["relationships"][0]["from"] = "Order".into();
        },
        "expected Class.property",
    );
    refused(
        &|o| {
            o["mappings"][0]["identity"] = J::Array(vec![]);
        },
        "unknown key identity",
    );
    refused(
        &|o| {
            o["dimensions"][0]["levels"] = J::Array(vec![]);
        },
        "unknown key levels",
    );
    refused(
        &|o| {
            o["metrics"][0]["aliases"][0]["preferred"] = true.into();
        },
        "unknown key preferred",
    );
    refused(
        &|o| {
            o["metrics"][0]["entity"] = serde_json::json!({});
        },
        "semi-additive",
    );
    refused(
        &|o| {
            o["metrics"][0]["time"]["zone"] = "UTC".into();
        },
        "unknown key zone",
    );
    refused(
        &|o| {
            o["metrics"][0]["weight"] = serde_json::json!(0.5);
        },
        "non-integer",
    );
    // a key the stored codec does not know is refused by the kernel, never dropped
    let pm = with(|o| {
        o["metrics"][0]["owner"] = "x".into();
    })
    .unwrap();
    assert!(OntologyDef::decode(&pm).is_err());
}

#[test]
fn nullable_merges_to_nullable_when_any_class_says_so() {
    let def = ontology();
    // Order.currency is not nullable, LegacyOrderA.currency is: the global property is nullable
    assert!(def.property_defs["currency"].nullable);
    assert!(def.property_defs["amount"].nullable);
    assert!(!def.property_defs["customer_id"].nullable);
}

#[test]
fn a_category_name_is_one_of_the_planners() {
    // the dataset's category names are the planner's own spelling
    let all = [
        Category::ConceptAbsent,
        Category::Unmapped,
        Category::MetricUndefined,
        Category::RelationshipMissing,
        Category::SourceInaccessible,
        Category::TimeRangeUnsupported,
        Category::Ambiguous,
        Category::EvidenceInsufficient,
    ];
    let names: BTreeSet<&str> = all.iter().map(Category::as_str).collect();
    let q = load("questions.json");
    for u in q["unanswerable"].as_array().unwrap() {
        for c in u["categories"].as_array().unwrap() {
            assert!(names.contains(c.as_str().unwrap()), "{c}");
        }
    }
}

/// The same definitions listed in another order (every section, a class's properties, a
/// mapping's links) give the same plans, plan digests and answers.
#[test]
fn plans_and_answers_do_not_depend_on_the_order_definitions_are_listed() {
    let def = ontology();
    let mut pm = stored(&load("ontology.json")).unwrap();
    for section in [
        "classes",
        "property_defs",
        "relationships",
        "mappings",
        "dimensions",
        "metrics",
    ] {
        if let Some(Value::List(items)) = pm.get_mut(section) {
            items.reverse();
            for item in items.iter_mut() {
                if let Value::Map(m) = item {
                    // a metric's own lists are its definition (its digest covers them): only
                    // the sections, a class's properties and a mapping's links are reordered
                    for inner in ["properties", "links"] {
                        if let Some(Value::List(l)) = m.get_mut(inner) {
                            l.reverse();
                        }
                    }
                }
            }
        }
    }
    let shuffled = OntologyDef::decode(&pm).unwrap();
    let s = store(&def, false);
    let q = load("questions.json");
    for item in q["answerable"].as_array().unwrap() {
        let question = question(&item["question"]);
        let digest = |d: &OntologyDef| {
            answerable(&s.k, &admin(), None, d, &question, &ctx())
                .unwrap()
                .digest
        };
        assert_eq!(digest(&def), digest(&shuffled), "{}", item["id"]);
        let run = |d: &OntologyDef| scored(&s, &ask(&s, d, &question).unwrap());
        assert_eq!(run(&def), run(&shuffled), "{}", item["id"]);
    }
}
