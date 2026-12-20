//! The ontology decoder reads exactly what is stored, or refuses it by name.
//! (An absent key and a JSON null both mean "not set".)
//!
//! An absent optional key takes its documented default (legacy ontologies
//! carry only what they need). A key that is present with the wrong type or an
//! out-of-range value is an `InvalidObject` error naming the field: it is never
//! dropped, defaulted, truncated or saturated in silence. Found by fuzzing the
//! legacy codec: a stored `max_count` of 0 read back as "unlimited", and
//! 4294967301 read back as 5.

use aikoql_kernel::kom::{KError, PropertyMap, Value};
use aikoql_kernel::{AssertDef, Cardinality, OntologyDef};
use std::collections::BTreeMap;

fn t(s: &str) -> Value {
    Value::Text(s.into())
}

fn map(entries: Vec<(&str, Value)>) -> Value {
    Value::Map(
        entries
            .into_iter()
            .map(|(k, v)| (k.to_string(), v))
            .collect(),
    )
}

/// A valid stored ontology: two classes, one relationship, one property, one
/// mapping with identity, a link and an assertion.
fn base() -> PropertyMap {
    let mut m = PropertyMap::new();
    m.insert("namespace".into(), t("ns"));
    m.insert("version".into(), t("1.0"));
    m.insert(
        "classes".into(),
        Value::List(vec![
            map(vec![
                ("name", t("Account")),
                ("properties", Value::List(vec![t("status")])),
            ]),
            map(vec![("name", t("Device")), ("parent", t("Account"))]),
        ]),
    );
    m.insert(
        "relationships".into(),
        Value::List(vec![map(vec![
            ("name", t("uses")),
            ("domain", t("Account")),
            ("range", t("Device")),
            ("cardinality", t("1:N")),
            ("max_count", Value::Int(3)),
        ])]),
    );
    m.insert(
        "property_defs".into(),
        Value::List(vec![map(vec![
            ("name", t("status")),
            ("type", t("Text")),
            ("required", Value::Bool(true)),
            ("nullable", Value::Bool(false)),
        ])]),
    );
    m.insert(
        "mappings".into(),
        Value::List(vec![map(vec![
            ("source", t("postgres")),
            ("physical_type", t("accounts")),
            ("class", t("Account")),
            ("property_map", map(vec![("state", t("status"))])),
            ("identity", Value::List(vec![t("tenant"), t("id")])),
            (
                "links",
                Value::List(vec![map(vec![
                    ("name", t("uses")),
                    ("column", t("device_id")),
                    ("target_source", t("clickhouse")),
                    ("target_type", t("devices")),
                    ("target_column", t("id")),
                ])]),
            ),
            (
                "asserts",
                Value::List(vec![map(vec![
                    ("class", t("Account")),
                    ("key_column", t("id")),
                    ("properties", map(vec![("state", t("status"))])),
                    ("rank", Value::Int(20)),
                ])]),
            ),
        ])]),
    );
    m
}

/// Set `path` (keys and list indexes, as text) in `m` to `v`; `None` removes it.
fn set(m: &mut PropertyMap, path: &[&str], v: Option<Value>) {
    fn walk(cur: &mut Value, path: &[&str], v: Option<Value>) {
        let (head, rest) = path.split_first().unwrap();
        match cur {
            Value::Map(mm) if rest.is_empty() => {
                match v {
                    Some(v) => mm.insert(head.to_string(), v),
                    None => mm.remove(*head),
                };
            }
            Value::Map(mm) => walk(mm.get_mut(*head).unwrap(), rest, v),
            Value::List(l) => {
                let i: usize = head.parse().unwrap();
                if rest.is_empty() {
                    l[i] = v.unwrap();
                } else {
                    walk(&mut l[i], rest, v)
                }
            }
            other => panic!("path runs through a leaf: {other:?}"),
        }
    }
    let mut root = Value::Map(std::mem::take(m));
    walk(&mut root, path, v);
    let Value::Map(back) = root else {
        unreachable!()
    };
    *m = back;
}

fn decode_with(path: &[&str], v: Option<Value>) -> Result<OntologyDef, KError> {
    let mut m = base();
    set(&mut m, path, v);
    OntologyDef::from_property_map(&m)
}

