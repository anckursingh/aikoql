//! A query over an ontology class: each mapped source gets a plan in its own physical names,
//! wherever a name appears, and a class may be named through a term.

use aikoql_compiler::resolve::{compile_semantic, MappingUsed, SemanticCompile};
use aikoql_kernel::ir::{IrOp, Predicate};
use aikoql_kernel::knowledge::definitions::{DefinitionStatus, SemanticRef, TermAlias, TermDef};
use aikoql_kernel::knowledge::ontology::{
    ClassDef, MappingEntry, OntologyDef, OntologyIdentity, OntologyRegistry, PropertyDef,
};
use aikoql_kernel::lifecycle::schema::SchemaRegistry;
use aikoql_kernel::KOID;
use std::collections::BTreeMap;

fn mapping(physical_type: &str, map: &[(&str, &str)]) -> MappingEntry {
    MappingEntry {
        source: "kernel".into(),
        physical_type: physical_type.into(),
        class: "Customer".into(),
        property_map: map
            .iter()
            .map(|(p, c)| (p.to_string(), c.to_string()))
            .collect(),
        ..Default::default()
    }
}

/// Customer in two sources (crm and shop) with different column names; crm has two columns
/// that both claim `email`. "Client" is a term for Customer.
fn ontology() -> OntologyDef {
    let mut def = OntologyDef {
        namespace: "test".into(),
        version: "1".into(),
        ..Default::default()
    };
    let props = ["key", "email", "name"];
    def.classes.insert(
        "Customer".into(),
        ClassDef {
            name: "Customer".into(),
            properties: props.iter().map(|p| p.to_string()).collect(),
            ..Default::default()
        },
    );
    def.classes.insert(
        "Order".into(),
        ClassDef {
            name: "Order".into(),
            ..Default::default()
        },
    );
    def.classes.insert(
        "Unmapped".into(),
        ClassDef {
            name: "Unmapped".into(),
            ..Default::default()
        },
    );
    for p in props {
        def.property_defs.insert(
            p.into(),
            PropertyDef {
                name: p.into(),
                value_type: "Text".into(),
                nullable: true,
                ..Default::default()
            },
        );
    }
    def.mappings = vec![
        mapping(
            "crm_customers",
            &[
                ("cust_id", "key"),
                ("email_address", "email"),
                ("email_old", "email"),
                ("full_name", "name"),
            ],
        ),
        mapping(
            "shop_clients",
            &[("client_no", "key"), ("mail", "email"), ("name", "name")],
        ),
        MappingEntry {
            class: "Order".into(),
            ..mapping("crm_orders", &[])
        },
    ];
    def.terms.push(TermDef {
        id: "client".into(),
        label: "Client".into(),
        aliases: vec![TermAlias {
            text: "Kunde".into(),
            ..Default::default()
        }],
        description: None,
        refers_to: SemanticRef::Class("Customer".into()),
        locale: None,
        domain: None,
        evidence_refs: vec![],
        status: DefinitionStatus::Approved,
    });
    def
}

fn compile(query: &str) -> Result<SemanticCompile, String> {
    compile_with(query, &OntologyRegistry::new(ontology()).unwrap())
}

fn compile_with(query: &str, ont: &OntologyRegistry) -> Result<SemanticCompile, String> {
    compile_semantic(
        query,
        "alice",
        &["viewer".to_string()],
        Some("acme"),
        &SchemaRegistry::new(),
        ont,
    )
}

/// The ops of each plan, in mapping order.
fn ops(c: &SemanticCompile) -> Vec<Vec<IrOp>> {
    c.plans.iter().map(|p| p.plan.operators.clone()).collect()
}

fn filter_names(op: &IrOp) -> Vec<String> {
    fn walk(p: &Predicate, out: &mut Vec<String>) {
        match p {
            Predicate::Cmp { property, .. } => out.push(property.clone()),
            Predicate::And(a, b) | Predicate::Or(a, b) => {
                walk(a, out);
                walk(b, out);
            }
        }
    }
    let mut out = vec![];
    if let IrOp::Filter { predicates } = op {
        predicates.iter().for_each(|p| walk(p, &mut out));
    }
    out
}

