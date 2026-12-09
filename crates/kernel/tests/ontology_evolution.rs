//! Ontology evolution: the change between two versions is graded patch, minor or major by what a
//! reader of the old version would notice, and an unknown change is never graded below major.

mod ontology_shop;
use aikoql_kernel::knowledge::evolution::{classify, ChangeKind, Level, SemanticVersion};
use aikoql_kernel::knowledge::metric::AggFunc;
use aikoql_kernel::knowledge::ontology::PropertyDef;
use aikoql_kernel::{
    ClassDef, ConstraintCheck, DefinitionStatus, MappingEntry, MetricExpr, OntologyDef,
    OntologyOrigin, RelDef, SemanticRef, TermAlias, TermDef, Value,
};
use ontology_shop::*;

/// The definition with a top-level key this server does not know set to `v`.
fn with_key(def: &OntologyDef, key: &str, v: Value) -> OntologyDef {
    let mut m = def.to_property_map();
    m.insert(key.into(), v);
    OntologyDef::from_property_map(&m).expect("decodes")
}

fn mapping(source: &str, class: &str) -> MappingEntry {
    MappingEntry {
        source: source.into(),
        physical_type: "table".into(),
        class: class.into(),
        ..Default::default()
    }
}

/// `(section, element, kind, level)` of every change, in the order `classify` gives them.
fn changes(old: &OntologyDef, new: &OntologyDef) -> Vec<(String, String, ChangeKind, Level)> {
    classify(old, new)
        .changes
        .into_iter()
        .map(|c| (c.section.to_string(), c.element, c.kind, c.level))
        .collect()
}

fn level(old: &OntologyDef, new: &OntologyDef) -> Option<Level> {
    classify(old, new).level
}