fn refused_naming(path: &[&str], v: Value, must_name: &[&str]) {
    match decode_with(path, Some(v.clone())) {
        Err(KError::InvalidObject(msg)) => {
            for word in must_name {
                assert!(
                    msg.contains(word),
                    "{path:?} = {v:?}: the error must name {word:?}, got {msg:?}"
                );
            }
        }
        other => panic!("{path:?} = {v:?} must be refused, got {other:?}"),
    }
}

#[test]
fn the_base_fixture_decodes() {
    let d = OntologyDef::from_property_map(&base()).unwrap();
    assert_eq!(
        d.relationships_named("uses").next().unwrap().max_count,
        Some(3)
    );
    assert_eq!(d.mappings[0].identity, vec!["tenant", "id"]);
}

#[test]
fn max_count_reads_back_exactly_every_u32_and_refuses_anything_else() {
    let rel = ["relationships", "0", "max_count"];
    for n in [1i64, 3, u32::MAX as i64] {
        let mut m = base();
        if let Some(Value::List(rels)) = m.get_mut("relationships") {
            if let Some(Value::Map(r)) = rels.get_mut(0) {
                r.remove("cardinality");
                r.insert("max_count".into(), Value::Int(n));
            }
        }
        let d =
            OntologyDef::from_property_map(&m).unwrap_or_else(|e| panic!("max_count {n}: {e:?}"));
        assert_eq!(
            d.relationships_named("uses").next().unwrap().max_count,
            Some(n as u32),
            "max_count {n} changed"
        );
    }
    // P1-2 ONT-REL-006: max_count == 0 is refused.
    refused_naming(&rel, Value::Int(0), &["ONT-REL-006"]);
    assert_eq!(
        decode_with(&rel, None)
            .unwrap()
            .relationships_named("uses")
            .next()
            .unwrap()
            .max_count,
        None,
        "absent: unlimited"
    );
    // a JSON client's null is "not set", like an absent key
    assert_eq!(
        decode_with(&rel, Some(Value::Null))
            .unwrap()
            .relationships_named("uses")
            .next()
            .unwrap()
            .max_count,
        None
    );
    for bad in [
        Value::Int(-1),
        Value::Int(u32::MAX as i64 + 1),
        Value::Int((1i64 << 32) + 5),
        Value::Int(i64::MIN),
        Value::Float(3.0),
        t("3"),
    ] {
        refused_naming(&rel, bad, &["uses", "max_count"]);
    }
}

#[test]
fn rank_reads_back_exactly_every_u32_and_refuses_anything_else() {
    let rank = ["mappings", "0", "asserts", "0", "rank"];
    for n in [0i64, 20, u32::MAX as i64] {
        let d = decode_with(&rank, Some(Value::Int(n))).unwrap();
        assert_eq!(d.mappings[0].asserts[0].rank, n as u32, "rank {n} changed");
    }
    assert_eq!(
        decode_with(&rank, None).unwrap().mappings[0].asserts[0].rank,
        AssertDef::DEFAULT_RANK,
        "absent: the default rank"
    );
    for bad in [
        Value::Int(-1),
        Value::Int(u32::MAX as i64 + 1),
        Value::Float(1.0),
        t("1"),
    ] {
        refused_naming(&rank, bad, &["rank"]);
    }
}

#[test]
fn an_unknown_cardinality_is_refused_not_dropped() {
    let card = ["relationships", "0", "cardinality"];
    for (s, want) in [
        ("1:1", Cardinality::OneToOne),
        ("1:N", Cardinality::OneToMany),
        ("N:1", Cardinality::ManyToOne),
        ("N:M", Cardinality::ManyToMany),
    ] {
        let mut m = base();
        if let Some(Value::List(rels)) = m.get_mut("relationships") {
            if let Some(Value::Map(r)) = rels.get_mut(0) {
                r.remove("max_count");
                r.insert("cardinality".into(), t(s));
            }
        }
        assert_eq!(
            OntologyDef::from_property_map(&m)
                .unwrap()
                .relationships_named("uses")
                .next()
                .unwrap()
                .cardinality,
            Some(want)
        );
    }
    assert_eq!(
        decode_with(&card, None)
            .unwrap()
            .relationships_named("uses")
            .next()
            .unwrap()
            .cardinality,
        None
    );
    for bad in [t("1:n"), t("one-to-many"), t(""), Value::Int(1)] {
        refused_naming(&card, bad, &["uses", "cardinality"]);
    }
}