/// Every op of kind `pick` in each plan, mapped to the names it carries.
fn names_in(c: &SemanticCompile, pick: fn(&IrOp) -> Option<Vec<String>>) -> Vec<Vec<String>> {
    ops(c)
        .iter()
        .map(|plan| plan.iter().filter_map(pick).flatten().collect())
        .collect()
}

#[test]
fn each_plan_reports_the_mapping_it_reads() {
    let c = compile("MATCH Customer RETURN *").unwrap();
    assert_eq!(c.class.as_deref(), Some("Customer"));
    let used: Vec<&MappingUsed> = c
        .plans
        .iter()
        .map(|p| p.mapping.as_ref().unwrap())
        .collect();
    assert_eq!(used[0].physical_type, "crm_customers");
    assert_eq!(used[1].physical_type, "shop_clients");
    assert!(used
        .iter()
        .all(|m| m.class == "Customer" && m.source == "kernel"));
    // two columns claim `email` in crm: the lexicographically first is read
    let crm: BTreeMap<&str, &str> = used[0]
        .physical_of
        .iter()
        .map(|(c, p)| (c.as_str(), p.as_str()))
        .collect();
    assert_eq!(
        crm,
        BTreeMap::from([
            ("email", "email_address"),
            ("key", "cust_id"),
            ("name", "full_name")
        ])
    );
}

#[test]
fn filter_names_are_physical() {
    let c = compile("MATCH Customer WHERE email == \"a\" AND name == \"b\" RETURN *").unwrap();
    let got = names_in(&c, |op| Some(filter_names(op)).filter(|v| !v.is_empty()));
    assert_eq!(
        got,
        vec![
            vec!["email_address".to_string(), "full_name".into()],
            vec!["mail".into(), "name".into()]
        ]
    );
}

#[test]
fn sort_names_are_physical() {
    let c = compile("MATCH Customer ORDER BY name DESC LIMIT 2 RETURN *").unwrap();
    let got = names_in(&c, |op| match op {
        IrOp::Sort { keys } => Some(keys.iter().map(|k| k.field.clone()).collect()),
        _ => None,
    });
    assert_eq!(
        got,
        vec![vec!["full_name".to_string()], vec!["name".into()]]
    );
}

#[test]
fn projected_names_are_physical() {
    let c = compile("MATCH Customer RETURN email, name").unwrap();
    let got = names_in(&c, |op| match op {
        IrOp::Project { fields } => Some(fields.clone()),
        _ => None,
    });
    assert_eq!(
        got,
        vec![
            vec!["email_address".to_string(), "full_name".into()],
            vec!["mail".into(), "name".into()]
        ]
    );
}

#[test]
fn grouped_names_are_physical() {
    // grouping needs one source: each of crm and shop alone
    let one = |keep: &str| {
        let mut def = ontology();
        def.mappings
            .retain(|m| m.class != "Customer" || m.physical_type == keep);
        let ont = OntologyRegistry::new(def).unwrap();
        compile_with("MATCH Customer GROUP BY name, COUNT(email) RETURN *", &ont).unwrap()
    };
    let (crm, shop) = (one("crm_customers"), one("shop_clients"));
    let mut c = crm.clone();
    c.plans.extend(shop.plans);
    let got = names_in(&c, |op| match op {
        IrOp::Aggregate { keys, aggs } => Some(
            keys.iter()
                .cloned()
                .chain(aggs.iter().filter_map(|a| a.field.clone()))
                .collect(),
        ),
        _ => None,
    });
    assert_eq!(
        got,
        vec![
            vec!["full_name".to_string(), "email_address".into()],
            vec!["name".into(), "mail".into()]
        ]
    );
}

#[test]
fn the_left_join_key_is_physical() {
    let c = compile("MATCH Customer JOIN crm_orders ON key == buyer RETURN *").unwrap();
    let got = names_in(&c, |op| match op {
        IrOp::Join { on_left, .. } => Some(vec![on_left.clone()]),
        _ => None,
    });
    assert_eq!(
        got,
        vec![vec!["cust_id".to_string()], vec!["client_no".into()]]
    );
}

/// A name the mapping does not know passes through as written.
#[test]
fn an_unmapped_name_passes_through() {
    let c = compile("MATCH Customer WHERE region == \"eu\" RETURN *").unwrap();
    let got = names_in(&c, |op| Some(filter_names(op)).filter(|v| !v.is_empty()));
    assert_eq!(got, vec![vec!["region".to_string()], vec!["region".into()]]);
}

