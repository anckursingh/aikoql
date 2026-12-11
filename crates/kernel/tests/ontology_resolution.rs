//! A query names a class by its name or by a term that means it; the registry says which
//! published ontology version it resolves against.

mod ontology_shop;
use aikoql_kernel::knowledge::ontology::{ClassName, OntologyIdentity};
use aikoql_kernel::*;
use ontology_shop::*;

fn term(id: &str, label: &str, aliases: &[&str], class: &str) -> TermDef {
    TermDef {
        id: id.into(),
        label: label.into(),
        aliases: aliases
            .iter()
            .map(|a| TermAlias {
                text: (*a).into(),
                ..Default::default()
            })
            .collect(),
        description: None,
        refers_to: SemanticRef::Class(class.into()),
        locale: None,
        domain: None,
        evidence_refs: vec![],
        status: DefinitionStatus::Draft,
    }
}

fn registry(def: OntologyDef) -> OntologyRegistry {
    OntologyRegistry::new(def).unwrap()
}

fn resolved(r: &OntologyRegistry, name: &str) -> Option<(String, Option<String>)> {
    r.resolve_class_name(name)
        .map(|c| (c.class.to_string(), c.term.map(String::from)))
}

fn struct_009(def: &OntologyDef) -> Vec<Option<usize>> {
    found(def)
        .into_iter()
        .filter(|(code, section, _)| code == "ONT-STRUCT-009" && section == "terms")
        .map(|(_, _, i)| i)
        .collect()
}

#[test]
fn a_term_names_its_class() {
    let mut def = shop();
    def.terms
        .push(term("client", "Client", &["Kunde"], "Customer"));
    assert!(struct_009(&def).is_empty(), "{:?}", found(&def));
    let r = registry(def);
    let via = Some(("Customer".to_string(), Some("client".to_string())));
    assert_eq!(resolved(&r, "Client"), via);
    assert_eq!(resolved(&r, "Kunde"), via);
    assert_eq!(resolved(&r, "Customer"), Some(("Customer".into(), None)));
    // exact text only, and a term for a metric never names a class
    assert_eq!(resolved(&r, "client"), None);
    assert_eq!(resolved(&r, "Turnover"), None);
    assert_eq!(resolved(&r, "Nope"), None);
}

/// A class's own name always means that class. A term may repeat its own class's name, but a
/// term whose text is another class's name is refused, at save and by the registry.
#[test]
fn a_class_name_always_wins_over_a_term() {
    let mut def = shop();
    def.terms.push(term("self", "Customer", &[], "Customer"));
    assert!(struct_009(&def).is_empty());
    let r = registry(def.clone());
    assert_eq!(resolved(&r, "Customer"), Some(("Customer".into(), None)));
    def.terms.push(term("odd", "Order", &[], "Customer"));
    assert_eq!(struct_009(&def), vec![Some(2)]);
    let err = OntologyRegistry::new(def).expect_err("refused");
    assert!(err.contains("ONT-STRUCT-009"), "{err}");
}

/// One text naming two classes is ambiguous: refused at save and by the registry. Two terms
/// naming one class by one text are fine; the first one is the term reported.
#[test]
fn one_text_naming_two_classes_is_refused() {
    let mut def = shop();
    def.terms.push(term("a", "Account", &["Kunde"], "Customer"));
    def.terms.push(term("c", "Patron", &["Kunde"], "Customer"));
    let r = registry(def.clone());
    assert_eq!(
        resolved(&r, "Kunde"),
        Some(("Customer".into(), Some("a".into())))
    );
    def.terms.push(term("b", "Purchase", &["Account"], "Order"));
    assert_eq!(struct_009(&def), vec![Some(3)]);
    assert!(OntologyRegistry::new(def).is_err());
}

#[test]
fn the_registry_names_the_version_it_was_built_from() {
    assert!(OntologyRegistry::empty().identity().is_none());
    let id = OntologyIdentity {
        koid: KOID::from_hex("00000000271000000099000000c0ffee").unwrap(),
        version: 3,
        semantic_version: Some("1.2.0".into()),
    };
    let r = registry(shop()).with_identity(id.clone());
    assert_eq!(r.identity(), Some(&id));
}

