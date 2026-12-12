//! AIKOQL-005: system, ingestion and provenance columns are never ontology candidates.
//!
//! Fixture A of the remediation brief: a loader's table carries `_source_row_number` (with a
//! unique index) and `_source_record_hash` next to its business columns. Every generator that
//! reads a source schema (the draft, identity / link / merge suggestions, term proposals, the
//! columns a model is asked about) must behave exactly as if those columns were absent, report
//! what it left out (names and a reason, never a value), keep MongoDB's `_id`, and propose a
//! reserved column the operator re-admitted.

use aikoql_ingestion::proposal_adapters::{term_proposals, ProposalContext};
use aikoql_ingestion::{
    definition_from_sources, definition_from_sources_all, discover_connector_schema,
    excluded_columns, model_columns, suggest_identities, suggest_links, suggest_merges_counted,
    ConnectorMetadata, ContainerInfo, FieldInfo, IndexInfo, ReferenceInfo, SourceInput, NO_ADMIT,
};
use aikoql_kernel::KOID;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

type Admit = BTreeMap<String, Vec<String>>;

/// Fixture A: `raw_lgd_district` as the Fabric loader writes it, plus a parent table and a
/// child that points at the parent through a reserved column.
fn fabric() -> ConnectorMetadata {
    let mut m = discover_connector_schema(
        "postgres",
        "fabric",
        &[
            (
                "raw_lgd_district",
                &[
                    ("district_code", "text", false, true, false),
                    ("district_name", "text", false, true, false),
                    ("state_code", "text", false, true, false),
                    ("_source_row_number", "bigint", false, false, true),
                    ("_source_record_hash", "text", false, false, false),
                ][..],
            ),
            (
                "states",
                &[
                    ("state_code", "text", true, false, true),
                    ("state_name", "text", false, true, false),
                ][..],
            ),
            (
                "orders",
                &[
                    ("id", "integer", true, false, true),
                    ("_state_code", "text", false, true, false),
                    ("_customer_id", "integer", false, true, false),
                    // names the raw table's unique key, and expands an abbreviation (a term)
                    ("_source_row_number", "bigint", false, true, false),
                    ("_cust_amt", "integer", false, true, false),
                ][..],
            ),
            (
                "customers",
                &[
                    ("id", "integer", true, false, true),
                    ("name", "text", false, true, false),
                ][..],
            ),
        ],
        &[
            (
                "orders",
                &["_state_code"],
                "states",
                &["state_code"],
                Some("fk_state"),
            ),
            (
                "raw_lgd_district",
                &["state_code"],
                "states",
                &["state_code"],
                Some("fk_raw_state"),
            ),
        ],
    );
    // the loader's `create unique index on ... (_source_row_number)`
    let raw = &mut m.containers[0];
    raw.unique_groups = vec![vec!["_source_row_number".into()]];
    raw.indexes = vec![IndexInfo {
        name: "raw_lgd_district__source_row_number_idx".into(),
        columns: vec!["_source_row_number".into()],
        unique: true,
        method: Some("btree".into()),
        predicate: None,
    }];
    m
}

fn input<'a>(name: &'a str, kind: &'a str, meta: &'a ConnectorMetadata) -> SourceInput<'a> {
    SourceInput {
        name,
        kind,
        meta,
        admit: &NO_ADMIT,
    }
}

/// Every string anywhere in a JSON value.
fn strings(v: &Value, out: &mut BTreeSet<String>) {
    match v {
        Value::String(s) => {
            out.insert(s.clone());
        }
        Value::Array(a) => a.iter().for_each(|x| strings(x, out)),
        Value::Object(o) => o.iter().for_each(|(k, x)| {
            out.insert(k.clone());
            strings(x, out);
        }),
        _ => {}
    }
}

