//! A stored ontology keeps every key this server does not know.
//!
//! A newer server may write keys an older one has never seen. Each level of the definition (the
//! top level, classes, relationships, property definitions, mappings, links and assertions) keeps
//! its unknown keys exactly, so decoding and encoding again gives back the same stored value.

use aikoql_kernel::kom::{PropertyMap, Value};
use aikoql_kernel::OntologyDef;
use std::collections::BTreeMap;

fn t(s: &str) -> Value {
    Value::Text(s.into())
}

fn map(entries: Vec<(&str, Value)>) -> BTreeMap<String, Value> {
    entries
        .into_iter()
        .map(|(k, v)| (k.to_string(), v))
        .collect()
}

/// The keys each level of a stored ontology knows.
const TOP: &[&str] = &[
    "namespace",
    "version",
    "classes",
    "relationships",
    "property_defs",
    "mappings",
    "schema_version",
    "origin",
    "origin_inferred",
];
const CLASS: &[&str] = &[
    "name",
    "parent",
    "description",
    "properties",
    "domain",
    "classification",
    "sensitivity",
];
const REL: &[&str] = &[
    "name",
    "domain",
    "range",
    "cardinality",
    "max_count",
    "dangling_policy",
];
const PROP: &[&str] = &[
    "name",
    "type",
    "required",
    "nullable",
    "unit",
    "currency",
    "currency_property",
    "decimal",
    "classification",
    "sensitivity",
];
const MAPPING: &[&str] = &[
    "source",
    "physical_type",
    "class",
    "property_map",
    "identity",
    "storage",
    "ttl_secs",
    "watermark",
    "allow_duplicates",
    "links",
    "asserts",
    "domain",
    "classification",
    "sensitivity",
    "authority",
];
const LINK: &[&str] = &[
    "name",
    "column",
    "target_source",
    "target_type",
    "target_column",
    "dangling_policy",
];
const ASSERT: &[&str] = &["class", "key_column", "properties", "rank"];

/// The levels as paths from the top of the stored map: (path, known keys).
fn levels() -> Vec<(Vec<&'static str>, &'static [&'static str])> {
    vec![
        (vec![], TOP),
        (vec!["classes", "0"], CLASS),
        (vec!["classes", "1"], CLASS),
        (vec!["relationships", "0"], REL),
        (vec!["property_defs", "0"], PROP),
        (vec!["mappings", "0"], MAPPING),
        (vec!["mappings", "0", "links", "0"], LINK),
        (vec!["mappings", "0", "asserts", "0"], ASSERT),
    ]
}

/// A stored ontology in the form the encoder writes, with one item of every kind and every known key
/// present at some item of its level.
fn canonical() -> PropertyMap {
    let mut m = PropertyMap::new();
    m.insert("namespace".into(), t("ns"));
    m.insert("version".into(), t("1.0"));
    m.insert(
        "classes".into(),
        Value::List(vec![
            Value::Map(map(vec![
                ("name", t("Account")),
                ("properties", Value::List(vec![t("status")])),
            ])),
            Value::Map(map(vec![
                ("name", t("Device")),
                ("parent", t("Account")),
                ("description", t("a device")),
            ])),
        ]),
    );
    m.insert(
        "relationships".into(),
        Value::List(vec![Value::Map(map(vec![
            ("name", t("uses")),
            ("domain", t("Account")),
            ("range", t("Device")),
            ("cardinality", t("1:N")),
            ("max_count", Value::Int(3)),
        ]))]),
    );
    m.insert(
        "property_defs".into(),
        Value::List(vec![Value::Map(map(vec![
            ("name", t("status")),
            ("type", t("Text")),
            ("required", Value::Bool(true)),
            ("nullable", Value::Bool(true)),
        ]))]),
    );
    m.insert(
        "mappings".into(),
        Value::List(vec![Value::Map(map(vec![
            ("source", t("postgres")),
            ("physical_type", t("accounts")),
            ("class", t("Account")),
            (
                "property_map",
                Value::Map(map(vec![("state", t("status"))])),
            ),
            ("identity", Value::List(vec![t("id")])),
            (
                "links",
                Value::List(vec![Value::Map(map(vec![
                    ("name", t("uses")),
                    ("column", t("device_id")),
                    ("target_source", t("clickhouse")),
                    ("target_type", t("devices")),
                    ("target_column", t("id")),
                ]))]),
            ),
            (
                "asserts",
                Value::List(vec![Value::Map(map(vec![
                    ("class", t("Account")),
                    ("key_column", t("id")),
                    ("properties", Value::Map(map(vec![("state", t("status"))]))),
                    ("rank", Value::Int(20)),
                ]))]),
            ),
        ]))]),
    );
    m
}

/// The map at `path` (keys and list indexes, as text).
fn level_mut<'a>(m: &'a mut PropertyMap, path: &[&str]) -> &'a mut BTreeMap<String, Value> {
    let mut cur = m;
    let mut i = 0;
    while i < path.len() {
        let Some(Value::List(l)) = cur.get_mut(path[i]) else {
            panic!("{path:?}")
        };
        let Some(Value::Map(next)) = l.get_mut(path[i + 1].parse::<usize>().unwrap()) else {
            panic!("{path:?}")
        };
        cur = next;
        i += 2;
    }
    cur
}

