//! The ontology codec as it is before any schema version exists.
//!
//! Golden files in `tests/fixtures/ontology-legacy/` are property maps written by
//! today's `OntologyDef::to_property_map`. Every later codec change must still
//! read them and give back the same definition, and an older binary's view of
//! the data is pinned here. Regenerate only with
//! `cargo test -p aikoql-kernel --test ontology_legacy_codec -- --ignored write_legacy_fixtures`
//! and only before the codec changes: a fixture written by a newer codec is not
//! a legacy fixture.

use aikoql_kernel::knowledge::ontology::PropertyDef;
use aikoql_kernel::kom::{PropertyMap, Value};
use aikoql_kernel::{AssertDef, Cardinality, ClassDef, LinkDef, MappingEntry, OntologyDef, RelDef};
use std::collections::BTreeMap;
use std::path::PathBuf;

fn fixtures_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/ontology-legacy")
}

fn class(name: &str, parent: Option<&str>, props: &[&str]) -> (String, ClassDef) {
    (
        name.into(),
        ClassDef {
            name: name.into(),
            parent: parent.map(String::from),
            description: Some(format!("{name} described")),
            properties: props.iter().map(|p| p.to_string()).collect(),
            ..Default::default()
        },
    )
}

fn prop(name: &str, ty: &str, required: bool, nullable: bool) -> (String, PropertyDef) {
    (
        name.into(),
        PropertyDef {
            name: name.into(),
            value_type: ty.into(),
            required,
            nullable,
            ..Default::default()
        },
    )
}

fn mapping(source: &str, physical: &str, class: &str) -> MappingEntry {
    MappingEntry {
        source: source.into(),
        physical_type: physical.into(),
        class: class.into(),
        property_map: BTreeMap::new(),
        identity: vec![],
        links: vec![],
        asserts: vec![],
        ..Default::default()
    }
}

fn empty(namespace: &str) -> OntologyDef {
    OntologyDef {
        namespace: namespace.into(),
        version: "1.0".into(),
        classes: BTreeMap::new(),
        relationships: BTreeMap::new(),
        property_defs: BTreeMap::new(),
        mappings: vec![],
        ..Default::default()
    }
}