#[test]
fn a005_draft_leaves_out_reserved_columns_and_reports_them() {
    let meta = fabric();
    let draft = definition_from_sources(&[input("src_lgd", "postgres", &meta)], &[]);
    let mut seen = BTreeSet::new();
    strings(&draft.definition, &mut seen);
    for gone in [
        "_source_row_number",
        "_source_record_hash",
        "source_row_number",
        "source_record_hash",
        "_state_code",
        "_customer_id",
        "_cust_amt",
        "cust_amt",
    ] {
        assert!(!seen.contains(gone), "{gone} leaked into the draft");
    }
    for kept in ["district_code", "district_name", "state_code", "state_name"] {
        assert!(seen.contains(kept), "{kept} must stay a candidate");
    }
    // the loader's unique index is not the identity of the district
    let raw = draft.definition["mappings"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["physical_type"] == "src_lgd:raw_lgd_district")
        .unwrap();
    assert!(
        raw["identity"].as_array().is_none_or(|i| i.is_empty()),
        "{raw}"
    );
    let got: Vec<(String, String, String, &str)> = draft
        .excluded
        .iter()
        .map(|e| {
            (
                e.source.clone(),
                e.container.clone(),
                e.field.clone(),
                e.reason.as_str(),
            )
        })
        .collect();
    let row = |c: &str, f: &str| {
        (
            "src_lgd".to_string(),
            c.to_string(),
            f.to_string(),
            "reserved_prefix",
        )
    };
    assert_eq!(
        got,
        vec![
            row("orders", "_cust_amt"),
            row("orders", "_customer_id"),
            row("orders", "_source_row_number"),
            row("orders", "_state_code"),
            row("raw_lgd_district", "_source_record_hash"),
            row("raw_lgd_district", "_source_row_number"),
        ]
    );
    assert_eq!(
        excluded_columns(&[input("src_lgd", "postgres", &meta)]),
        draft.excluded
    );
}

#[test]
fn a005_no_suggestion_names_a_reserved_column() {
    let meta = fabric();
    let inputs = [input("src_lgd", "postgres", &meta)];
    let reserved = [
        "_source_row_number",
        "_source_record_hash",
        "_state_code",
        "_customer_id",
        "_cust_amt",
    ];
    for s in suggest_identities(&inputs) {
        for c in &s.columns {
            assert!(!reserved.contains(&c.as_str()), "identity on {c}: {s:?}");
        }
    }
    let ids: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for l in suggest_links(&inputs, &ids) {
        for r in reserved {
            assert!(!l.from.ends_with(r) && !l.to.ends_with(r), "{l:?}");
        }
    }
    // two loaded tables that share nothing but the loader's columns
    let a = loaded("raw_lgd_district", &["district_code", "district_name"]);
    let b = loaded("raw_udyam_unit", &["unit_id", "enterprise_name"]);
    let pair = [
        input("src_lgd", "postgres", &a),
        input("src_udyam", "postgres", &b),
    ];
    let (merges, _) = suggest_merges_counted(&pair);
    for m in &merges {
        for p in &m.properties {
            assert!(
                !p.a_field.starts_with('_') && !p.b_field.starts_with('_'),
                "{m:?}"
            );
        }
        for e in &m.evidence {
            assert!(!e.contains("_source_"), "{m:?}");
        }
    }
    assert!(
        merges.is_empty(),
        "loader columns alone are no evidence: {merges:?}"
    );
}

fn loaded(table: &str, business: &[&str]) -> ConnectorMetadata {
    let mut cols: Vec<(&str, &str, bool, bool, bool)> = business
        .iter()
        .map(|c| (*c, "text", false, true, false))
        .collect();
    cols.push(("_source_row_number", "bigint", false, false, true));
    cols.push(("_source_record_hash", "text", false, false, false));
    discover_connector_schema("postgres", "fabric", &[(table, &cols[..])], &[])
}