/// The unknown keys the decoder kept at each level, in `levels()` order.
fn kept(def: &OntologyDef) -> Vec<BTreeMap<String, Value>> {
    let m = &def.mappings[0];
    let own = |e: &aikoql_kernel::Extra| e.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
    vec![
        own(&def.extra),
        own(&def.classes["Account"].extra),
        own(&def.classes["Device"].extra),
        own(&def
            .relationship("uses", Some("Account"))
            .expect("uses")
            .extra),
        own(&def.property_defs["status"].extra),
        own(&m.extra),
        own(&m.links[0].extra),
        own(&m.asserts[0].extra),
    ]
}

fn assert_round_trip(stored: &PropertyMap, what: &str) -> OntologyDef {
    let def = OntologyDef::from_property_map(stored).unwrap_or_else(|e| panic!("{what}: {e}"));
    let back = def.to_property_map();
    assert_eq!(
        &back, stored,
        "{what}: the round trip changed the stored value"
    );
    let again = OntologyDef::from_property_map(&back).expect("re-decode");
    assert_eq!(again, def, "{what}: decoding the re-encoded value differs");
    def
}

#[test]
fn unknown_keys_survive_round_trip() {
    let odd = Value::Map(map(vec![
        (
            "list",
            Value::List(vec![Value::Int(-1), Value::Float(2.5), Value::Null]),
        ),
        ("bytes", Value::Bytes(vec![0, 255])),
        ("flag", Value::Bool(false)),
    ]));
    let mut stored = canonical();
    for (i, (path, _)) in levels().iter().enumerate() {
        let at = level_mut(&mut stored, path);
        at.insert(format!("x_new_{i}"), odd.clone());
        at.insert("x_null".into(), Value::Null);
    }
    let def = assert_round_trip(&stored, "every level");
    for (i, extra) in kept(&def).into_iter().enumerate() {
        assert_eq!(extra.len(), 2, "level {i}: {extra:?}");
        assert_eq!(extra.get(&format!("x_new_{i}")), Some(&odd), "level {i}");
        assert_eq!(extra.get("x_null"), Some(&Value::Null), "level {i}");
    }
    // A definition with no unknown keys encodes exactly as before.
    let plain = assert_round_trip(&canonical(), "no unknown keys");
    assert!(kept(&plain).iter().all(BTreeMap::is_empty));
}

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
    fn pick<'a>(&mut self, from: &[&'a str]) -> &'a str {
        from[self.below(from.len() as u64) as usize]
    }
    /// Any stored value. Floats are finite: NaN never equals itself, so it has no round trip to check.
    fn value(&mut self, depth: u32) -> Value {
        match self.below(if depth > 2 { 6 } else { 8 }) {
            0 => Value::Null,
            1 => Value::Bool(self.below(2) == 0),
            2 => Value::Int([0, -1, i64::MIN, i64::MAX, 7][self.below(5) as usize]),
            3 => Value::Float(
                [1.5, -0.0, f64::MAX, f64::MIN_POSITIVE, -1e-300][self.below(5) as usize],
            ),
            4 => Value::Text(
                self.pick(&["", "x", "1:N", "Account", "ünï", "a\nb"])
                    .into(),
            ),
            5 => Value::Bytes((0..self.below(4)).map(|i| i as u8).collect()),
            6 => Value::List((0..self.below(3)).map(|_| self.value(depth + 1)).collect()),
            _ => Value::Map(
                (0..self.below(3))
                    .map(|_| (self.key().to_string(), self.value(depth + 1)))
                    .collect(),
            ),
        }
    }
    /// A key name: often one another level knows, so a level never treats a neighbour's key as its own.
    fn key(&mut self) -> &'static str {
        let pool: Vec<&'static str> = [TOP, CLASS, REL, PROP, MAPPING, LINK, ASSERT]
            .concat()
            .into_iter()
            .chain(["", "x", "_id", "Name"])
            .collect();
        self.pick(&pool)
    }
}

