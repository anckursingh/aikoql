//! Ontology evolution: the change between two versions is graded patch, minor or major by what a
//! reader of the old version would notice, and an unknown change is never graded below major.

mod ontology_shop;
use aikoql_kernel::knowledge::evolution::{classify, ChangeKind, Level, SemanticVersion};
use aikoql_kernel::knowledge::metric::AggFunc;
use aikoql_kernel::knowledge::ontology::AssertDef;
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
            "class renamed, the old name kept as a term",
            |d| renamed(d, Rename::default()),
            Level::Minor,
        ),
        (
            "class renamed, the new class drops a property",
            |d| {
                renamed(
                    d,
                    Rename {
                        drop_property: true,
                        ..Default::default()
                    },
                )
            },
            Level::Major,
        ),
        (
            "class renamed, a relationship left on the old name",
            |d| {
                renamed(
                    d,
                    Rename {
                        left_on_old: Some(Left::Relationship),
                        ..Default::default()
                    },
                )
            },
            Level::Major,
        ),
        (
            "class renamed without a term",
            |d| {
                renamed(
                    d,
                    Rename {
                        term: Term::None,
                        ..Default::default()
                    },
                )
            },
            Level::Major,
        ),
        (
            "class merged into an existing class",
            |d| {
                renamed(
                    d,
                    Rename {
                        term: Term::Existing,
                        ..Default::default()
                    },
                )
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
    // a source is mapped to Customer: a rename moves where queries find its data
    let base = mapped_shop();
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

/// What a rename of `Customer` to `Client` keeps the old name through.
#[derive(Clone, Copy, Default, PartialEq, Debug)]
enum Term {
    /// A term labelled `Customer`, meaning `Client`.
    #[default]
    Label,
    /// A term with another label and the alias `Customer`, meaning `Client`.
    Alias,
    /// No term: the old name stops resolving.
    None,
    /// `Customer` is folded into the existing `Order`, with a term `Customer` meaning `Order`.
    Existing,
}

/// A reference the rename leaves on the old name.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Left {
    Relationship,
    Dimension,
    Mapping,
    Assert,
}

#[derive(Clone, Copy, Default, Debug)]
struct Rename {
    term: Term,
    drop_property: bool,
    gain_property: bool,
    parent: bool,
    deprecated: bool,
    left_on_old: Option<Left>,
}

/// The shop with `Customer` renamed as `r` says, every reference written out by hand (never by the
/// substitution the classifier makes).
fn renamed(d: &mut OntologyDef, r: Rename) {
    let to = if r.term == Term::Existing {
        "Order"
    } else {
        "Client"
    };
    let mut props: Vec<String> = d.classes.remove("Customer").unwrap().properties;
    if r.drop_property {
        props.clear();
    }
    if r.gain_property {
        props.push("status".into());
    }
    if to == "Client" {
        d.classes.insert(
            "Client".into(),
            ClassDef {
                name: "Client".into(),
                parent: r.parent.then(|| "Order".into()),
                properties: props,
                ..Default::default()
            },
        );
    }
    let left = |l: Left| {
        if r.left_on_old == Some(l) {
            "Customer"
        } else {
            to
        }
    };
    for rel in d.relationships.values_mut() {
        rel.range = Some(left(Left::Relationship).into());
    }
    d.dimensions[0].property = pref(left(Left::Dimension), "region");
    for m in &mut d.mappings {
        if m.class == "Customer" {
            m.class = left(Left::Mapping).into();
        }
        for a in &mut m.asserts {
            if a.class == "Customer" {
                a.class = left(Left::Assert).into();
            }
        }
    }
    let (label, aliases) = match r.term {
        Term::Alias => ("Patron", vec![alias("Customer")]),
        _ => ("Customer", vec![]),
    };
    if r.term != Term::None {
        d.terms.push(TermDef {
            id: "customer".into(),
            label: label.into(),
            aliases,
            description: None,
            refers_to: SemanticRef::Class(to.into()),
            locale: None,
            domain: None,
            evidence_refs: vec![],
            status: if r.deprecated {
                DefinitionStatus::Deprecated
            } else {
                DefinitionStatus::Draft
            },
        });
    }
}

/// The shop with a source mapped to `Customer`.
fn mapped_shop() -> OntologyDef {
    let mut d = shop();
    let mut m = mapping("crm.customers", "Customer");
    m.property_map.insert("cust_region".into(), "region".into());
    m.asserts.push(AssertDef {
        class: "Customer".into(),
        key_column: "id".into(),
        properties: [("cust_region".to_string(), "region".to_string())].into(),
        rank: 10,
        ..Default::default()
    });
    d.mappings.push(m);
    d
}

/// A rename keeps the old class among the changes (so its readers are still found), graded minor,
/// with no compatibility diagnostic; the mapping moves with it.
#[test]
fn a_rename_with_a_term_is_minor_and_still_names_the_old_class() {
    let base = mapped_shop();
    let mut new = base.clone();
    renamed(&mut new, Rename::default());
    let e = classify(&base, &new);
    assert_eq!(e.level, Some(Level::Minor), "{e:?}");
    let got = changes(&base, &new);
    assert!(
        got.contains(&(
            "classes".into(),
            "Customer".into(),
            ChangeKind::Removed,
            Level::Minor
        )),
        "{got:?}"
    );
    assert!(
        got.contains(&(
            "mappings".into(),
            "crm.customers as Customer".into(),
            ChangeKind::Removed,
            Level::Minor
        )),
        "{got:?}"
    );
    assert!(e.diagnostics().is_empty(), "{:?}", e.diagnostics());
}

/// Once renamed, the term is what keeps the old name resolving: changing its label or dropping it
/// is major and reports the lost name.
#[test]
fn dropping_the_rename_term_loses_the_old_name() {
    let mut base = mapped_shop();
    renamed(&mut base, Rename::default());
    let codes = |new: &OntologyDef| -> (Option<Level>, Vec<String>) {
        let e = classify(&base, new);
        let codes = e
            .diagnostics()
            .iter()
            .map(|d| d.code().to_string())
            .collect();
        (e.level, codes)
    };
    let mut dropped = base.clone();
    dropped.terms.retain(|t| t.id != "customer");
    let mut relabelled = base.clone();
    relabelled.terms.last_mut().unwrap().label = "Patron".into();
    for new in [dropped, relabelled] {
        let (level, codes) = codes(&new);
        assert_eq!(level, Some(Level::Major));
        assert!(codes.contains(&"ONT-COMPAT-002".to_string()), "{codes:?}");
    }
}

/// Seeded fuzz: every combination of how a class is renamed, graded against a direct oracle (the
/// new class keeps every property and the parent, nothing is left on the old name, and a term
/// means the new class), with the old class always among the changes.
#[test]
fn seeded_fuzz_rename_grades() {
    use rand::{rngs::StdRng, Rng, SeedableRng};
    let mut rng = StdRng::seed_from_u64(0x0009_5e7a_u64);
    let terms = [Term::Label, Term::Alias, Term::None, Term::Existing];
    let lefts = [
        None,
        Some(Left::Relationship),
        Some(Left::Dimension),
        Some(Left::Mapping),
    ];
    let mut minor = 0;
    for round in 0..2000 {
        let r = Rename {
            term: terms[rng.gen_range(0..terms.len())],
            drop_property: rng.gen_bool(0.25),
            gain_property: rng.gen_bool(0.25),
            parent: rng.gen_bool(0.25),
            deprecated: rng.gen_bool(0.5),
            left_on_old: lefts[rng.gen_range(0..lefts.len())],
        };
        let base = mapped_shop();
        let mut new = base.clone();
        renamed(&mut new, r);
        let unrelated = rng.gen_bool(0.3);
        if unrelated {
            class(&mut new, "Invoice", &[]);
        }
        let breaks = matches!(r.term, Term::None | Term::Existing)
            || r.drop_property
            || r.parent
            || r.left_on_old.is_some();
        let want = if breaks { Level::Major } else { Level::Minor };
        let e = classify(&base, &new);
        assert_eq!(e.level, Some(want), "round {round}: {r:?}: {e:?}");
        minor += usize::from(!breaks);
        assert!(
            e.changes
                .iter()
                .any(|c| c.section == "classes" && c.element == "Customer"),
            "round {round}: the old class is not among the changes"
        );
        assert_eq!(e, classify(&base, &new), "round {round}: deterministic");
    }
    assert!(minor >= 100, "only {minor} rounds were clean renames");
}

/// A class renamed to the text of a term that meant it: the term goes, the new class name takes
/// its place, and no query breaks.
#[test]
fn a_rename_onto_its_own_term_is_minor() {
    let mut base = mapped_shop();
    base.terms.push(TermDef {
        id: "client".into(),
        label: "Client".into(),
        aliases: vec![alias("Kunde")],
        description: None,
        refers_to: SemanticRef::Class("Customer".into()),
        locale: None,
        domain: None,
        evidence_refs: vec![],
        status: DefinitionStatus::Approved,
    });
    let mut new = base.clone();
    renamed(&mut new, Rename::default());
    let client = new.terms.iter().position(|t| t.id == "client").unwrap();
    let kept = new.terms.remove(client);
    assert_eq!(
        level(&base, &new),
        Some(Level::Major),
        "the alias Kunde went"
    );
    let mut kunde = new.clone();
    kunde.terms.last_mut().unwrap().aliases.push(alias("Kunde"));
    let e = classify(&base, &kunde);
    assert_eq!(e.level, Some(Level::Minor), "{e:?}");
    assert!(e.diagnostics().is_empty());
    // keeping the term, now naming the class by its own name, is minor too
    let mut both = new.clone();
    let mut kept = kept;
    kept.refers_to = SemanticRef::Class("Client".into());
    both.terms.push(kept);
    assert_eq!(level(&base, &both), Some(Level::Minor));
}

/// A class no source is mapped to stores its objects under its own name: renamed, its old name
/// would resolve to a type that holds none of them, so the rename stays major.
#[test]
fn renaming_an_unmapped_class_is_major() {
    let base = shop();
    let mut new = base.clone();
    renamed(&mut new, Rename::default());
    let e = classify(&base, &new);
    assert_eq!(e.level, Some(Level::Major), "{e:?}");
    assert!(e.diagnostics().iter().any(|d| d.code() == "ONT-COMPAT-001"));
}

/// A small ontology of mapped classes with no other references, for evolution cases.
fn mapped(classes: &[&str]) -> OntologyDef {
    let mut d = OntologyDef {
        namespace: "evo".into(),
        version: "1".into(),
        ..Default::default()
    };
    for c in classes {
        class(&mut d, c, &[("code", "Text")]);
        let mut m = mapping(&format!("src_{}", c.to_lowercase()), c);
        m.physical_type = format!("t_{}", c.to_lowercase());
        m.property_map.insert("c".into(), "code".into());
        d.mappings.push(m);
    }
    d
}

fn rename_term(id: &str, from: &str, to: &str, status: DefinitionStatus) -> TermDef {
    TermDef {
        id: id.into(),
        label: from.into(),
        aliases: vec![],
        description: None,
        refers_to: SemanticRef::Class(to.into()),
        locale: None,
        domain: None,
        evidence_refs: vec![],
        status,
    }
}

/// `d` with mapped class `from` renamed to `to` and a deprecated term keeping `from`.
fn rename_mapped(d: &mut OntologyDef, from: &str, to: &str) {
    let c = d.classes.remove(from).unwrap();
    d.classes.insert(
        to.into(),
        ClassDef {
            name: to.into(),
            ..c
        },
    );
    for m in &mut d.mappings {
        if m.class == from {
            m.class = to.into();
        }
    }
    d.terms.push(rename_term(
        &from.to_lowercase(),
        from,
        to,
        DefinitionStatus::Deprecated,
    ));
}

/// Several renames in one version, and what follows one, each graded by what a reader of the old
/// version would notice.
#[test]
fn rename_evolution_cases() {
    let base = mapped(&["Alpha", "Beta", "Gamma"]);
    // two classes renamed at once: both old names still resolve
    let mut both = base.clone();
    rename_mapped(&mut both, "Alpha", "Ant");
    rename_mapped(&mut both, "Beta", "Bee");
    assert_eq!(level(&base, &both), Some(Level::Minor));

    // two old classes onto one new class: neither is a rename (rows of two types merge)
    let mut onto_one = base.clone();
    onto_one.classes.remove("Alpha");
    onto_one.classes.remove("Beta");
    class(&mut onto_one, "Merged", &[("code", "Text")]);
    for m in &mut onto_one.mappings {
        if m.class == "Alpha" || m.class == "Beta" {
            m.class = "Merged".into();
        }
    }
    onto_one.terms.push(rename_term(
        "a",
        "Alpha",
        "Merged",
        DefinitionStatus::Deprecated,
    ));
    onto_one.terms.push(rename_term(
        "b",
        "Beta",
        "Merged",
        DefinitionStatus::Deprecated,
    ));
    assert_eq!(level(&base, &onto_one), Some(Level::Major));

    // a rename that also changes how the source is read: the mapping change is major
    let mut remapped = base.clone();
    rename_mapped(&mut remapped, "Alpha", "Ant");
    remapped.mappings[0]
        .property_map
        .insert("c2".into(), "code".into());
    assert_eq!(level(&base, &remapped), Some(Level::Major));

    // after a rename: the deprecated term approved again changes nothing a reader sees
    let mut renamed_once = base.clone();
    rename_mapped(&mut renamed_once, "Alpha", "Ant");
    let mut approved = renamed_once.clone();
    approved.terms[0].status = DefinitionStatus::Approved;
    assert_eq!(level(&renamed_once, &approved), Some(Level::Patch));
    // and dropping it loses the old name
    let mut dropped = renamed_once.clone();
    dropped.terms.clear();
    assert_eq!(level(&renamed_once, &dropped), Some(Level::Major));
}

/// A canonical name read from a different column is a change in what a reader gets: adding a
/// column that sorts before the one a canonical name was read from (it would take the name) is
/// major, as is any property_map change.
#[test]
fn a_column_taking_a_canonical_name_is_major() {
    let base = mapped(&["Alpha"]);
    let mut earlier = base.clone();
    earlier.mappings[0]
        .property_map
        .insert("a_code".into(), "code".into());
    assert_eq!(level(&base, &earlier), Some(Level::Major));
}

/// Every text value anywhere in `v`, so a reference can be moved to another real target.
fn texts(v: &Value, out: &mut std::collections::BTreeSet<String>) {
    match v {
        Value::Text(t) => {
            out.insert(t.clone());
        }
        Value::List(l) => l.iter().for_each(|x| texts(x, out)),
        Value::Map(m) => m.values().for_each(|x| texts(x, out)),
        _ => {}
    }
}

/// Values of the same shape as `v` with one leaf changed: text to another word the ontology or
/// its enums use (or grown), a number stepped, a flag flipped, a list shortened.
fn perturbations(v: &Value, words: &std::collections::BTreeSet<String>) -> Vec<Value> {
    match v {
        Value::Text(t) => words
            .iter()
            .filter(|w| *w != t)
            .cloned()
            .chain([format!("{t}x")])
            .map(Value::Text)
            .collect(),
        Value::Int(i) => vec![Value::Int(i.wrapping_add(1))],
        Value::Float(f) => vec![Value::Float(f + 1.0)],
        Value::Bool(b) => vec![Value::Bool(!b)],
        Value::List(l) => {
            let mut out = vec![];
            if !l.is_empty() {
                out.push(Value::List(l[..l.len() - 1].to_vec()));
            }
            for (i, x) in l.iter().enumerate() {
                for p in perturbations(x, words) {
                    let mut l = l.clone();
                    l[i] = p;
                    out.push(Value::List(l));
                }
            }
            out
        }
        Value::Map(m) => {
            let mut out = vec![];
            for (k, x) in m {
                for p in perturbations(x, words) {
                    let mut m = m.clone();
                    m.insert(k.clone(), p);
                    out.push(Value::Map(m));
                }
            }
            out
        }
        _ => vec![],
    }
}

/// Completeness: every field the encoder writes, in every section, changed on its own to any
/// value the decoder accepts, gets the grade this table gives it, and a field the table does not
/// name grades major. A new field therefore cannot grade patch by being left out of the
/// classifier.
#[test]
fn every_stored_field_has_its_grade() {
    let base = mapped_shop();
    let map = base.to_property_map();
    let mut words = std::collections::BTreeSet::new();
    texts(&Value::Map(map.clone()), &mut words);
    for w in [
        "deprecated",
        "active",
        "draft",
        "additive",
        "non_additive",
        "derived",
        "null",
        "zero",
        "error",
        "warning",
        "sum",
        "count",
        "avg",
        "min",
        "max",
    ] {
        words.insert(w.to_string());
    }
    let expected = |section: &str, key: &str, now: &Value| -> Level {
        match key {
            "description" | "evidence_refs" | "certification" => Level::Patch,
            "label" => Level::Patch,
            "name" if matches!(section, "metrics" | "dimensions" | "rules") => Level::Patch,
            "status" => match now {
                Value::Text(t) if t == "deprecated" => Level::Minor,
                _ => Level::Patch,
            },
            "required" if section == "property_defs" => match now {
                Value::Bool(false) => Level::Minor,
                _ => Level::Major,
            },
            _ => Level::Major,
        }
    };
    let mut checked = std::collections::BTreeSet::new();
    let mut tried = std::collections::BTreeSet::new();
    for (section, v) in &map {
        let Value::List(items) = v else { continue };
        for (i, item) in items.iter().enumerate() {
            let Value::Map(fields) = item else { continue };
            for (key, value) in fields {
                tried.insert(format!("{section}.{key}"));
                for now in perturbations(value, &words) {
                    let mut m = map.clone();
                    let Some(Value::List(l)) = m.get_mut(section) else {
                        unreachable!()
                    };
                    let Value::Map(f) = &mut l[i] else {
                        unreachable!()
                    };
                    f.insert(key.clone(), now.clone());
                    let Ok(new) = OntologyDef::from_property_map(&m) else {
                        continue;
                    };
                    if new == base {
                        continue;
                    }
                    let class_term = matches!(fields.get("refers_to"),
                        Some(Value::Map(r)) if r.get("kind") == Some(&Value::Text("class".into())));
                    let want = match (section.as_str(), key.as_str()) {
                        // a class term's label names its class in queries
                        ("terms", "label") if class_term => Some(Level::Major),
                        _ => Some(expected(section, key, &now)),
                    };
                    assert_eq!(
                        level(&base, &new),
                        want,
                        "{section}[{i}].{key}: {value:?} -> {now:?}"
                    );
                    checked.insert(format!("{section}.{key}"));
                }
            }
        }
    }
    // an identity key changed is an element removed and another added (the table above) and
    // breaks what refers to it; a dimension's property has no other valid target in this
    // fixture. Every other field was graded here.
    let missed: Vec<_> = tried.difference(&checked).map(String::as_str).collect();
    assert_eq!(
        missed,
        [
            "classes.name",
            "constraints.id",
            "dimensions.id",
            "dimensions.property",
            "property_defs.name"
        ]
    );
    for section in [
        "classes",
        "property_defs",
        "relationships",
        "mappings",
        "terms",
        "metrics",
        "dimensions",
        "rules",
        "constraints",
    ] {
        assert!(
            checked
                .iter()
                .any(|c| c.starts_with(&format!("{section}."))),
            "{section} not exercised: {checked:?}"
        );
    }
}