#[test]
fn a005_reserved_and_business_twins_do_not_collapse() {
    // `_source_row_number` canonicalises to `source_row_number`: the check runs on the physical name
    let meta = discover_connector_schema(
        "postgres",
        "db",
        &[(
            "ledger",
            &[
                ("id", "integer", true, false, true),
                ("source_row_number", "integer", false, true, false),
                ("_source_row_number", "bigint", false, false, true),
            ][..],
        )],
        &[],
    );
    let draft = definition_from_sources(&[input("s", "postgres", &meta)], &[]);
    let map = &draft.definition["mappings"][0]["property_map"];
    assert_eq!(map["source_row_number"], "source_row_number", "{map}");
    assert!(map.get("_source_row_number").is_none(), "{map}");
    assert_eq!(draft.excluded.len(), 1);
}

#[test]
fn a005_mongodb_id_stays_the_identity() {
    let meta = discover_connector_schema(
        "mongodb",
        "app",
        &[(
            "events",
            &[
                ("_id", "ObjectId", true, false, true),
                ("kind", "String", false, true, false),
                ("_ts", "Date", false, true, false),
            ][..],
        )],
        &[],
    );
    let inputs = [input("app", "mongodb", &meta)];
    let draft = definition_from_sources(&inputs, &[]);
    let m = &draft.definition["mappings"][0];
    assert_eq!(m["identity"], serde_json::json!(["_id"]), "{m}");
    assert!(m["property_map"].get("_ts").is_none(), "{m}");
    assert_eq!(
        draft
            .excluded
            .iter()
            .map(|e| e.field.as_str())
            .collect::<Vec<_>>(),
        ["_ts"]
    );
    assert!(suggest_identities(&inputs)
        .iter()
        .any(|s| s.columns == ["_id"]));
    // the same `_id` from a relational loader is a loader column
    let pg = discover_connector_schema(
        "postgres",
        "db",
        &[(
            "t",
            &[
                ("_id", "integer", true, false, true),
                ("name", "text", false, true, false),
            ][..],
        )],
        &[],
    );
    let d = definition_from_sources(&[input("pg", "postgres", &pg)], &[]);
    assert_eq!(d.excluded.len(), 1, "{:?}", d.excluded);
    assert!(d.definition["mappings"][0]["identity"]
        .as_array()
        .is_none_or(|i| i.is_empty()));
}

#[test]
fn a005_business_names_that_merely_sound_like_plumbing_stay() {
    let meta = discover_connector_schema(
        "postgres",
        "db",
        &[(
            "feeds",
            &[
                ("id", "integer", true, false, true),
                ("source", "text", false, true, false),
                ("labels", "text", false, true, false),
                ("rel:x", "text", false, true, false),
                ("record_hash", "text", false, true, false),
                ("ingested_at", "timestamp", false, true, false),
                ("\u{FF3F}fullwidth", "text", false, true, false),
                ("\u{200B}_zero_width", "text", false, true, false),
            ][..],
        )],
        &[],
    );
    let draft = definition_from_sources(&[input("s", "postgres", &meta)], &[]);
    assert!(draft.excluded.is_empty(), "{:?}", draft.excluded);
    let map = draft.definition["mappings"][0]["property_map"]
        .as_object()
        .unwrap();
    assert_eq!(map.len(), 8, "{map:?}");
}

#[test]
fn a005_operator_readmits_a_reserved_column_by_exact_name() {
    let meta = fabric();
    let admit: Admit = [(
        "raw_lgd_district".to_string(),
        vec![
            "_source_record_hash".to_string(),
            "_SOURCE_ROW_NUMBER".to_string(),
        ],
    )]
    .into();
    let inputs = [SourceInput {
        name: "src_lgd",
        kind: "postgres",
        meta: &meta,
        admit: &admit,
    }];
    let draft = definition_from_sources(&inputs, &[]);
    let raw = draft.definition["mappings"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["physical_type"] == "src_lgd:raw_lgd_district")
        .unwrap();
    assert!(
        raw["property_map"].get("_source_record_hash").is_some(),
        "{raw}"
    );
    // the case variant names another column: `_source_row_number` stays out
    assert!(
        raw["property_map"].get("_source_row_number").is_none(),
        "{raw}"
    );
    let fields: Vec<&str> = draft.excluded.iter().map(|e| e.field.as_str()).collect();
    assert_eq!(
        fields,
        [
            "_cust_amt",
            "_customer_id",
            "_source_row_number",
            "_state_code",
            "_source_row_number"
        ]
    );
}