/// A stored ontology with seeded unknown keys at seeded levels.
fn seeded(seed: u64) -> PropertyMap {
    let mut r = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
    let mut stored = canonical();
    for (path, known) in levels() {
        for _ in 0..r.below(4) {
            let key = r.key();
            if !known.contains(&key) {
                let v = r.value(0);
                level_mut(&mut stored, &path).insert(key.to_string(), v);
            }
        }
    }
    stored
}

fn iters() -> u64 {
    std::env::var("AIKOQL_FUZZ_ITERS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(500)
}

#[test]
fn unknown_keys_survive_any_seeded_round_trip() {
    let mut with_extras = 0;
    for seed in 1..=iters() {
        let stored = seeded(seed);
        let def = assert_round_trip(&stored, &format!("seed {seed}"));
        with_extras += kept(&def).iter().any(|e| !e.is_empty()) as u32;
    }
    assert!(
        with_extras > 0,
        "no seed added an unknown key: the law was not exercised"
    );
}

#[test]
fn the_encoder_never_emits_a_key_twice() {
    for seed in 1..=iters() {
        let mut stored = seeded(seed);
        // A known key stored as null means "not set": it is known, so it is never kept as unknown.
        level_mut(&mut stored, &["classes", "0"]).insert("parent".into(), Value::Null);
        level_mut(&mut stored, &["relationships", "0"]).insert("max_count".into(), Value::Null);
        let def = OntologyDef::from_property_map(&stored).expect("decode");
        for ((path, known), extra) in levels().into_iter().zip(kept(&def)) {
            let clash: Vec<_> = extra
                .keys()
                .filter(|k| known.contains(&k.as_str()))
                .collect();
            assert!(
                clash.is_empty(),
                "seed {seed} {path:?}: known keys kept as unknown: {clash:?}"
            );
        }
        // Each encoded level is exactly its known keys plus the unknown ones it kept.
        let mut back = def.to_property_map();
        for ((path, known), extra) in levels().into_iter().zip(kept(&def)) {
            let at = level_mut(&mut back, &path);
            let unknown: Vec<_> = at
                .keys()
                .filter(|k| !known.contains(&k.as_str()))
                .cloned()
                .collect();
            assert_eq!(
                unknown,
                extra.keys().cloned().collect::<Vec<_>>(),
                "seed {seed} {path:?}"
            );
        }
    }
}