/// Seeded fuzz: resolution matches a brute-force oracle, never depends on the order of the
/// terms, and the save refuses exactly the definitions with an ambiguous or clashing text.
#[test]
fn class_resolution_matches_the_oracle() {
    let classes = ["Customer", "Order"];
    let texts = ["Customer", "Order", "Client", "Buyer", "Account", "Sale"];
    let mut seed: u64 = 0x5EED_0909;
    let mut next = |n: usize| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        (seed % n as u64) as usize
    };
    let mut accepted = 0;
    for round in 0..2_000 {
        let mut def = shop();
        let n = next(5);
        let mut terms = Vec::new();
        for i in 0..n {
            let label = texts[next(texts.len())];
            let aliases: Vec<&str> = (0..next(3)).map(|_| texts[next(texts.len())]).collect();
            terms.push(term(&format!("t{i}"), label, &aliases, classes[next(2)]));
        }
        def.terms.extend(terms.iter().cloned());
        // the oracle: a text names class C when it is C, or when it is no class and every
        // class term carrying it means C
        let oracle = |name: &str| -> Option<String> {
            if classes.contains(&name) {
                return Some(name.into());
            }
            let mut targets: Vec<&str> = terms
                .iter()
                .filter(|t| t.label == name || t.aliases.iter().any(|a| a.text == name))
                .map(|t| match &t.refers_to {
                    SemanticRef::Class(c) => c.as_str(),
                    _ => unreachable!(),
                })
                .collect();
            targets.sort();
            targets.dedup();
            (targets.len() == 1).then(|| targets[0].to_string())
        };
        let clash = texts.iter().any(|x| {
            let targets: std::collections::BTreeSet<&str> = terms
                .iter()
                .filter(|t| t.label == *x || t.aliases.iter().any(|a| a.text == *x))
                .map(|t| match &t.refers_to {
                    SemanticRef::Class(c) => c.as_str(),
                    _ => unreachable!(),
                })
                .collect();
            targets.len() > 1 || (classes.contains(x) && targets.iter().any(|c| c != x))
        });
        assert_eq!(
            !struct_009(&def).is_empty(),
            clash,
            "round {round}: {terms:?}"
        );
        if clash {
            assert!(OntologyRegistry::new(def).is_err(), "round {round}");
            continue;
        }
        accepted += 1;
        let r = registry(def.clone());
        let mut reversed = def.clone();
        reversed.terms.reverse();
        let r2 = registry(reversed);
        for x in texts.iter().chain(["Nope"].iter()) {
            let got = r
                .resolve_class_name(x)
                .map(|c: ClassName| c.class.to_string());
            assert_eq!(got, oracle(x), "round {round}: {x} in {terms:?}");
            assert_eq!(
                got,
                r2.resolve_class_name(x).map(|c| c.class.to_string()),
                "round {round}: order matters for {x}"
            );
        }
    }
    assert!(
        accepted >= 400,
        "only {accepted} accepted definitions were resolved"
    );
}

fn customers(source: &str, map: &[(&str, &str)]) -> MappingEntry {
    MappingEntry {
        source: source.into(),
        physical_type: "customers".into(),
        class: "Customer".into(),
        property_map: map
            .iter()
            .map(|(p, c)| (p.to_string(), c.to_string()))
            .collect(),
        ..Default::default()
    }
}

fn map_004(def: &OntologyDef) -> Vec<Option<usize>> {
    found(def)
        .into_iter()
        .filter(|(code, section, _)| code == "ONT-MAP-004" && section == "mappings")
        .map(|(_, _, i)| i)
        .collect()
}