#[test]
fn a005_terms_and_model_columns_skip_reserved_columns() {
    let meta = fabric();
    let inputs = [input("src_lgd", "postgres", &meta)];
    for g in model_columns(&inputs) {
        assert!(
            !g.field.starts_with('_'),
            "asked the model about {}",
            g.field
        );
    }
    let snaps: BTreeMap<String, String> = [("src_lgd".to_string(), "fp".to_string())].into();
    let ctx = ProposalContext {
        tenant: None,
        namespace: "sources",
        run: KOID([1; 16]),
        created_at: 1,
        sources: &inputs,
        snapshots: &snaps,
    };
    let text = format!("{:?}", term_proposals(&ctx).unwrap());
    assert!(
        !text.contains("_source_") && !text.contains("_cust_amt"),
        "{text}"
    );
}

#[test]
fn a005_declared_identity_on_a_reserved_column_is_refused_with_a_warning() {
    let meta = fabric();
    let ids: BTreeMap<String, Vec<String>> = [(
        "src_lgd.raw_lgd_district".to_string(),
        vec!["_source_row_number".to_string()],
    )]
    .into();
    let draft =
        definition_from_sources_all(&[input("src_lgd", "postgres", &meta)], &[], &ids, &[], &[]);
    let raw = draft.definition["mappings"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["physical_type"] == "src_lgd:raw_lgd_district")
        .unwrap();
    assert!(
        raw["identity"].as_array().is_none_or(|i| i.is_empty()),
        "{raw}"
    );
    assert!(
        draft
            .warnings
            .iter()
            .any(|w| w.contains("src_lgd.raw_lgd_district")),
        "{:?}",
        draft.warnings
    );
}

// ---- seeded fuzz: the business view equals the schema with the reserved columns absent ----

struct Rng(u64);
impl Rng {
    fn next(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % n.max(1)
    }
}

const PARTS: [&str; 16] = [
    "_", "id", "Id", "_id", "source", "row", "\u{FF3F}", "\u{200B}", "customer", "code", "é", ".",
    "-", "\n", "hash", "name",
];

fn name(r: &mut Rng) -> String {
    let mut n: String = (0..(1 + r.next(3)))
        .map(|_| PARTS[r.next(PARTS.len() as u64) as usize])
        .collect();
    if r.next(15) == 0 {
        n = n.repeat(60);
    }
    n
}