/// Every shape the compatibility list names, built with today's types.
fn cases() -> Vec<(&'static str, OntologyDef)> {
    let minimal = {
        let mut d = empty("minimal");
        d.classes.extend([class("Thing", None, &[])]);
        d
    };
    let inheritance = {
        let mut d = empty("inheritance");
        d.version = "2.3".into();
        d.classes.extend([
            class("Person", None, &["name"]),
            class("Employee", Some("Person"), &["name", "salary"]),
            class("Manager", Some("Employee"), &["name", "salary", "reports"]),
        ]);
        d.property_defs.extend([
            prop("name", "Text", true, false),
            prop("salary", "Float", false, true),
            prop("reports", "Int", false, false),
        ]);
        d
    };
    let multi_mapping = {
        let mut d = empty("crm");
        d.classes.extend([class("Customer", None, &[])]);
        let mut pg = mapping("postgres", "customers", "Customer");
        pg.property_map
            .insert("email_address".into(), "email".into());
        let mut mg = mapping("mongodb", "clients", "Customer");
        mg.property_map.insert("mail".into(), "email".into());
        mg.property_map.insert("full_name".into(), "name".into());
        d.mappings = vec![pg, mg, mapping("sqlite", "legacy_customers", "Customer")];
        d
    };
    let composite_identity = {
        let mut d = empty("orders");
        d.classes.extend([class("OrderLine", None, &[])]);
        let mut m = mapping("postgres", "order_lines", "OrderLine");
        m.identity = vec!["order_id".into(), "line_no".into()];
        d.mappings = vec![m];
        d
    };
    let links_and_authority = {
        let mut d = empty("device-intel");
        d.classes
            .extend([class("Device", None, &[]), class("Account", None, &[])]);
        let mut act = mapping("clickhouse", "device_activity", "Device");
        act.identity = vec!["visitor_id".into()];
        act.links = vec![LinkDef {
            name: "for_account".into(),
            column: "account_id".into(),
            target_source: "postgres".into(),
            target_type: "accounts".into(),
            target_column: "id".into(),
            ..Default::default()
        }];
        let mut crm = mapping("postgres", "accounts", "Account");
        crm.identity = vec!["id".into()];
        crm.asserts = vec![AssertDef {
            class: "Account".into(),
            key_column: "id".into(),
            properties: BTreeMap::from([("status".into(), "status".into())]),
            rank: 20,
            ..Default::default()
        }];
        let mut risk = mapping("clickhouse", "account_risk", "Account");
        risk.asserts = vec![AssertDef {
            class: "Account".into(),
            key_column: "account_id".into(),
            properties: BTreeMap::from([("decision".into(), "status".into())]),
            rank: AssertDef::DEFAULT_RANK,
            ..Default::default()
        }];
        d.mappings = vec![act, crm, risk];
        d
    };
    let relationships = {
        let mut d = empty("graph");
        d.classes
            .extend([class("Customer", None, &[]), class("Order", None, &[])]);
        for (name, card, max) in [
            ("placed", Some(Cardinality::OneToMany), None),
            ("billed_to", Some(Cardinality::OneToOne), Some(1)),
            ("tagged", Some(Cardinality::ManyToMany), Some(50)),
            ("related", None, None),
        ] {
            d.insert_relationship(RelDef {
                name: name.into(),
                domain: Some("Customer".into()),
                range: Some("Order".into()),
                cardinality: card,
                max_count: max,
                ..Default::default()
            });
        }
        d
    };
    let hostile_names = {
        let long = "x".repeat(4096);
        let mut d = empty("hostile \"ns\" ' ; DROP TABLE x; --");
        d.classes.extend([
            class("Ünïcødé 名前 🚀", None, &["select"]),
            class(&long, Some("Ünïcødé 名前 🚀"), &[]),
            class("a\nb\tc\\d", None, &[]),
        ]);
        d.property_defs
            .extend([prop("select", "Text", false, true)]);
        let mut m = mapping("postgres", "\"quoted\".\"table\"", "a\nb\tc\\d");
        m.property_map.insert("col'; --".into(), "select".into());
        d.mappings = vec![m];
        d
    };
    vec![
        ("minimal", minimal),
        ("inheritance", inheritance),
        ("multi_mapping", multi_mapping),
        ("composite_identity", composite_identity),
        ("links_and_authority", links_and_authority),
        ("relationships", relationships),
        ("hostile_names", hostile_names),
    ]
}

fn to_json(m: &PropertyMap) -> String {
    serde_json::to_string_pretty(m).expect("a property map serializes") + "\n"
}

/// Writes the golden files from today's codec. Run once, before the codec changes.
#[test]
#[ignore = "writes the legacy golden files; run by hand only"]
fn write_legacy_fixtures() {
    let dir = fixtures_dir();
    std::fs::create_dir_all(&dir).unwrap();
    for (name, def) in cases() {
        std::fs::write(
            dir.join(format!("{name}.json")),
            to_json(&def.to_property_map()),
        )
        .unwrap();
    }
}

/// Each golden file decodes to the definition it was written from, and encodes
/// back to the same bytes.
#[test]
fn legacy_fixtures_decode_and_reencode_identically() {
    for (name, def) in cases() {
        let path = fixtures_dir().join(format!("{name}.json"));
        let text = std::fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("legacy fixture {} unreadable: {e}", path.display()));
        let stored: PropertyMap = serde_json::from_str(&text).expect("fixture is a property map");
        let decoded = OntologyDef::from_property_map(&stored)
            .unwrap_or_else(|e| panic!("{name}: legacy fixture no longer decodes: {e:?}"));
        assert_eq!(decoded, def, "{name}: decoded definition changed");
        assert_eq!(
            to_json(&decoded.to_property_map()),
            text,
            "{name}: re-encoding changed the stored bytes"
        );
    }
}

