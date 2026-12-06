//! Semantic-type and PII candidates on a field profile: "not measured" and "measured, nothing found" are
//! different stored forms, a name a newer server wrote is kept rather than refused, and the vocabulary is the
//! one the benchmark labels with.

use aikoql_ingestion::{
    FieldProfile, PiiBasis, PiiCandidate, PiiClass, SemanticType, TypeCandidate, Unknown,
};

fn candidate(t: SemanticType, matched: u64, of: u64) -> TypeCandidate {
    TypeCandidate {
        semantic_type: t,
        matched,
        of,
        detector: "values".into(),
        version: "1".into(),
    }
}

#[test]
fn candidates_survive_a_round_trip() {
    let p = FieldProfile {
        samples: 10,
        semantic_types: Some(vec![
            candidate(SemanticType::Email, 9, 10),
            candidate(SemanticType::Identifier, 10, 10),
        ]),
        pii: Some(vec![PiiCandidate {
            class: PiiClass::Email,
            basis: PiiBasis::Values,
            detector: "values".into(),
            version: "1".into(),
        }]),
        ..Default::default()
    };
    let json = serde_json::to_string(&p).unwrap();
    assert!(json.contains(r#""type":"email""#), "{json}");
    assert_eq!(serde_json::from_str::<FieldProfile>(&json).unwrap(), p);
}

#[test]
fn not_measured_and_nothing_found_are_stored_differently() {
    let not_measured = FieldProfile {
        unknown: [("semantic_types".to_string(), Unknown::Excluded)].into(),
        ..Default::default()
    };
    let nothing = FieldProfile {
        semantic_types: Some(Vec::new()),
        pii: Some(Vec::new()),
        ..Default::default()
    };
    let a = serde_json::to_string(&not_measured).unwrap();
    let b = serde_json::to_string(&nothing).unwrap();
    assert!(
        !a.contains("\"semantic_types\":[") && !a.contains("\"pii\""),
        "{a}"
    );
    assert!(
        b.contains(r#""semantic_types":[]"#) && b.contains(r#""pii":[]"#),
        "{b}"
    );
    assert_eq!(
        serde_json::from_str::<FieldProfile>(&b)
            .unwrap()
            .semantic_types,
        Some(Vec::new())
    );
    assert_eq!(
        serde_json::from_str::<FieldProfile>(&a)
            .unwrap()
            .semantic_types,
        None
    );
}

#[test]
fn a_type_or_class_a_newer_server_named_is_kept_not_refused() {
    let raw = r#"{"types":[],"samples":3,"semantic_types":[{"type":"iban","matched":3,"of":3,"detector":"values","version":"9"}],"pii":[{"class":"biometric","basis":"name","detector":"names","version":"9"}]}"#;
    let p: FieldProfile = serde_json::from_str(raw).unwrap();
    assert_eq!(
        p.semantic_types.as_ref().unwrap()[0].semantic_type,
        SemanticType::Other("iban".into())
    );
    assert_eq!(
        p.pii.as_ref().unwrap()[0].class,
        PiiClass::Other("biometric".into())
    );
    assert_eq!(serde_json::to_string(&p).unwrap(), raw);
}

#[test]
fn the_vocabulary_is_the_benchmarks_without_none() {
    let script = include_str!("../../../benchmarks/scripts/ontology_semtypes.py");
    let start = script.find("VOCABULARY = (").unwrap() + "VOCABULARY = (".len();
    let end = start + script[start..].find(')').unwrap();
    let mut bench: Vec<String> = script[start..end]
        .split(',')
        .map(|s| s.trim().trim_matches('"').to_string())
        .filter(|s| !s.is_empty() && s != "none")
        .collect();
    let mut ours: Vec<String> = SemanticType::ALL
        .iter()
        .map(|t| t.as_str().to_string())
        .collect();
    bench.sort();
    ours.sort();
    assert_eq!(ours, bench);
    for t in SemanticType::ALL {
        assert_eq!(SemanticType::parse(t.as_str()), *t);
    }
}