fn random_schema(r: &mut Rng, kind: &str) -> ConnectorMetadata {
    let mut containers: Vec<ContainerInfo> = Vec::new();
    for ci in 0..(1 + r.next(3)) {
        let mut fields: Vec<FieldInfo> = Vec::new();
        for _ in 0..(1 + r.next(6)) {
            let n = name(r);
            if fields.iter().any(|f| f.name == n) {
                continue;
            }
            fields.push(FieldInfo {
                name: n,
                data_type: ["text", "integer", "bigint", "String", "Int32"][r.next(5) as usize]
                    .into(),
                is_primary_key: r.next(4) == 0,
                nullable: r.next(2) == 0,
                is_unique: r.next(4) == 0,
                ..Default::default()
            });
        }
        let pick = |r: &mut Rng, fields: &[FieldInfo]| {
            fields[r.next(fields.len() as u64) as usize].name.clone()
        };
        let unique_groups = (0..r.next(3))
            .map(|_| (0..(1 + r.next(2))).map(|_| pick(r, &fields)).collect())
            .collect();
        let indexes = (0..r.next(2))
            .map(|i| IndexInfo {
                name: format!("ix{i}"),
                columns: vec![pick(r, &fields)],
                unique: r.next(2) == 0,
                method: None,
                predicate: None,
            })
            .collect();
        containers.push(ContainerInfo {
            name: format!(
                "{}{ci}",
                ["t", "_t", "orders", "customer"][r.next(4) as usize]
            ),
            fields,
            unique_groups,
            indexes,
            ..Default::default()
        });
    }
    let mut references = Vec::new();
    for _ in 0..r.next(4) {
        let a = r.next(containers.len() as u64) as usize;
        let b = r.next(containers.len() as u64) as usize;
        let fa = &containers[a].fields;
        let fb = &containers[b].fields;
        references.push(ReferenceInfo {
            from_container: containers[a].name.clone(),
            from_fields: vec![fa[r.next(fa.len() as u64) as usize].name.clone()],
            to_container: containers[b].name.clone(),
            to_fields: vec![fb[r.next(fb.len() as u64) as usize].name.clone()],
            name: Some("fk".into()),
        });
    }
    ConnectorMetadata {
        connector_type: kind.into(),
        label: "db".into(),
        containers,
        references,
        ..Default::default()
    }
}

/// The oracle, written apart from the code under test: the reserved columns physically absent,
/// with every key, index and reference that named one.
fn without_reserved(m: &ConnectorMetadata, kind: &str, admit: &Admit) -> ConnectorMetadata {
    let mut out = m.clone();
    let gone = |c: &str, f: &str| {
        f.starts_with('_')
            && !(kind == "mongodb" && f == "_id")
            && !admit.get(c).is_some_and(|cols| cols.iter().any(|x| x == f))
    };
    let names: BTreeMap<String, BTreeSet<String>> = m
        .containers
        .iter()
        .map(|c| {
            (
                c.name.clone(),
                c.fields
                    .iter()
                    .filter(|f| gone(&c.name, &f.name))
                    .map(|f| f.name.clone())
                    .collect(),
            )
        })
        .collect();
    let hit = |c: &str, cols: &[String]| {
        names
            .get(c)
            .is_some_and(|g| cols.iter().any(|x| g.contains(x)))
    };
    for c in &mut out.containers {
        let n = c.name.clone();
        // a primary key that held a left-out column is no key at all
        let key_cut = c
            .fields
            .iter()
            .any(|f| f.is_primary_key && gone(&n, &f.name));
        c.fields.retain(|f| !gone(&n, &f.name));
        if key_cut {
            c.fields.iter_mut().for_each(|f| f.is_primary_key = false);
        }
        c.unique_groups.retain(|g| !hit(&n, g));
        c.indexes.retain(|i| !hit(&n, &i.columns));
    }
    out.references
        .retain(|r| !hit(&r.from_container, &r.from_fields) && !hit(&r.to_container, &r.to_fields));
    out
}