/// A term's label or alias compiles exactly as the class, and says which class it meant.
#[test]
fn a_term_compiles_like_its_class() {
    let direct = compile("MATCH Customer WHERE email == \"a\" RETURN *").unwrap();
    for name in ["Client", "Kunde"] {
        let via = compile(&format!("MATCH {name} WHERE email == \"a\" RETURN *")).unwrap();
        assert_eq!(ops(&via), ops(&direct), "{name}");
        assert_eq!(via.class.as_deref(), Some("Customer"));
        assert_eq!(via.warnings.len(), 1, "{name}");
        let w = &via.warnings[0];
        assert_eq!(w.code, "AIKOQL1050");
        assert!(
            w.message.contains(name) && w.message.contains("Customer"),
            "{}",
            w.message
        );
    }
    assert!(direct.warnings.is_empty());
    // a name no class or term carries is still unknown
    let err = compile("MATCH Klient RETURN *").unwrap_err();
    assert!(err.starts_with("AIKOQL1030"), "{err}");
}

/// A physical type, or a class with no mappings, compiles exactly as written.
#[test]
fn a_physical_type_compiles_as_written() {
    for q in [
        "MATCH crm_customers WHERE email == \"a\" RETURN *",
        "MATCH Unmapped RETURN *",
    ] {
        let c = compile(q).unwrap();
        assert_eq!(c.plans.len(), 1, "{q}");
        assert!(c.plans[0].mapping.is_none(), "{q}");
        let plain = aikoql_compiler::parser::compile_scoped(
            q,
            "alice",
            &["viewer".to_string()],
            Some("acme"),
        )
        .unwrap();
        assert_eq!(c.plans[0].plan.operators, plain.operators, "{q}");
    }
}

#[test]
fn the_compile_names_the_ontology_version() {
    let id = OntologyIdentity {
        koid: KOID::from_hex("00000000271000000099000000c0ffee").unwrap(),
        version: 7,
        semantic_version: Some("2.1.0".into()),
    };
    let ont = OntologyRegistry::new(ontology())
        .unwrap()
        .with_identity(id.clone());
    assert_eq!(
        compile_with("MATCH Customer RETURN *", &ont)
            .unwrap()
            .ontology,
        Some(id)
    );
    assert_eq!(compile("MATCH Customer RETURN *").unwrap().ontology, None);
}

fn limit_of(ops: &[IrOp]) -> Option<(usize, usize)> {
    ops.iter().find_map(|op| match op {
        IrOp::Limit { limit, offset } => Some((*limit, *offset)),
        _ => None,
    })
}

/// Over several sources, ORDER BY and LIMIT/OFFSET apply once to the merged rows: each source
/// returns at most offset + limit rows in order, and the merge says what to apply after.
#[test]
fn several_sources_share_one_order_and_limit() {
    let c = compile("MATCH Customer ORDER BY name DESC LIMIT 2 OFFSET 1 RETURN *").unwrap();
    for plan in ops(&c) {
        assert_eq!(limit_of(&plan), Some((3, 0)));
    }
    let merge = c.merge.expect("a merge over two sources");
    assert_eq!(merge.offset, 1);
    assert_eq!(merge.limit, Some(2));
    let keys: Vec<(String, bool)> = merge
        .order
        .iter()
        .map(|k| (k.field.clone(), k.desc))
        .collect();
    assert_eq!(keys, vec![("name".to_string(), true)], "canonical names");
    // ORDER BY alone still merges in order; a plain scan of several sources needs no merge
    let c = compile("MATCH Customer ORDER BY name RETURN *").unwrap();
    assert!(c
        .merge
        .as_ref()
        .is_some_and(|m| m.limit.is_none() && m.offset == 0));
    assert!(compile("MATCH Customer RETURN *").unwrap().merge.is_none());
}