/// A map written by hand or by an early version carries only what it needs:
/// every optional key is absent. It must decode to the defaults.
#[test]
fn a_sparse_legacy_map_decodes_to_the_defaults() {
    let mut cls = BTreeMap::new();
    cls.insert("name".to_string(), Value::Text("Thing".into()));
    let mut m = PropertyMap::new();
    m.insert("classes".into(), Value::List(vec![Value::Map(cls)]));
    let d = OntologyDef::from_property_map(&m).expect("sparse map decodes");
    assert_eq!(d.namespace, "default");
    assert_eq!(d.version, "1.0");
    assert_eq!(d.classes["Thing"].parent, None);
    assert!(d.classes["Thing"].properties.is_empty());
    assert!(d.relationships.is_empty() && d.property_defs.is_empty() && d.mappings.is_empty());
    // and what it decodes to is stable from then on
    let again = OntologyDef::from_property_map(&d.to_property_map()).unwrap();
    assert_eq!(again, d);
}

// ---------------------------------------------------------------------------
// Seeded fuzz: any definition today's types can hold survives the codec.
// ---------------------------------------------------------------------------

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        // xorshift64*: deterministic per seed (the repo bans unseeded RNG in tests)
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
    fn name(&mut self) -> String {
        const PARTS: [&str; 12] = [
            "a", "Customer", "_id", "名前", "🚀", "'", "\"", ";", "\\", " ", "\n", "Ü",
        ];
        let n = 1 + self.below(6);
        (0..n)
            .map(|_| PARTS[self.below(PARTS.len() as u64) as usize])
            .collect()
    }
    /// The edges of the stored range as often as values inside it.
    fn u32_edge(&mut self) -> u32 {
        match self.below(4) {
            0 => 0,
            1 => 1,
            2 => u32::MAX,
            _ => self.next() as u32,
        }
    }
    fn opt_name(&mut self) -> Option<String> {
        (self.below(2) == 0).then(|| self.name())
    }
}

fn random_def(r: &mut Rng) -> OntologyDef {
    let mut d = empty(&r.name());
    d.version = r.name();
    for _ in 0..r.below(5) {
        let name = r.name();
        let props = (0..r.below(3)).map(|_| r.name()).collect();
        d.classes.insert(
            name.clone(),
            ClassDef {
                name,
                parent: r.opt_name(),
                description: r.opt_name(),
                properties: props,
                ..Default::default()
            },
        );
    }
    for _ in 0..r.below(4) {
        let name = r.name();
        let cardinality = match r.below(4) {
            0 => Some(Cardinality::OneToOne),
            1 => Some(Cardinality::OneToMany),
            2 => Some(Cardinality::ManyToMany),
            _ => None,
        };
        let max_count = (r.below(2) == 0).then(|| match cardinality {
            Some(Cardinality::OneToOne | Cardinality::ManyToOne) => 1,
            Some(Cardinality::OneToMany | Cardinality::ManyToMany) | None => r.u32_edge().max(1),
        });
        d.insert_relationship(RelDef {
            name,
            domain: r.opt_name(),
            range: r.opt_name(),
            cardinality,
            max_count,
            ..Default::default()
        });
    }
    for _ in 0..r.below(4) {
        let name = r.name();
        let ty = ["Text", "Int", "Float", "Bool", "DateTime", "Json"][r.below(6) as usize];
        d.property_defs.insert(
            name.clone(),
            PropertyDef {
                name,
                value_type: ty.into(),
                required: r.below(2) == 0,
                nullable: r.below(2) == 0,
                ..Default::default()
            },
        );
    }
    for _ in 0..r.below(4) {
        let mut m = mapping(&r.name(), &r.name(), &r.name());
        for _ in 0..r.below(3) {
            m.property_map.insert(r.name(), r.name());
        }
        m.identity = (0..r.below(3)).map(|_| r.name()).collect();
        for _ in 0..r.below(3) {
            m.links.push(LinkDef {
                name: r.name(),
                column: r.name(),
                target_source: r.name(),
                target_type: r.name(),
                target_column: r.name(),
                ..Default::default()
            });
        }
        for _ in 0..r.below(3) {
            let properties = (0..r.below(3)).map(|_| (r.name(), r.name())).collect();
            m.asserts.push(AssertDef {
                class: r.name(),
                key_column: r.name(),
                properties,
                rank: r.u32_edge(),
                ..Default::default()
            });
        }
        d.mappings.push(m);
    }
    d
}

