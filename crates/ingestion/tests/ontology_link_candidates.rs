//! Link candidates within one source, before any value is checked: each one ties a child's columns
//! to a parent's unique key by name, or (for text identifiers) by its profile alone. Structural
//! safeguards decide what may become a candidate; verification decides what it is worth.

use aikoql_ingestion::{
    junction_tables, link_candidates, ConnectorMetadata, ContainerInfo, FieldInfo, FieldProfile,
    LinkCandidate, TypeCandidate,
};
use std::collections::BTreeMap;

/// (name, declared type, primary key)
type Col<'a> = (&'a str, &'a str, bool);

fn table(name: &str, cols: &[Col]) -> ContainerInfo {
    ContainerInfo {
        name: name.into(),
        fields: cols
            .iter()
            .map(|(n, t, pk)| FieldInfo {
                name: n.to_string(),
                data_type: t.to_string(),
                is_primary_key: *pk,
                ..Default::default()
            })
            .collect(),
        ..Default::default()
    }
}

fn meta(tables: Vec<ContainerInfo>) -> ConnectorMetadata {
    ConnectorMetadata {
        connector_type: "sqlite".into(),
        label: "db".into(),
        containers: tables,
        ..Default::default()
    }
}

/// Every container's primary-key columns, as the identities the server passes.
fn keys(m: &ConnectorMetadata) -> BTreeMap<String, Vec<String>> {
    m.containers
        .iter()
        .filter_map(|c| {
            let k: Vec<String> = c
                .fields
                .iter()
                .filter(|f| f.is_primary_key)
                .map(|f| f.name.clone())
                .collect();
            (!k.is_empty()).then(|| (c.name.clone(), k))
        })
        .collect()
}

fn found(m: &ConnectorMetadata) -> Vec<(String, String, String, String)> {
    let (c, _) = link_candidates(m, &keys(m), 1000);
    c.iter().map(flat).collect()
}

fn flat(c: &LinkCandidate) -> (String, String, String, String) {
    (
        c.child.clone(),
        c.child_cols.join("+"),
        c.parent.clone(),
        c.parent_cols.join("+"),
    )
}

fn t(a: &str, b: &str, c: &str, d: &str) -> (String, String, String, String) {
    (a.into(), b.into(), c.into(), d.into())
}

fn profiled(mut c: ContainerInfo, col: &str, distinct: u64, types: &[&str]) -> ContainerInfo {
    let f = c.fields.iter_mut().find(|f| f.name == col).unwrap();
    f.profile = Some(FieldProfile {
        samples: 100,
        distinct: Some(distinct),
        semantic_types: Some(
            types
                .iter()
                .map(|t| -> TypeCandidate {
                    serde_json::from_value(serde_json::json!(
                        {"type": t, "matched": 1, "of": 1, "detector": "test", "version": "1"}
                    ))
                    .unwrap()
                })
                .collect(),
        ),
        ..Default::default()
    });
    c
}

#[test]
fn a_shared_key_name_links_to_the_table_the_name_belongs_to() {
    let m = meta(vec![
        table("player", &[("player_id", "integer", true)]),
        table("hall_of_fame", &[("player_id", "integer", true)]),
        table(
            "fielding",
            &[("player_id", "integer", false), ("pos", "text", false)],
        ),
    ]);
    let got = found(&m);
    assert!(
        got.contains(&t("fielding", "player_id", "player", "player_id")),
        "{got:?}"
    );
    assert!(
        !got.iter()
            .any(|g| g.0 == "fielding" && g.2 == "hall_of_fame"),
        "{got:?}"
    );
}

#[test]
fn a_generic_key_name_is_never_a_name_match() {
    let m = meta(vec![
        table("artists", &[("id", "integer", true)]),
        table(
            "albums",
            &[("id", "integer", true), ("artist_id", "integer", false)],
        ),
    ]);
    assert_eq!(found(&m), [t("albums", "artist_id", "artists", "id")]);
}

#[test]
fn a_role_before_the_key_is_the_predicate() {
    let m = meta(vec![
        table("staff", &[("staff_id", "integer", true)]),
        table("club", &[("club_id", "integer", true)]),
        table(
            "fault_log",
            &[
                ("recorded_by_staff_id", "integer", false),
                ("club_id_2", "integer", false),
            ],
        ),
    ]);
    let (c, _) = link_candidates(&m, &keys(&m), 1000);
    let staff = c.iter().find(|c| c.parent == "staff").unwrap();
    assert_eq!(staff.child_cols, ["recorded_by_staff_id"]);
    assert_eq!(staff.predicate, "recorded_by");
    let club = c.iter().find(|c| c.parent == "club").unwrap();
    assert_eq!(club.child_cols, ["club_id_2"]);
    assert_eq!(club.predicate, "club");
}