/// One source keeps its LIMIT as written, and needs no merge.
#[test]
fn one_source_keeps_its_limit() {
    for q in [
        "MATCH Order ORDER BY number LIMIT 2 OFFSET 1 RETURN *",
        "MATCH crm_customers ORDER BY full_name LIMIT 2 OFFSET 1 RETURN *",
    ] {
        let c = compile(q).unwrap();
        assert_eq!(limit_of(&ops(&c)[0]), Some((2, 1)), "{q}");
        assert!(c.merge.is_none(), "{q}");
    }
}

/// Grouping over several sources would give one group per source; it is refused until metrics
/// are planned. Over one source it compiles.
#[test]
fn aggregates_over_several_sources_are_refused() {
    for q in [
        "MATCH Customer GROUP BY name, COUNT(*) RETURN *",
        "MATCH Client GROUP BY COUNT(*) RETURN *",
    ] {
        let err = compile(q).unwrap_err();
        assert!(err.starts_with("AIKOQL1036"), "{q}: {err}");
        assert!(err.contains("Customer") && err.contains('2'), "{err}");
    }
    compile("MATCH Order GROUP BY COUNT(*) RETURN *").unwrap();
    compile("MATCH crm_customers GROUP BY COUNT(*) RETURN *").unwrap();
}

fn row(cols: &[(&str, &str)]) -> aikoql_kernel::PropertyMap {
    cols.iter()
        .map(|(k, v)| (k.to_string(), aikoql_kernel::Value::Text(v.to_string())))
        .collect()
}

fn crm() -> MappingUsed {
    compile("MATCH Customer RETURN *").unwrap().plans[0]
        .mapping
        .clone()
        .unwrap()
}

/// A source row in canonical names: each mapped column under its class property; a column that
/// lost the canonical name to another, or that no mapping names, keeps its physical name.
#[test]
fn a_row_reads_in_canonical_names() {
    let p = crm().project(&row(&[
        ("cust_id", "c1"),
        ("email_address", "ann@crm.io"),
        ("email_old", "ann@old.io"),
        ("full_name", "Ann"),
        ("region", "eu"),
    ]));
    assert_eq!(
        p.properties,
        row(&[
            ("key", "c1"),
            ("email", "ann@crm.io"),
            ("email_old", "ann@old.io"),
            ("name", "Ann"),
            ("region", "eu"),
        ])
    );
    assert!(p.shadowed.is_empty());
}

/// A physical column named like a canonical property another column carries is never dropped:
/// it is kept apart, under its own name, in every row of that source.
#[test]
fn a_column_a_canonical_name_shadows_is_kept_apart() {
    let p = crm().project(&row(&[
        ("full_name", "Ann"),
        ("name", "legacy"),
        ("key", "k-raw"),
    ]));
    assert_eq!(p.properties, row(&[("name", "Ann")]));
    assert_eq!(p.shadowed, row(&[("key", "k-raw"), ("name", "legacy")]));
    // a column that IS its own canonical name is not shadowed
    let shop = compile("MATCH Customer RETURN *").unwrap().plans[1]
        .mapping
        .clone()
        .unwrap();
    let p = shop.project(&row(&[("name", "Di"), ("mail", "di@shop.io")]));
    assert_eq!(
        p.properties,
        row(&[("email", "di@shop.io"), ("name", "Di")])
    );
    assert!(p.shadowed.is_empty());
}

/// Seeded fuzz: projection never loses or invents a value. Every input value appears exactly
/// once across the two maps, and no name appears in both.
#[test]
fn projection_keeps_every_value() {
    let names = [
        "cust_id",
        "email_address",
        "email_old",
        "full_name",
        "name",
        "key",
        "email",
        "region",
    ];
    let m = crm();
    let mut seed: u64 = 0x5EED_0904;
    for round in 0..2_000 {
        let mut input = aikoql_kernel::PropertyMap::new();
        for (i, n) in names.iter().enumerate() {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            if seed.is_multiple_of(2) {
                input.insert(n.to_string(), aikoql_kernel::Value::Int(i as i64));
            }
        }
        let p = m.project(&input);
        let mut got: Vec<&aikoql_kernel::Value> =
            p.properties.values().chain(p.shadowed.values()).collect();
        let mut want: Vec<&aikoql_kernel::Value> = input.values().collect();
        got.sort_by_key(|v| format!("{v:?}"));
        want.sort_by_key(|v| format!("{v:?}"));
        assert_eq!(got, want, "round {round}: {input:?}");
        // a name means one thing per source: a column named like a canonical property it does
        // not carry is always kept apart, whether or not that property is in the row
        for k in input.keys() {
            let canonical_elsewhere = m.physical_of.get(k).is_some_and(|p| p != k);
            assert_eq!(
                p.shadowed.contains_key(k),
                canonical_elsewhere,
                "round {round}: {k}"
            );
        }
    }
}