/// The diff-classification table: one row per kind of change, with the grade a reader of the old
/// version needs.
#[test]
fn diff_classification_table() {
    type Edit = fn(&mut OntologyDef);
    let rows: Vec<(&str, Edit, Level)> = vec![
        (
            "class description",
            |d| d.classes.get_mut("Order").unwrap().description = Some("Placed orders".into()),
            Level::Patch,
        ),
        ("class added", |d| class(d, "Invoice", &[]), Level::Minor),
        (
            "class removed",
            |d| {
                d.classes.remove("Customer");
            },
            Level::Major,
        ),
        (
            // grades minor only once queries resolve the old name through the alias; until then a
            // query on the old name finds no class, so a rename breaks its readers
            "class renamed, the old name kept as an alias",
            |d| {
                d.classes.remove("Customer");
                class(d, "Client", &[]);
                d.terms.push(TermDef {
                    id: "customer".into(),
                    label: "Customer".into(),
                    aliases: vec![],
                    description: None,
                    refers_to: SemanticRef::Class("Client".into()),
                    locale: None,
                    domain: None,
                    evidence_refs: vec![],
                    status: DefinitionStatus::Deprecated,
                });
            },
            Level::Major,
        ),
        (
            "class gains a property",
            |d| class_props(d, "Customer", &["region", "status"]),
            Level::Minor,
        ),
        (
            "class loses a property",
            |d| class_props(d, "Customer", &[]),
            Level::Major,
        ),
        (
            "class parent",
            |d| d.classes.get_mut("Order").unwrap().parent = Some("Customer".into()),
            Level::Major,
        ),
        (
            "property type",
            |d| d.property_defs.get_mut("quantity").unwrap().value_type = "Float".into(),
            Level::Major,
        ),
        (
            "property becomes required",
            |d| {
                d.property_defs.get_mut("status").unwrap().required = true;
            },
            Level::Major,
        ),
        (
            "property unit",
            |d| d.property_defs.get_mut("quantity").unwrap().unit = Some("kg".into()),
            Level::Major,
        ),
        (
            "property currency",
            |d| d.property_defs.get_mut("amount").unwrap().currency = Some("USD".into()),
            Level::Major,
        ),
        (
            "property added",
            |d| {
                d.property_defs.insert(
                    "note".into(),
                    PropertyDef {
                        name: "note".into(),
                        value_type: "Text".into(),
                        nullable: true,
                        ..Default::default()
                    },
                );
            },
            Level::Minor,
        ),
        (
            "property removed",
            |d| {
                d.property_defs.remove("quantity");
            },
            Level::Major,
        ),
        (
            "relationship added",
            |d| {
                d.insert_relationship(RelDef {
                    name: "billed_to".into(),
                    domain: Some("Order".into()),
                    range: Some("Customer".into()),
                    ..Default::default()
                });
            },
            Level::Minor,
        ),
        (
            "relationship range",
            |d| {
                for r in d.relationships.values_mut() {
                    r.range = Some("Order".into());
                }
            },
            Level::Major,
        ),
        (
            "relationship removed",
            |d| d.relationships.clear(),
            Level::Major,
        ),
        (
            "term label",
            |d| d.terms[0].label = "Sales".into(),
            Level::Patch,
        ),
        (
            "term alias added",
            |d| d.terms[0].aliases.push(alias("Revenue")),
            Level::Minor,
        ),
        (
            "term alias removed",
            |d| d.terms[0].aliases.clear(),
            Level::Major,
        ),
        (
            "term meaning",
            |d| d.terms[0].refers_to = SemanticRef::Metric("order_count".into()),
            Level::Major,
        ),
        (
            "term deprecated",
            |d| d.terms[0].status = DefinitionStatus::Deprecated,
            Level::Minor,
        ),
        (
            "term approved",
            |d| d.terms[0].status = DefinitionStatus::Approved,
            Level::Patch,
        ),
        (
            "metric description",
            |d| d.metrics[0].description = Some("Money in".into()),
            Level::Patch,
        ),
        (
            "metric certification",
            |d| d.metrics[0].certification = Some("cert-1".into()),
            Level::Patch,
        ),
        (
            "metric expression",
            |d| d.metrics[0].expression = agg(AggFunc::Max, prop("Order", "amount")),
            Level::Major,
        ),
        (
            "metric grain",
            |d| d.metrics[0].grain = vec![SemanticRef::Class("Customer".into())],
            Level::Major,
        ),
        (
            "metric gains a dimension",
            |d| d.metrics[0].dimensions.push("region".into()),
            Level::Minor,
        ),
        (
            "metric added",
            |d| {
                d.metrics.push(metric(
                    "units",
                    agg(AggFunc::Sum, prop("Order", "quantity")),
                    aikoql_kernel::Aggregation::Additive,
                ))
            },
            Level::Minor,
        ),
        (
            "metric removed",
            |d| {
                d.metrics.retain(|m| m.id != "aov");
            },
            Level::Major,
        ),
        (
            "dimension name",
            |d| d.dimensions[0].name = "Sales region".into(),
            Level::Patch,
        ),
        (
            "dimension property",
            |d| d.dimensions[0].property = pref("Order", "status"),
            Level::Major,
        ),
        (
            "rule name",
            |d| d.rules[0].name = "Lifecycle".into(),
            Level::Patch,
        ),
        (
            "rule statement",
            |d| d.rules[0].statement = "An order is open until it ships.".into(),
            Level::Major,
        ),
        (
            "constraint values",
            |d| {
                if let ConstraintCheck::AllowedValues { values, .. } = &mut d.constraints[0].check {
                    values.push("void".into());
                }
            },
            Level::Major,
        ),
        (
            "mapping added",
            |d| d.mappings.push(mapping("crm.orders", "Order")),
            Level::Minor,
        ),
        ("namespace", |d| d.namespace = "store".into(), Level::Major),
        (
            "caller version text",
            |d| d.version = "2".into(),
            Level::Patch,
        ),
        (
            "origin",
            |d| d.origin = Some(OntologyOrigin::Hybrid),
            Level::Patch,
        ),
    ];
    let base = shop();
    for (name, edit, want) in rows {
        let mut new = base.clone();
        edit(&mut new);
        assert_eq!(level(&base, &new), Some(want), "{name}");
    }
    let mut mapped = base.clone();
    mapped.mappings.push(mapping("crm.orders", "Order"));
    let mut unmapped = mapped.clone();
    unmapped.mappings.clear();
    assert_eq!(
        level(&mapped, &unmapped),
        Some(Level::Major),
        "mapping removed"
    );
}