#[test]
fn a_non_text_identity_column_is_refused_never_dropped() {
    // dropping one column of a composite key would merge rows that differ
    let mut m = base();
    set(
        &mut m,
        &["mappings", "0", "identity"],
        Some(Value::List(vec![t("tenant"), Value::Int(7)])),
    );
    match OntologyDef::from_property_map(&m) {
        Err(KError::InvalidObject(msg)) => assert!(msg.contains("identity"), "{msg}"),
        other => panic!("a non-text identity column must be refused, got {other:?}"),
    }
    let mut m = base();
    set(&mut m, &["mappings", "0", "identity"], Some(t("id")));
    assert!(
        OntologyDef::from_property_map(&m).is_err(),
        "identity must be a list"
    );
}

#[test]
fn non_text_values_in_text_lists_and_maps_are_refused() {
    let cases: [(&[&str], Value, &str); 5] = [
        (
            &["classes", "0", "properties"],
            Value::List(vec![t("status"), Value::Int(1)]),
            "properties",
        ),
        (
            &["mappings", "0", "property_map"],
            map(vec![("state", Value::Bool(true))]),
            "property_map",
        ),
        (
            &["mappings", "0", "asserts", "0", "properties"],
            map(vec![("state", Value::Int(2))]),
            "properties",
        ),
        (&["classes", "0", "properties"], t("status"), "properties"),
        (
            &["mappings", "0", "property_map"],
            Value::List(vec![]),
            "property_map",
        ),
    ];
    for (path, v, word) in cases {
        refused_naming(path, v, &[word]);
    }
}

#[test]
fn a_non_map_item_in_a_definition_list_is_refused() {
    for list in ["classes", "relationships", "property_defs", "mappings"] {
        let mut m = base();
        let Some(Value::List(items)) = m.get_mut(list) else {
            panic!()
        };
        items.push(Value::Int(42));
        match OntologyDef::from_property_map(&m) {
            Err(KError::InvalidObject(msg)) => assert!(msg.contains(list), "{list}: {msg}"),
            other => panic!("{list}: a non-map item must be refused, got {other:?}"),
        }
        let mut m = base();
        m.insert(list.into(), t("not a list"));
        assert!(
            OntologyDef::from_property_map(&m).is_err(),
            "{list} must be a list"
        );
    }
}

#[test]
fn a_mapping_without_its_source_type_or_class_is_refused_not_named_unknown() {
    for key in ["source", "physical_type", "class"] {
        match decode_with(&["mappings", "0", key], None) {
            Err(KError::InvalidObject(msg)) => assert!(msg.contains(key), "{key}: {msg}"),
            other => panic!("a mapping without {key} must be refused, got {other:?}"),
        }
    }
}

#[test]
fn a_wrongly_typed_scalar_is_refused_and_an_absent_one_defaults() {
    let wrong: [(&[&str], Value); 8] = [
        (&["namespace"], Value::Int(1)),
        (&["version"], Value::Bool(true)),
        (&["classes", "1", "parent"], Value::Int(0)),
        (&["classes", "0", "description"], Value::List(vec![])),
        (&["relationships", "0", "domain"], Value::Int(1)),
        (&["property_defs", "0", "type"], Value::Int(1)),
        (&["property_defs", "0", "required"], t("yes")),
        (&["property_defs", "0", "nullable"], Value::Int(1)),
    ];
    for (path, v) in wrong {
        let last = path.last().unwrap();
        refused_naming(path, v, &[last]);
    }
    // absent: the documented defaults
    let d = decode_with(&["property_defs", "0", "nullable"], None).unwrap();
    assert!(!d.property_defs["status"].nullable);
    let d = decode_with(&["property_defs", "0", "type"], None).unwrap();
    assert_eq!(d.property_defs["status"].value_type, "Text");
    let d = decode_with(&["namespace"], None);
    assert!(d.is_ok(), "an absent namespace takes the default");
}