/// A class (or its term) on the right of JOIN reads every source mapped to it, each on its own
/// column; the plan reports those mappings.
#[test]
fn a_class_on_the_right_joins_every_source() {
    for q in [
        "MATCH crm_orders JOIN Customer ON buyer == key RETURN *",
        "MATCH crm_orders LEFT JOIN Client ON buyer == key RETURN *",
    ] {
        let c = compile(q).unwrap();
        assert_eq!(c.plans.len(), 1, "{q}");
        let join = c.plans[0]
            .plan
            .operators
            .iter()
            .find_map(|op| match op {
                IrOp::Join {
                    right_type,
                    on_right,
                    also,
                    ..
                } => Some((
                    right_type.clone(),
                    on_right.clone(),
                    also.iter()
                        .map(|s| (s.right_type.clone(), s.on_right.clone()))
                        .collect::<Vec<_>>(),
                )),
                _ => None,
            })
            .unwrap();
        assert_eq!(
            join,
            (
                "crm_customers".to_string(),
                "cust_id".to_string(),
                vec![("shop_clients".to_string(), "client_no".to_string())]
            ),
            "{q}"
        );
        let joined: Vec<&str> = c.plans[0]
            .joined
            .iter()
            .map(|m| m.physical_type.as_str())
            .collect();
        assert_eq!(joined, vec!["crm_customers", "shop_clients"], "{q}");
    }
    // a term on the right warns as one on the left does
    let c = compile("MATCH crm_orders JOIN Client ON buyer == key RETURN *").unwrap();
    assert_eq!(c.warnings.len(), 1);
    // a physical type on the right joins as written
    let c = compile("MATCH crm_orders JOIN crm_customers ON buyer == cust_id RETURN *").unwrap();
    assert!(c.plans[0].joined.is_empty());
}

/// A class on both sides: one plan per left source, each joined to every right source.
#[test]
fn a_class_on_both_sides() {
    let c = compile("MATCH Customer JOIN Customer ON key == key RETURN *").unwrap();
    assert_eq!(c.plans.len(), 2);
    for (p, on_left) in c.plans.iter().zip(["cust_id", "client_no"]) {
        let ok = p.plan.operators.iter().any(|op| {
            matches!(op, IrOp::Join { on_left: l, on_right: r, also, .. }
                if l == on_left && r == "cust_id" && also.len() == 1 && also[0].on_right == "client_no")
        });
        assert!(ok, "{:?}", p.plan.operators);
        assert_eq!(p.joined.len(), 2);
    }
}

/// One physical type mapped to a class twice (two sources naming it, equal otherwise, the only
/// duplicate a save accepts) holds one set of rows: it is read once, through its first mapping, on
/// either side of a JOIN.
#[test]
fn a_physical_type_mapped_twice_is_read_once() {
    let mut def = ontology();
    let twin = def
        .mappings
        .iter()
        .find(|m| m.physical_type == "shop_clients")
        .unwrap()
        .clone();
    def.mappings.push(MappingEntry {
        source: "replica".into(),
        ..twin
    });
    let ont = OntologyRegistry::new(def).unwrap();
    let c = compile_with("MATCH Customer RETURN *", &ont).unwrap();
    let read: Vec<(&str, &str)> = c
        .plans
        .iter()
        .map(|p| {
            let m = p.mapping.as_ref().unwrap();
            (m.physical_type.as_str(), m.source.as_str())
        })
        .collect();
    assert_eq!(
        read,
        [("crm_customers", "kernel"), ("shop_clients", "kernel")]
    );
    let j = compile_with("MATCH Order JOIN Customer ON number == key RETURN *", &ont).unwrap();
    let joined: Vec<&str> = j.plans[0]
        .joined
        .iter()
        .map(|m| m.physical_type.as_str())
        .collect();
    assert_eq!(joined, ["crm_customers", "shop_clients"]);
}