#[test]
fn a_column_named_for_the_class_links_to_its_generic_key() {
    let m = meta(vec![
        table("swimmer", &[("id", "integer", true)]),
        table("team", &[("team_id", "integer", true)]),
        table(
            "record",
            &[("swimmer_id", "integer", false), ("team", "integer", false)],
        ),
    ]);
    let got = found(&m);
    assert!(
        got.contains(&t("record", "swimmer_id", "swimmer", "id")),
        "{got:?}"
    );
    assert!(
        got.contains(&t("record", "team", "team", "team_id")),
        "{got:?}"
    );
}

#[test]
fn a_composite_key_named_in_full_is_one_candidate() {
    let m = meta(vec![
        table(
            "block",
            &[
                ("blockfloor", "integer", true),
                ("blockcode", "integer", true),
            ],
        ),
        table(
            "on_call",
            &[
                ("nurse", "integer", false),
                ("blockcode", "integer", false),
                ("blockfloor", "integer", false),
            ],
        ),
    ]);
    let (c, _) = link_candidates(&m, &keys(&m), 1000);
    let composite: Vec<_> = c.iter().filter(|c| c.parent == "block").collect();
    assert_eq!(composite.len(), 1, "{c:?}");
    // the child's columns follow the parent's key order
    assert_eq!(composite[0].parent_cols, ["blockfloor", "blockcode"]);
    assert_eq!(composite[0].child_cols, ["blockfloor", "blockcode"]);
}

#[test]
fn a_table_keyed_by_two_references_is_a_junction() {
    let m = meta(vec![
        table("posts", &[("post_id", "integer", true)]),
        table("tags", &[("tag_id", "integer", true)]),
        table(
            "post_tags",
            &[("post_id", "integer", true), ("tag_id", "integer", true)],
        ),
        table(
            "notes",
            &[
                ("note_id", "integer", true),
                ("post_id", "integer", false),
                ("tag_id", "integer", false),
            ],
        ),
    ]);
    let k = keys(&m);
    let (c, _) = link_candidates(&m, &k, 1000);
    assert_eq!(junction_tables(&k, &c), ["post_tags"]);
}

#[test]
fn an_integer_pair_with_no_name_tie_is_never_a_candidate() {
    let m = meta(vec![
        table("faculty", &[("fac_id", "integer", true)]),
        table(
            "student",
            &[("stu_id", "integer", true), ("rank", "integer", false)],
        ),
    ]);
    let m = meta(vec![
        profiled(m.containers[0].clone(), "fac_id", 50, &["identifier"]),
        profiled(m.containers[1].clone(), "rank", 40, &["identifier"]),
    ]);
    assert_eq!(found(&m), Vec::<(String, String, String, String)>::new());
}

#[test]
fn a_text_identifier_pair_is_a_value_candidate_only_with_enough_distinct_values() {
    let base = meta(vec![
        table("devices", &[("serial", "text", true)]),
        table(
            "readings",
            &[("reading_id", "integer", true), ("unit_ref", "text", false)],
        ),
    ]);
    let with = |distinct| {
        meta(vec![
            profiled(base.containers[0].clone(), "serial", 80, &["identifier"]),
            profiled(
                base.containers[1].clone(),
                "unit_ref",
                distinct,
                &["identifier"],
            ),
        ])
    };
    assert_eq!(
        found(&with(1)),
        Vec::<(String, String, String, String)>::new()
    );
    let m = with(12);
    let (c, _) = link_candidates(&m, &keys(&m), 1000);
    assert_eq!(
        c.iter().map(flat).collect::<Vec<_>>(),
        [t("readings", "unit_ref", "devices", "serial")]
    );
    assert_eq!(c[0].rule, "values");
}

#[test]
fn an_enumeration_or_boolean_child_is_never_a_value_candidate() {
    let base = meta(vec![
        table("devices", &[("serial", "text", true)]),
        table(
            "readings",
            &[("reading_id", "integer", true), ("kind", "text", false)],
        ),
    ]);
    for ty in ["enumeration", "boolean"] {
        let m = meta(vec![
            profiled(base.containers[0].clone(), "serial", 80, &["identifier"]),
            profiled(base.containers[1].clone(), "kind", 12, &["identifier", ty]),
        ]);
        assert_eq!(
            found(&m),
            Vec::<(String, String, String, String)>::new(),
            "{ty}"
        );
    }
}

#[test]
fn the_target_must_be_a_unique_key() {
    let m = meta(vec![
        table(
            "staff",
            &[("row", "integer", true), ("staff_id", "integer", false)],
        ),
        table("log", &[("staff_id", "integer", false)]),
    ]);
    assert_eq!(found(&m), Vec::<(String, String, String, String)>::new());
}

#[test]
fn declared_types_that_cannot_compare_are_never_a_candidate() {
    let m = meta(vec![
        table("staff", &[("staff_id", "integer", true)]),
        table("log", &[("staff_id", "blob", false)]),
    ]);
    assert_eq!(found(&m), Vec::<(String, String, String, String)>::new());
}

#[test]
fn a_column_never_links_to_its_own_key() {
    let m = meta(vec![table(
        "employee",
        &[
            ("employee_id", "integer", true),
            ("manager_employee_id", "integer", false),
        ],
    )]);
    assert_eq!(
        found(&m),
        [t(
            "employee",
            "manager_employee_id",
            "employee",
            "employee_id"
        )]
    );
}

