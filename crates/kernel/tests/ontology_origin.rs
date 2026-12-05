//! An ontology's origin is a stored field. A legacy ontology without one has it inferred from its
//! tag alone (never from description text), and the inference stays marked as inferred.

use aikoql_kernel::knowledge::ontology::{origin_of, OntologyOrigin, ONTOLOGY_TYPE};
use aikoql_kernel::*;

fn t(s: &str) -> Value {
    Value::Text(s.into())
}

fn stored(extra: &[(&str, Value)]) -> PropertyMap {
    let mut m = PropertyMap::new();
    m.insert("namespace".into(), t("ns"));
    m.insert("version".into(), t("1.0"));
    let class: std::collections::BTreeMap<String, Value> = [
        ("name".to_string(), t("Account")),
        (
            "description".to_string(),
            t("Auto-discovered from Account (source: kernel)"),
        ),
    ]
    .into_iter()
    .collect();
    m.insert("classes".into(), Value::List(vec![Value::Map(class)]));
    for list in ["relationships", "property_defs", "mappings"] {
        m.insert(list.into(), Value::List(vec![]));
    }
    for (k, v) in extra {
        m.insert(k.to_string(), v.clone());
    }
    m
}

fn ko(props: PropertyMap, tags: &[&str]) -> KnowledgeObject {
    let mut ko = KnowledgeObject::new(
        KOID::ZERO,
        Metadata {
            type_name: ONTOLOGY_TYPE.into(),
            tenant: None,
            schema_version: 1,
            tags: tags.iter().map(|s| s.to_string()).collect(),
        },
        SecurityDescriptor {
            owner: "t".into(),
            acl: vec![],
            classification: None,
        },
    );
    ko.properties = props;
    ko
}

#[test]
fn origin_is_never_read_from_description() {
    // every class says "Auto-discovered from …", yet without the tag the origin is manual
    let legacy = ko(stored(&[]), &[]);
    assert_eq!(origin_of(&legacy).unwrap(), (OntologyOrigin::Manual, true));
    let tagged = ko(stored(&[]), &["auto-discovered"]);
    assert_eq!(
        origin_of(&tagged).unwrap(),
        (OntologyOrigin::Discovered, true)
    );
    // a stored origin wins over the tag, and is not inferred
    let explicit = ko(stored(&[("origin", t("hybrid"))]), &["auto-discovered"]);
    assert_eq!(
        origin_of(&explicit).unwrap(),
        (OntologyOrigin::Hybrid, false)
    );
}

#[test]
fn inferred_origin_stays_marked_until_an_operation_sets_it() {
    // what a save persisted from an inference reads back still marked
    let persisted = ko(
        stored(&[
            ("origin", t("manual")),
            ("origin_inferred", Value::Bool(true)),
        ]),
        &[],
    );
    assert_eq!(
        origin_of(&persisted).unwrap(),
        (OntologyOrigin::Manual, true)
    );
    let set = ko(stored(&[("origin", t("hybrid"))]), &[]);
    assert_eq!(origin_of(&set).unwrap(), (OntologyOrigin::Hybrid, false));
    // decoding never infers: a legacy map decodes with no origin and writes none back
    let legacy = stored(&[]);
    let def = OntologyDef::from_property_map(&legacy).unwrap();
    assert_eq!((def.origin.clone(), def.origin_inferred), (None, None));
    assert_eq!(def.to_property_map(), legacy);
    assert_eq!(
        OntologyDef::from_ko(&ko(legacy, &["auto-discovered"]))
            .unwrap()
            .origin,
        None
    );
}

#[test]
fn every_origin_round_trips_and_an_unknown_one_is_kept() {
    for (text, origin) in [
        ("manual", OntologyOrigin::Manual),
        ("discovered", OntologyOrigin::Discovered),
        ("imported", OntologyOrigin::Imported),
        ("hybrid", OntologyOrigin::Hybrid),
        ("federated", OntologyOrigin::Other("federated".into())),
        ("<b>x</b>", OntologyOrigin::Other("<b>x</b>".into())),
    ] {
        assert_eq!(OntologyOrigin::from_text(text), origin);
        assert_eq!(origin.as_str(), text);
        for inferred in [None, Some(true), Some(false)] {
            let mut extra = vec![("origin", t(text))];
            if let Some(b) = inferred {
                extra.push(("origin_inferred", Value::Bool(b)));
            }
            let m = stored(&extra);
            let def = OntologyDef::from_property_map(&m).unwrap();
            assert_eq!(def.origin.as_ref(), Some(&origin));
            assert_eq!(def.origin_inferred, inferred);
            assert!(def.extra.is_empty(), "origin keys are known keys");
            assert_eq!(def.to_property_map(), m, "{text} {inferred:?}");
        }
    }
}

#[test]
fn a_malformed_origin_is_refused_by_name() {
    for (key, v) in [
        ("origin", Value::Int(1)),
        ("origin", Value::Bool(true)),
        ("origin_inferred", t("yes")),
        ("origin_inferred", Value::Int(1)),
    ] {
        let msg = OntologyDef::from_property_map(&stored(&[(key, v.clone())]))
            .expect_err(&format!("{key} {v:?}"))
            .to_string();
        assert!(msg.contains(key), "{msg}");
        assert!(origin_of(&ko(stored(&[(key, v)]), &[])).is_err());
    }
}