fn class_props(d: &mut OntologyDef, name: &str, props: &[&str]) {
    let c: &mut ClassDef = d.classes.get_mut(name).unwrap();
    c.properties = props.iter().map(|p| p.to_string()).collect();
}

fn alias(text: &str) -> TermAlias {
    TermAlias {
        text: text.into(),
        locale: None,
        preferred: false,
        source: None,
    }
}

#[test]
fn identical_versions_have_no_change() {
    let d = shop();
    let e = classify(&d, &d.clone());
    assert!(e.changes.is_empty(), "{e:?}");
    assert_eq!(e.level, None);
    assert!(e.diagnostics().is_empty());
}

#[test]
fn a_change_names_its_section_element_and_kind() {
    let base = shop();
    let mut new = base.clone();
    new.classes.remove("Customer");
    class(&mut new, "Invoice", &[]);
    new.metrics[0].description = Some("Money in".into());
    assert_eq!(
        changes(&base, &new),
        vec![
            (
                "classes".into(),
                "Customer".into(),
                ChangeKind::Removed,
                Level::Major
            ),
            (
                "classes".into(),
                "Invoice".into(),
                ChangeKind::Added,
                Level::Minor
            ),
            (
                "metrics".into(),
                "revenue".into(),
                ChangeKind::Changed,
                Level::Patch
            ),
        ]
    );
    let e = classify(&base, &new);
    assert_eq!(e.level, Some(Level::Major));
    let changed = e
        .changes
        .iter()
        .find(|c| c.kind == ChangeKind::Changed)
        .unwrap();
    assert_eq!(changed.fields, vec!["description".to_string()]);
}

/// A relationship is one element per name and domain: the same name on a new domain is an
/// addition, not a change of the first.
#[test]
fn a_relationship_is_keyed_by_name_and_domain() {
    let base = shop();
    let mut new = base.clone();
    new.insert_relationship(RelDef {
        name: "placed_by".into(),
        domain: Some("Customer".into()),
        range: Some("Customer".into()),
        ..Default::default()
    });
    let c = changes(&base, &new);
    assert_eq!(c.len(), 1, "{c:?}");
    assert_eq!((c[0].2, c[0].3), (ChangeKind::Added, Level::Minor));
    assert!(
        c[0].1.contains("placed_by") && c[0].1.contains("Customer"),
        "{c:?}"
    );
}

/// Stage 9: a breaking change is reported, and a removed alias is reported on its own, since the
/// old name stops resolving.
#[test]
fn compatibility_stage_reports_a_breaking_change() {
    let base = shop();
    let mut new = base.clone();
    new.terms[0].aliases.clear();
    let codes: Vec<String> = classify(&base, &new)
        .diagnostics()
        .iter()
        .map(|d| d.code().to_string())
        .collect();
    assert!(codes.contains(&"ONT-COMPAT-001".to_string()), "{codes:?}");
    assert!(codes.contains(&"ONT-COMPAT-002".to_string()), "{codes:?}");
    let mut minor = base.clone();
    class(&mut minor, "Invoice", &[]);
    assert!(classify(&base, &minor).diagnostics().is_empty());
}

/// A key this server does not know may carry meaning, so any change to one is major: at the top
/// level and inside an element.
#[test]
fn an_unknown_key_change_is_major() {
    let base = shop();
    let added = with_key(&base, "x_future", Value::Text("a".into()));
    assert_eq!(level(&base, &added), Some(Level::Major));
    let changed = with_key(&base, "x_future", Value::Text("b".into()));
    assert_eq!(level(&added, &changed), Some(Level::Major));

    let mut m = base.to_property_map();
    let Some(Value::List(classes)) = m.get_mut("classes") else {
        panic!("classes")
    };
    let Value::Map(c) = &mut classes[0] else {
        panic!("a class")
    };
    c.insert("x_future".into(), Value::Int(1));
    let inner = OntologyDef::from_property_map(&m).expect("decodes");
    assert_eq!(level(&base, &inner), Some(Level::Major));
}