#[test]
fn a_link_or_an_assertion_missing_a_field_is_dropped_whole_by_design() {
    // pinned: never half-applied (a link needs all five fields to mean anything)
    for key in [
        "name",
        "column",
        "target_source",
        "target_type",
        "target_column",
    ] {
        let d = decode_with(&["mappings", "0", "links", "0", key], None).unwrap();
        assert!(
            d.mappings[0].links.is_empty(),
            "link without {key} must be dropped whole"
        );
    }
    for key in ["class", "key_column"] {
        let d = decode_with(&["mappings", "0", "asserts", "0", key], None).unwrap();
        assert!(
            d.mappings[0].asserts.is_empty(),
            "assertion without {key} must be dropped whole"
        );
    }
}

// ---------------------------------------------------------------------------
// Seeded fuzz over raw stored maps: change one leaf of a valid map to any value.
// The decoder either refuses, or every value it read is exactly what is stored.
// ---------------------------------------------------------------------------

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
    fn value(&mut self, depth: u32) -> Value {
        match self.below(if depth > 1 { 6 } else { 8 }) {
            0 => Value::Null,
            1 => Value::Bool(self.below(2) == 0),
            2 => Value::Int(
                [
                    0,
                    1,
                    -1,
                    3,
                    100,
                    u32::MAX as i64,
                    u32::MAX as i64 + 1,
                    i64::MIN,
                    i64::MAX,
                ][self.below(9) as usize],
            ),
            3 => Value::Float(1.5),
            4 => Value::Text(
                ["", "1:N", "1:n", "Account", "Device", "x"][self.below(6) as usize].into(),
            ),
            5 => Value::Bytes(vec![0, 1]),
            6 => Value::List((0..self.below(3)).map(|_| self.value(depth + 1)).collect()),
            _ => Value::Map(
                (0..self.below(3))
                    .map(|i| (format!("k{i}"), self.value(depth + 1)))
                    .collect::<BTreeMap<_, _>>(),
            ),
        }
    }
}

/// Every leaf path of a value, as text segments.
fn leaves(v: &Value, prefix: Vec<String>, out: &mut Vec<Vec<String>>) {
    match v {
        Value::Map(m) => m.iter().for_each(|(k, c)| {
            let mut p = prefix.clone();
            p.push(k.clone());
            leaves(c, p, out)
        }),
        Value::List(l) => l.iter().enumerate().for_each(|(i, c)| {
            let mut p = prefix.clone();
            p.push(i.to_string());
            leaves(c, p, out)
        }),
        _ => out.push(prefix),
    }
}

fn get<'a>(v: &'a Value, path: &[String]) -> Option<&'a Value> {
    path.iter().try_fold(v, |cur, seg| match cur {
        Value::Map(m) => m.get(seg),
        Value::List(l) => seg.parse::<usize>().ok().and_then(|i| l.get(i)),
        _ => None,
    })
}