/// Bend a random definition into one `validate` accepts: a namespace with a
/// visible character, at least one class, parents only among earlier classes
/// (a forest), properties and references only to things that exist.
fn make_valid(mut d: OntologyDef, r: &mut Rng) -> OntologyDef {
    d.namespace = format!("ns{}", d.namespace);
    if d.classes.is_empty() {
        let name = r.name();
        d.classes.insert(
            name.clone(),
            ClassDef {
                name,
                parent: None,
                description: None,
                properties: vec![],
                ..Default::default()
            },
        );
    }
    let names: Vec<String> = d.classes.keys().cloned().collect();
    for (i, n) in names.iter().enumerate() {
        let c = d.classes.get_mut(n).unwrap();
        c.parent = (i > 0 && r.below(2) == 0).then(|| names[r.below(i as u64) as usize].clone());
        c.properties.retain(|p| d.property_defs.contains_key(p));
    }
    let pick = |r: &mut Rng| names[r.below(names.len() as u64) as usize].clone();
    // a relationship is keyed by its domain, so a new domain means a re-insert
    for mut rd in std::mem::take(&mut d.relationships).into_values() {
        rd.domain = rd.domain.take().map(|_| pick(r));
        rd.range = rd.range.take().map(|_| pick(r));
        d.insert_relationship(rd);
    }
    for m in &mut d.mappings {
        m.class = pick(r);
    }
    d
}

fn iters() -> u64 {
    std::env::var("AIKOQL_FUZZ_ITERS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(500)
}

/// Any valid definition survives the codec unchanged, and its encoding is stable.
#[test]
fn current_codec_round_trip_is_stable() {
    for seed in 1..=iters() {
        let mut r = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
        let raw = random_def(&mut r);
        let def = make_valid(raw, &mut r);
        def.validate().unwrap_or_else(|e| {
            panic!("seed {seed}: the generator made an invalid definition: {e:?}")
        });
        let encoded = def.to_property_map();
        let decoded = OntologyDef::from_property_map(&encoded)
            .unwrap_or_else(|e| panic!("seed {seed}: a valid definition failed to decode: {e:?}"));
        assert_eq!(decoded, def, "seed {seed}: the codec lost or changed data");
        assert_eq!(
            decoded.to_property_map(),
            encoded,
            "seed {seed}: encoding is not stable"
        );
    }
}

/// Decoding accepts exactly what `validate` accepts: an invalid definition is
/// never stored and read back as if it were fine.
#[test]
fn decode_accepts_exactly_the_valid_definitions() {
    let (mut valid, mut invalid) = (0u64, 0u64);
    for seed in 1..=iters() {
        let mut r = Rng(seed.wrapping_mul(0xD1B5_4A32_D192_ED03) | 1);
        let def = random_def(&mut r);
        match (
            def.validate(),
            OntologyDef::from_property_map(&def.to_property_map()),
        ) {
            (Ok(()), Ok(back)) => {
                valid += 1;
                assert_eq!(
                    back, def,
                    "seed {seed}: a valid definition changed in the codec"
                );
            }
            (Err(_), Err(_)) => invalid += 1,
            (v, d) => panic!(
                "seed {seed}: validate says {v:?} but decode says {:?}",
                d.map(|_| "ok")
            ),
        }
    }
    assert!(
        invalid > 0,
        "the generator never produced an invalid definition: the law was not exercised"
    );
    let _ = valid;
}