/// A physical type holds one set of rows, read through one mapping per class. Two mappings of one
/// class to one physical type must say the same thing (they may name different sources); ones
/// that translate it differently are refused, at save and by the registry, rather than one being
/// silently ignored. One physical type mapped to two classes is not a conflict.
#[test]
fn a_physical_type_is_mapped_to_a_class_one_way() {
    let mut same = shop();
    same.mappings
        .push(customers("crm", &[("region_code", "region")]));
    same.mappings
        .push(customers("shop", &[("region_code", "region")]));
    assert!(map_004(&same).is_empty(), "{:?}", found(&same));
    assert!(OntologyRegistry::new(same).is_ok());

    let mut conflicting = shop();
    conflicting
        .mappings
        .push(customers("crm", &[("region_code", "region")]));
    conflicting
        .mappings
        .push(customers("shop", &[("area", "region")]));
    assert_eq!(map_004(&conflicting), vec![Some(1)]);
    let err = OntologyRegistry::new(conflicting).expect_err("refused");
    assert!(err.contains("ONT-MAP-004"), "{err}");

    let mut keyed = shop();
    keyed.mappings.push(customers("crm", &[]));
    keyed.mappings.push(MappingEntry {
        identity: vec!["id".into()],
        ..customers("shop", &[])
    });
    assert_eq!(map_004(&keyed), vec![Some(1)], "identity differs");

    let mut two_classes = shop();
    two_classes.mappings.push(customers("crm", &[]));
    two_classes.mappings.push(MappingEntry {
        class: "Order".into(),
        ..customers("crm", &[("total", "amount")])
    });
    assert!(map_004(&two_classes).is_empty());
}

fn struct_010(def: &OntologyDef) -> Vec<Option<usize>> {
    found(def)
        .into_iter()
        .filter(|(code, section, _)| code == "ONT-STRUCT-010" && section == "terms")
        .map(|(_, _, i)| i)
        .collect()
}

/// A text two terms of one domain and locale give two meanings is ambiguous: it is reported
/// (on the later term), compared without case or surrounding space, and nothing silently picks
/// one. Two preferred aliases of one term in one locale are reported too. A query still resolves
/// only a class term's exact text, and only one a class term alone means.
#[test]
fn an_ambiguous_term_text_is_reported_never_picked() {
    // shop's term 0: "Turnover" (en) means the revenue metric
    let mut def = shop();
    def.terms.push(term("client", "Client", &[], "Customer"));
    def.terms.push(term("buyer", " client", &[], "Order")); // another class, case and space aside
    assert_eq!(struct_010(&def), vec![Some(2)], "{:?}", found(&def));
    assert!(
        struct_009(&def).is_empty(),
        "exact texts differ: {:?}",
        found(&def)
    );
    let r = registry(def.clone());
    assert_eq!(resolved(&r, "client"), None, "never resolved by folding");
    assert_eq!(
        resolved(&r, "Client"),
        Some(("Customer".into(), Some("client".into())))
    );

    // a class term and a metric term on one text, same locale
    let mut def = shop();
    let mut sales = term("sales", "turnover", &[], "Order");
    sales.locale = Some("en".into());
    def.terms.push(sales.clone());
    assert_eq!(struct_010(&def), vec![Some(1)], "{:?}", found(&def));
    // another locale, or another domain: no clash
    sales.locale = Some("fr".into());
    let mut fr = shop();
    fr.terms.push(sales.clone());
    assert!(struct_010(&fr).is_empty(), "{:?}", found(&fr));
    sales.locale = Some("en".into());
    sales.domain = Some("logistics".into());
    let mut other = shop();
    other.terms.push(sales);
    assert!(struct_010(&other).is_empty(), "{:?}", found(&other));

    // two terms meaning the same thing by one text are no clash
    let mut def = shop();
    def.terms.push(term("client", "Client", &[], "Customer"));
    def.terms.push(term("patron", "client", &[], "Customer"));
    assert!(struct_010(&def).is_empty(), "{:?}", found(&def));

    // two preferred aliases in one locale; one each in two locales is fine
    let preferred = |text: &str, locale: Option<&str>| TermAlias {
        text: text.into(),
        locale: locale.map(String::from),
        preferred: true,
        source: None,
    };
    let mut def = shop();
    let mut t = term("client", "Client", &[], "Customer");
    t.aliases = vec![
        preferred("Kunde", Some("de")),
        preferred("Abnehmer", Some("de")),
    ];
    def.terms.push(t.clone());
    assert_eq!(struct_010(&def), vec![Some(1)], "{:?}", found(&def));
    t.aliases = vec![
        preferred("Kunde", Some("de")),
        preferred("Cliente", Some("es")),
    ];
    let mut def = shop();
    def.terms.push(t);
    assert!(struct_010(&def).is_empty(), "{:?}", found(&def));
}