#[test]
fn semantic_versions_parse_strictly_and_step_by_level() {
    let v = SemanticVersion::parse("1.2.3").unwrap();
    assert_eq!(v.to_string(), "1.2.3");
    for bad in [
        "",
        "1.2",
        "1.2.3.4",
        "01.2.3",
        "1.-2.3",
        "a.b.c",
        " 1.2.3",
        "1.2.3 ",
        "+1.2.3",
        "18446744073709551616.0.0",
    ] {
        assert_eq!(SemanticVersion::parse(bad), None, "{bad:?}");
    }
    assert_eq!(v.next(Level::None).unwrap().to_string(), "1.2.3");
    assert_eq!(v.next(Level::Patch).unwrap().to_string(), "1.2.4");
    assert_eq!(v.next(Level::Minor).unwrap().to_string(), "1.3.0");
    assert_eq!(v.next(Level::Major).unwrap().to_string(), "2.0.0");
    let top = SemanticVersion {
        major: u64::MAX,
        minor: 0,
        patch: 0,
    };
    assert_eq!(
        top.next(Level::Major),
        None,
        "overflow is refused, never wrapped"
    );
    assert_eq!(SemanticVersion::FIRST.to_string(), "1.0.0");
}

/// Seeded fuzz: random edits of the shop. A version compared with itself never changes; the result
/// is the same twice and in a fixed order; a removal is always major; and no stored value (the
/// canaries planted in descriptions, statements, labels and allowed values) ever appears.
#[test]
fn seeded_fuzz_classification_invariants() {
    use rand::{rngs::StdRng, Rng, SeedableRng};
    let mut rng = StdRng::seed_from_u64(0x000e_7001_u64);
    for round in 0..2000 {
        let base = shop();
        let mut new = base.clone();
        let mut removed = false;
        let canary = format!("zqcanary{round}");
        for _ in 0..rng.gen_range(1..5) {
            match rng.gen_range(0..10) {
                0 => {
                    new.classes.remove("Customer");
                    removed = true;
                }
                1 => new.metrics[0].description = Some(canary.clone()),
                2 => new.rules[0].statement = canary.clone(),
                3 => new.terms[0].label = canary.clone(),
                4 => {
                    if let ConstraintCheck::AllowedValues { values, .. } =
                        &mut new.constraints[0].check
                    {
                        values.push(canary.clone());
                    }
                }
                5 => {
                    new.terms[0].aliases.clear();
                    removed = true;
                }
                6 => class(&mut new, &format!("C{}", rng.gen_range(0..5)), &[]),
                7 => new.metrics[1].expression = MetricExpr::Metric(canary.clone()),
                8 => {
                    new.metrics.retain(|m| m.id != "aov");
                    removed = true;
                }
                _ => new.dimensions[0].name = canary.clone(),
            }
        }
        assert!(
            classify(&new, &new.clone()).changes.is_empty(),
            "round {round}"
        );
        let a = classify(&base, &new);
        assert_eq!(a, classify(&base, &new), "round {round}: deterministic");
        let order = |c: &[aikoql_kernel::knowledge::evolution::Change]| {
            c.iter()
                .map(|c| (c.section, c.element.clone()))
                .collect::<Vec<_>>()
        };
        let sections = [
            "namespace",
            "version",
            "origin",
            "classes",
            "property_defs",
            "relationships",
            "mappings",
            "terms",
            "metrics",
            "dimensions",
            "rules",
            "constraints",
        ];
        let pos = |s: &str| sections.iter().position(|x| *x == s).unwrap_or(usize::MAX);
        let mut by_section = a.changes.clone();
        by_section.sort_by(|x, y| (pos(x.section), &x.element).cmp(&(pos(y.section), &y.element)));
        assert_eq!(
            order(&a.changes),
            order(&by_section),
            "round {round}: fixed order"
        );
        if removed {
            assert_eq!(
                a.level,
                Some(Level::Major),
                "round {round}: a removal is major"
            );
        }
        let shown = format!(
            "{a:?} {:?}",
            a.diagnostics()
                .iter()
                .map(|d| d.to_string())
                .collect::<Vec<_>>()
        );
        assert!(
            !shown.contains(&canary),
            "round {round}: a stored value leaked: {shown}"
        );
    }
}