#[test]
fn a005_fuzz_every_generator_behaves_as_if_reserved_columns_were_absent() {
    let mut r = Rng(0xA005_5EED);
    let kinds = ["postgres", "mongodb", "sqlite", "neo4j"];
    for case in 0..300 {
        let (ka, kb) = (kinds[r.next(4) as usize], kinds[r.next(4) as usize]);
        let (a, b) = (random_schema(&mut r, ka), random_schema(&mut r, kb));
        let mut admit_a = Admit::new();
        if r.next(3) == 0 {
            let c = &a.containers[0];
            let f = &c.fields[r.next(c.fields.len() as u64) as usize];
            admit_a.insert(c.name.clone(), vec![f.name.clone()]);
        }
        let (a2, b2) = (
            without_reserved(&a, ka, &admit_a),
            without_reserved(&b, kb, &NO_ADMIT),
        );
        let full = [
            SourceInput {
                name: "a",
                kind: ka,
                meta: &a,
                admit: &admit_a,
            },
            input("b", kb, &b),
        ];
        // the re-admitted column is still in the oracle's schema, and still admitted there
        let bare = [
            SourceInput {
                name: "a",
                kind: ka,
                meta: &a2,
                admit: &admit_a,
            },
            input("b", kb, &b2),
        ];
        let ctx = format!("case {case}: {a:?} / {b:?}");
        let d_full = definition_from_sources(&full, &[]);
        let d_bare = definition_from_sources(&bare, &[]);
        assert_eq!(d_full.definition, d_bare.definition, "{ctx}");
        assert_eq!(d_full.warnings, d_bare.warnings, "{ctx}");
        assert!(d_bare.excluded.is_empty(), "{ctx}");
        // a container whose primary key held a left-out column: only a key the source declares
        // apart from it (a unique constraint) is proposed, never a guess from names (the oracle
        // cannot tell); every other container as if absent
        let cut: BTreeSet<String> = [("a", &a, &a2), ("b", &b, &b2)]
            .iter()
            .flat_map(|(s, m, m2)| {
                m.containers
                    .iter()
                    .zip(&m2.containers)
                    .filter(|(c, c2)| {
                        c.fields.iter().any(|f| {
                            f.is_primary_key && !c2.fields.iter().any(|g| g.name == f.name)
                        })
                    })
                    .map(move |(c, _)| format!("{s}.{}", c.name))
            })
            .collect();
        let (ids_full, ids_bare) = (suggest_identities(&full), suggest_identities(&bare));
        for s in ids_full.iter().filter(|s| cut.contains(&s.container)) {
            assert!(s.declared || s.columns.is_empty(), "{ctx}: {s:?}");
        }
        let kept = |v: &[_]| -> String {
            let v: Vec<&aikoql_ingestion::IdentitySuggestion> = v
                .iter()
                .filter(|s: &&aikoql_ingestion::IdentitySuggestion| !cut.contains(&s.container))
                .collect();
            format!("{v:?}")
        };
        assert_eq!(kept(&ids_full), kept(&ids_bare), "{ctx}");
        let ids = BTreeMap::new();
        assert_eq!(
            format!("{:?}", suggest_links(&full, &ids)),
            format!("{:?}", suggest_links(&bare, &ids)),
            "{ctx}"
        );
        assert_eq!(
            format!("{:?}", suggest_merges_counted(&full)),
            format!("{:?}", suggest_merges_counted(&bare)),
            "{ctx}"
        );
        assert_eq!(
            format!("{:?}", model_columns(&full)),
            format!("{:?}", model_columns(&bare)),
            "{ctx}"
        );
        // the report: exactly the columns the oracle removed, each once
        let want: BTreeSet<(String, String, String)> = [("a", &a, &a2), ("b", &b, &b2)]
            .iter()
            .flat_map(|(s, m, m2)| {
                m.containers
                    .iter()
                    .zip(&m2.containers)
                    .flat_map(move |(c, c2)| {
                        c.fields
                            .iter()
                            .filter(move |f| !c2.fields.iter().any(|g| g.name == f.name))
                            .map(move |f| (s.to_string(), c.name.clone(), f.name.clone()))
                    })
            })
            .collect();
        let got: Vec<(String, String, String)> = d_full
            .excluded
            .iter()
            .map(|e| (e.source.clone(), e.container.clone(), e.field.clone()))
            .collect();
        assert_eq!(got.len(), want.len(), "{ctx}");
        assert_eq!(got.into_iter().collect::<BTreeSet<_>>(), want, "{ctx}");
    }
}