#[test]
fn past_the_cap_candidates_are_cut_and_counted() {
    let mut tables = vec![table("staff", &[("staff_id", "integer", true)])];
    for i in 0..10 {
        tables.push(table(&format!("log{i}"), &[("staff_id", "integer", false)]));
    }
    let m = meta(tables);
    let (c, cut) = link_candidates(&m, &keys(&m), 4);
    assert_eq!((c.len(), cut), (4, 6));
}

#[test]
fn bounded_candidate_queue_returns_exact_ranked_prefix_even_for_ties() {
    let mut tables = Vec::new();
    for i in 0..50 {
        tables.push(table(
            &format!("parent_{i:02}"),
            &[("shared_id", "integer", true)],
        ));
    }
    tables.push(table("logs", &[("shared_id", "integer", false)]));
    let m = meta(tables);
    let k = keys(&m);
    let (all, cut_all) = link_candidates(&m, &k, 10_000);
    assert_eq!(cut_all, 0);
    for cap in [0, 1, 7, 25] {
        let (limited, cut) = link_candidates(&m, &k, cap);
        assert_eq!(limited, all[..cap.min(all.len())]);
        assert_eq!(limited.len() + cut, all.len());
    }
}

struct Rng(u64);
impl Rng {
    fn below(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D) % n
    }
}

#[test]
fn seeded_schemas_give_bounded_deterministic_candidates_in_any_order() {
    const NAMES: &[&str] = &[
        "id",
        "staff_id",
        "staff",
        "team_id",
        "team",
        "club_id_2",
        "by_staff_id",
        "post_id",
        "tag_id",
        "code",
        "x",
    ];
    const TYPES: &[&str] = &["integer", "text", "", "real", "blob"];
    const TABLES: &[&str] = &[
        "staff",
        "team",
        "teams",
        "club",
        "posts",
        "tags",
        "post_tags",
    ];
    let iters = std::env::var("AIKOQL_FUZZ_ITERS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(300);
    for seed in 1..=iters {
        let mut r = Rng(seed);
        let picked: Vec<&str> = TABLES.iter().copied().filter(|_| r.below(3) > 0).collect();
        let tables: Vec<ContainerInfo> = picked
            .iter()
            .map(|name| {
                let mut cols: Vec<Col> = Vec::new();
                for n in NAMES {
                    if r.below(3) == 0 && !cols.iter().any(|c| c.0 == *n) {
                        let ty = TYPES[r.below(TYPES.len() as u64) as usize];
                        let pk = r.below(4) == 0;
                        cols.push((n, ty, pk));
                    }
                }
                table(name, &cols)
            })
            .collect();
        let m = meta(tables.clone());
        let k = keys(&m);
        let (a, cut) = link_candidates(&m, &k, 25);
        assert!(a.len() <= 25, "seed {seed}");
        assert!(cut == 0 || a.len() == 25, "seed {seed}");
        for c in &a {
            assert_eq!(k.get(&c.parent), Some(&c.parent_cols), "seed {seed}: {c:?}");
            assert_eq!(c.child_cols.len(), c.parent_cols.len(), "seed {seed}");
            assert!(
                c.child != c.parent || c.child_cols != c.parent_cols,
                "seed {seed}: {c:?}"
            );
        }
        let mut shuffled = tables;
        shuffled.reverse();
        for t in &mut shuffled {
            t.fields.reverse();
        }
        let (b, cut_b) = link_candidates(&meta(shuffled), &k, 25);
        assert_eq!(
            (a.iter().map(flat).collect::<Vec<_>>(), cut),
            (b.iter().map(flat).collect::<Vec<_>>(), cut_b),
            "seed {seed}"
        );
    }
}

#[test]
fn compact_owned_key_beats_an_unrelated_shared_key() {
    let m = meta(vec![
        table("accounts", &[("accid", "integer", true)]),
        table("archives", &[("accid", "integer", true)]),
        table("transactions", &[("accid", "integer", false)]),
    ]);
    let got = found(&m);
    assert!(got.contains(&t("transactions", "accid", "accounts", "accid")));
    assert!(!got.contains(&t("transactions", "accid", "archives", "accid")));
}

#[test]
fn role_qualified_mixed_affinity_id_needs_exact_evidence() {
    let m = meta(vec![
        table("locations", &[("location_code", "text", true)]),
        table(
            "trips",
            &[
                ("start_location", "integer", false),
                ("count", "integer", false),
            ],
        ),
    ]);
    let (candidates, _) = link_candidates(&m, &keys(&m), 100);
    let candidate = candidates
        .iter()
        .find(|c| c.child_cols == ["start_location"])
        .unwrap();
    assert_eq!(candidate.parent, "locations");
    assert!(candidate.requires_exact_evidence());
    assert!(!candidates.iter().any(|c| c.child_cols == ["count"]));
}