#[test]
fn a_stored_value_is_read_exactly_or_refused() {
    let iters: u64 = std::env::var("AIKOQL_FUZZ_ITERS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(500);
    let base_v = Value::Map(base());
    let mut paths = Vec::new();
    leaves(&base_v, vec![], &mut paths);
    let mut refused = 0u64;
    for seed in 1..=iters {
        let mut r = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
        let path = &paths[r.below(paths.len() as u64) as usize];
        let new = r.value(0);
        let mut m = base();
        let refs: Vec<&str> = path.iter().map(String::as_str).collect();
        set(&mut m, &refs, Some(new.clone()));
        let Ok(def) = OntologyDef::from_property_map(&m) else {
            refused += 1;
            continue;
        };
        // what it decoded, encoded again, must hold the stored value unchanged
        let back = Value::Map(def.to_property_map());
        let inside_dropped_item = path.len() >= 4 && (path[2] == "links" || path[2] == "asserts");
        if inside_dropped_item {
            continue; // pinned above: an incomplete link or assertion is dropped whole
        }
        // null is "not set": it reads back as the key's documented default
        // (pinned per key by the tests above)
        if new == Value::Null {
            continue;
        }
        // the encoder leaves out the default nullable: false; absent is the same value
        let nullable_default =
            path.last().map(String::as_str) == Some("nullable") && new == Value::Bool(false);
        if get(&back, path).is_none() && nullable_default {
            continue;
        }
        assert_eq!(
            get(&back, path),
            Some(&new),
            "seed {seed}: {path:?} was stored as {new:?} and read back differently"
        );
    }
    assert!(
        refused > 0,
        "no mutation was refused: the law was not exercised"
    );
}

#[test]
fn a_refused_value_never_appears_in_the_error_text() {
    // the loader logs this text at WARN: it names the field, never echoes stored content
    for (path, v, secret) in [
        (
            ["relationships", "0", "cardinality"],
            t("password=hunter2"),
            "hunter2",
        ),
        (
            ["relationships", "0", "max_count"],
            Value::Int(-7_777_777),
            "7777777",
        ),
    ] {
        match decode_with(&path, Some(v)) {
            Err(KError::InvalidObject(msg)) => {
                assert!(msg.contains(path[2]), "{msg}");
                assert!(
                    !msg.contains(secret),
                    "the error echoed the stored value: {msg}"
                );
            }
            other => panic!("{path:?} must be refused, got {other:?}"),
        }
    }
}

/// PR 12 C5: a crosswalk pairs two endpoints, each naming a class, source, container and field;
/// it round-trips, and the bounds refuse: a missing class, an empty endpoint part, a duplicate
/// unordered pair, and a v1 ontology carrying one.
#[test]
fn a_crosswalk_round_trips_and_the_bounds_refuse() {
    use aikoql_kernel::knowledge::ontology::{CrosswalkDef, CrosswalkEndpoint, OntologyDef};
    let mut m = base();
    m.insert("schema_version".into(), Value::Int(2));
    m.insert(
        "crosswalks".into(),
        Value::List(vec![map(vec![
            (
                "a",
                map(vec![
                    ("class", t("Account")),
                    ("source", t("lgd")),
                    ("container", t("lgd_district")),
                    ("field", t("district_code")),
                ]),
            ),
            (
                "b",
                map(vec![
                    ("class", t("Account")),
                    ("source", t("udyam")),
                    ("container", t("udyam_units")),
                    ("field", t("district_code")),
                ]),
            ),
        ])]),
    );
    let def = OntologyDef::from_property_map(&m).unwrap();
    assert_eq!(def.crosswalks.len(), 1);
    let cw = &def.crosswalks[0];
    assert_eq!(cw.a.source, "lgd");
    assert_eq!(cw.b.field, "district_code");
    let again = OntologyDef::from_property_map(&def.to_property_map()).unwrap();
    assert_eq!(again.crosswalks, def.crosswalks);
    // a missing class refuses
    let mut bad = m.clone();
    set(
        &mut bad,
        &["crosswalks", "0", "a", "class"],
        Some(t("NoSuch")),
    );
    assert!(OntologyDef::from_property_map(&bad).is_err());
    // an empty field refuses
    let mut bad = m.clone();
    set(&mut bad, &["crosswalks", "0", "b", "field"], Some(t("")));
    assert!(OntologyDef::from_property_map(&bad).is_err());
    // a duplicate unordered pair refuses (the same pair with a/b swapped)
    let mut dup = def.clone();
    dup.crosswalks.push(CrosswalkDef {
        a: CrosswalkEndpoint {
            class: "Account".into(),
            source: "udyam".into(),
            container: "udyam_units".into(),
            field: "district_code".into(),
            extra: Default::default(),
        },
        b: CrosswalkEndpoint {
            class: "Account".into(),
            source: "lgd".into(),
            container: "lgd_district".into(),
            field: "district_code".into(),
            extra: Default::default(),
        },
        extra: Default::default(),
    });
    assert!(OntologyDef::from_property_map(&dup.to_property_map()).is_err());
    // a v1 ontology carrying a crosswalk refuses: an old binary must not store a section it
    // cannot read
    let mut bad = m;
    set(&mut bad, &["schema_version"], None);
    assert!(OntologyDef::from_property_map(&bad).is_err());
}