/// PR #76 review: every public generator that reads sources (a `pub fn` of this crate taking
/// `SourceInput`s) is listed with the test that proves it reads the business view, or why it
/// proposes nothing. A new generator fails here until it is added, with its test.
#[test]
fn a005_every_generator_that_reads_sources_is_covered() {
    const FUZZ: &str = "a005_fuzz_every_generator_behaves_as_if_reserved_columns_were_absent";
    let covered: BTreeMap<&str, &str> = BTreeMap::from([
        ("definition_from_sources", FUZZ),
        // the three wrap definition_from_sources_all, which builds the business view
        ("definition_from_sources_keyed", FUZZ),
        ("definition_from_sources_with", FUZZ),
        (
            "definition_from_sources_all",
            "a005_declared_identity_on_a_reserved_column_is_refused_with_a_warning",
        ),
        ("suggest_identities", FUZZ),
        ("suggest_links", FUZZ),
        ("suggest_merges", FUZZ),
        ("suggest_merges_counted", FUZZ),
        ("model_columns", FUZZ),
        (
            "excluded_columns",
            "a005_draft_leaves_out_reserved_columns_and_reports_them",
        ),
        // reads only the container names of what is already published; proposes nothing
        ("published_view", "-"),
    ]);
    let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut found = BTreeSet::new();
    let mut dirs = vec![src];
    while let Some(d) = dirs.pop() {
        for e in std::fs::read_dir(&d).unwrap() {
            let p = e.unwrap().path();
            if p.is_dir() {
                dirs.push(p);
            } else if p.extension().is_some_and(|x| x == "rs") {
                let text = std::fs::read_to_string(&p).unwrap();
                for (at, _) in text.match_indices("pub fn ") {
                    let rest = &text[at + 7..];
                    let name: String = rest
                        .chars()
                        .take_while(|c| c.is_alphanumeric() || *c == '_')
                        .collect();
                    let params = rest.split_once('(').map(|(_, r)| r).unwrap_or("");
                    let params = params.split_once(')').map(|(p, _)| p).unwrap_or("");
                    if params.contains("SourceInput") {
                        found.insert(name);
                    }
                }
            }
        }
    }
    let listed: BTreeSet<String> = covered.keys().map(|k| k.to_string()).collect();
    assert_eq!(
        found, listed,
        "a generator that reads sources is missing from the table"
    );
    let this = std::fs::read_to_string(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/system_columns.rs"),
    )
    .unwrap();
    for test in covered.values().filter(|t| **t != "-") {
        assert!(
            this.contains(&format!("fn {test}()")),
            "no test named {test}"
        );
    }
}

/// PR #76 review: nothing in the business view names a left-out column — fields, unique groups,
/// indexes, both ends of a reference, the container profile's unprofiled and PII entries — so
/// no metadata a generator reads can bring one back. Checked on the serialized whole, so a new
/// metadata field that names columns fails here until `business_schema` filters it.
#[test]
fn a005_business_schema_names_no_left_out_column_anywhere() {
    let mut m = fabric();
    m.references.push(ReferenceInfo {
        name: Some("fk_back".into()),
        from_container: "states".into(),
        from_fields: vec!["state_code".into()],
        to_container: "orders".into(),
        to_fields: vec!["_state_code".into()],
    });
    m.containers[0].profile = Some(
        serde_json::from_value(serde_json::json!({
            "method": "sample",
            "rows_read": 3,
            "budget": {"rows": 3, "bytes": 0, "ms": 0},
            "capabilities": [],
            "unprofiled": {"_source_record_hash": "budget", "district_code": "budget"},
            "pii": {"_source_row_number": [
                {"class": "email", "basis": "name", "detector": "d", "version": "1"}
            ]},
        }))
        .unwrap(),
    );
    let (view, gone) = aikoql_ingestion::business_schema("fabric", "postgres", &m, &NO_ADMIT);
    assert!(!gone.is_empty());
    let mut names = BTreeSet::new();
    strings(&serde_json::to_value(view.as_ref()).unwrap(), &mut names);
    for e in &gone {
        assert!(
            !names.contains(&e.field),
            "{} still named: {names:?}",
            e.field
        );
    }
    // what is not left out stays
    assert!(names.contains("district_code") && names.contains("fk_raw_state"));
}
