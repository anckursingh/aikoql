//! Verification checks each candidate against the values its source's profile already read. A
//! child value is called dangling only against a parent read in full, or by the engine itself
//! through a bounded probe; anything else is unknown, never a miss. What comes out holds names,
//! counts and ratios, never a value.

use aikoql_ingestion::{
    link_candidates, link_json, recover_complete_candidates, recover_role_companions,
    recover_sampled_alternates, verify_links, verify_links_with_coverage, Cardinality,
    ConnectorMetadata, ContainerInfo, FieldInfo, KeptRows, KeyProbe, LinkCandidate, LinkStatus,
    Probed, VerifyInput,
};
use std::collections::BTreeMap;
use std::time::{Duration, Instant};

const CUT: usize = 64;

fn table(name: &str, cols: &[(&str, &str, bool)]) -> ContainerInfo {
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

fn rows(cols: &[&str], vals: Vec<Vec<Option<String>>>, complete: bool) -> KeptRows {
    KeptRows {
        columns: cols.iter().map(|c| c.to_string()).collect(),
        rows: vals,
        complete,
    }
}

fn ints(r: std::ops::Range<u64>) -> Vec<Vec<Option<String>>> {
    r.map(|i| vec![Some(i.to_string())]).collect()
}

/// Records every probe; answers with `answer` (Found(n) is replaced by how many it was asked).
struct Fake {
    answer: Probed,
    asked: Vec<(String, Vec<String>, Vec<Vec<String>>)>,
}

impl Fake {
    fn new(answer: Probed) -> Fake {
        Fake {
            answer,
            asked: Vec::new(),
        }
    }
}

impl KeyProbe for Fake {
    fn probe(&mut self, parent: &str, key: &[String], tuples: &[Vec<String>], _ms: u64) -> Probed {
        self.asked
            .push((parent.into(), key.to_vec(), tuples.to_vec()));
        match self.answer {
            Probed::Found(_) => Probed::Found(tuples.len() as u64),
            other => other,
        }
    }
}

struct Case {
    meta: ConnectorMetadata,
    kept: BTreeMap<String, KeptRows>,
    excluded: Vec<(String, String)>,
}

impl Case {
    fn new(meta: ConnectorMetadata) -> Case {
        Case {
            meta,
            kept: BTreeMap::new(),
            excluded: Vec::new(),
        }
    }

    fn keep(mut self, container: &str, r: KeptRows) -> Case {
        self.kept.insert(container.into(), r);
        self
    }

    fn candidates(&self) -> Vec<LinkCandidate> {
        link_candidates(&self.meta, &keys(&self.meta), 1000).0
    }

    fn run(
        &self,
        probe: &mut dyn KeyProbe,
        max_probes: usize,
        deadline: Instant,
    ) -> aikoql_ingestion::Verified {
        self.run_candidates(probe, max_probes, deadline, &self.candidates())
    }

    fn run_candidates(
        &self,
        probe: &mut dyn KeyProbe,
        max_probes: usize,
        deadline: Instant,
        candidates: &[LinkCandidate],
    ) -> aikoql_ingestion::Verified {
        let excluded = |t: &str, c: &str| self.excluded.iter().any(|(a, b)| a == t && b == c);
        verify_links(
            &VerifyInput {
                source: "db",
                meta: &self.meta,
                keys: &keys(&self.meta),
                kept: &self.kept,
                max_chars: CUT,
                excluded: &excluded,
                observed_at: 42,
                deadline,
                max_probes,
                ms: 1_000,
            },
            candidates,
            probe,
        )
    }

    fn verify(&self, probe: &mut dyn KeyProbe) -> aikoql_ingestion::Verified {
        self.run(probe, 100, Instant::now() + Duration::from_secs(60))
    }
}

fn orders() -> ConnectorMetadata {
    meta(vec![
        table("customers", &[("customer_id", "integer", true)]),
        table(
            "orders",
            &[
                ("order_id", "integer", true),
                ("customer_id", "integer", false),
            ],
        ),
    ])
}

fn abbreviated_case() -> Case {
    let m = meta(vec![
        table("customers", &[("id", "integer", true)]),
        table("custodians", &[("id", "integer", true)]),
        table("orders", &[("cust_id", "integer", false)]),
    ]);
    Case::new(m)
        .keep("customers", rows(&["id"], ints(100..130), true))
        .keep("custodians", rows(&["id"], ints(500..530), true))
        .keep("orders", rows(&["cust_id"], ints(101..121), true))
}

#[test]
fn an_abbreviated_reference_requires_exact_unambiguous_value_evidence() {
    let case = abbreviated_case();
    let v = case.verify(&mut Fake::new(Probed::Unsupported));
    assert!(
        v.links.iter().any(|link| {
            link.from == "db.orders.cust_id"
                && link.to == "db.customers.id"
                && link
                    .detail
                    .as_ref()
                    .is_some_and(|d| d.status == LinkStatus::Verified)
        }),
        "{:?}",
        v.links
    );

    let ambiguous = case.keep("custodians", rows(&["id"], ints(100..130), true));
    let v = ambiguous.verify(&mut Fake::new(Probed::Unsupported));
    assert!(!v.links.iter().any(|l| l.from == "db.orders.cust_id"));

    let insufficient = ambiguous.keep("orders", rows(&["cust_id"], ints(101..104), true));
    let v = insufficient.verify(&mut Fake::new(Probed::Unsupported));
    assert!(!v.links.iter().any(|l| l.from == "db.orders.cust_id"));
}

#[test]
fn abbreviated_references_with_one_missing_value_or_an_unknown_parent_are_omitted() {
    let mismatch = abbreviated_case().keep(
        "orders",
        rows(
            &["cust_id"],
            {
                let mut values = ints(101..120);
                values.extend(ints(999..1000));
                values
            },
            true,
        ),
    );
    let v = mismatch.verify(&mut Fake::new(Probed::Unsupported));
    assert!(!v.links.iter().any(|l| l.from == "db.orders.cust_id"));

    let unknown = abbreviated_case().keep("custodians", rows(&["id"], ints(500..510), false));
    let v = unknown.verify(&mut Fake::new(Probed::Unsupported));
    assert!(!v.links.iter().any(|l| l.from == "db.orders.cust_id"));
}

fn text_values(values: &[&str]) -> Vec<Vec<Option<String>>> {
    values
        .iter()
        .map(|value| vec![Some((*value).into())])
        .collect()
}

fn text_domain_case() -> Case {
    let mut m = meta(vec![
        table("genres", &[("name", "text", true)]),
        table("departments", &[("name", "text", true)]),
        table("artists", &[("preference", "text", false)]),
    ]);
    m.containers[2].fields[0].profile = Some(aikoql_ingestion::FieldProfile {
        samples: 4,
        distinct: Some(4),
        ..Default::default()
    });
    Case::new(m)
        .keep(
            "genres",
            rows(
                &["name"],
                text_values(&["rock", "jazz", "folk", "soul"]),
                true,
            ),
        )
        .keep(
            "departments",
            rows(
                &["name"],
                text_values(&["sales", "legal", "design", "finance"]),
                true,
            ),
        )
        .keep(
            "artists",
            rows(
                &["preference"],
                text_values(&["rock", "jazz", "folk", "soul"]),
                true,
            ),
        )
}

#[test]
fn a_complete_distinctive_text_domain_recovers_a_link_without_a_name_match() {
    let v = text_domain_case().verify(&mut Fake::new(Probed::Unsupported));
    assert!(
        v.links
            .iter()
            .any(|link| link.from == "db.artists.preference"
                && link.to == "db.genres.name"
                && link
                    .detail
                    .as_ref()
                    .is_some_and(|d| d.status == LinkStatus::Verified)),
        "{:?}",
        v.links
    );
}

#[test]
fn a_text_domain_requires_complete_distinctive_and_unambiguous_values() {
    let ambiguous = text_domain_case().keep(
        "departments",
        rows(
            &["name"],
            text_values(&["rock", "jazz", "folk", "soul"]),
            true,
        ),
    );
    let partial = text_domain_case().keep(
        "artists",
        rows(
            &["preference"],
            text_values(&["rock", "jazz", "folk", "soul"]),
            false,
        ),
    );
    let numeric = text_domain_case()
        .keep(
            "genres",
            rows(&["name"], text_values(&["1", "2", "3", "4"]), true),
        )
        .keep(
            "artists",
            rows(&["preference"], text_values(&["1", "2", "3", "4"]), true),
        );
    for case in [ambiguous, partial, numeric] {
        let v = case.verify(&mut Fake::new(Probed::Unsupported));
        assert!(!v.links.iter().any(|l| l.from == "db.artists.preference"));
    }
}

#[test]
fn a_semantic_value_only_candidate_with_insufficient_support_is_omitted() {
    let mut case = text_domain_case();
    for container in &mut case.meta.containers {
        container.fields[0].profile = Some(aikoql_ingestion::FieldProfile {
            samples: 4,
            distinct: Some(4),
            semantic_types: Some(vec![aikoql_ingestion::TypeCandidate {
                semantic_type: aikoql_ingestion::SemanticType::Identifier,
                matched: 4,
                of: 4,
                detector: "test".into(),
                version: "1".into(),
            }]),
            ..Default::default()
        });
    }
    let v = case.verify(&mut Fake::new(Probed::Unsupported));
    assert!(!v.links.iter().any(|l| l.from == "db.artists.preference"));
}

#[test]
fn partial_parent_sample_is_never_dangling() {
    // the profile read the parent's first 100 of 1,000 keys; the child points past them
    let case = Case::new(orders())
        .keep("customers", rows(&["customer_id"], ints(1..101), false))
        .keep(
            "orders",
            rows(
                &["order_id", "customer_id"],
                (1..51)
                    .map(|i| vec![Some(i.to_string()), Some((500 + i).to_string())])
                    .collect(),
                true,
            ),
        );
    // the engine finds them all: verified, by probe
    let mut probe = Fake::new(Probed::Found(0));
    let v = case.verify(&mut probe);
    assert_eq!(probe.asked.len(), 1);
    let d = v.links[0].detail.as_ref().unwrap();
    assert_eq!(
        (d.status, d.method.as_str(), d.found),
        (LinkStatus::Verified, "probe", Some(50))
    );
    // no probe for this engine: unknown, never rejected
    let mut none = Fake::new(Probed::Unsupported);
    let v = case.verify(&mut none);
    assert!(v.rejected.is_empty(), "{:?}", v.rejected);
    let d = v.links[0].detail.as_ref().unwrap();
    assert_eq!(d.status, LinkStatus::Unverified);
    assert_eq!(d.reason.as_deref(), Some("unsupported"));
    assert_eq!(d.found, None);
}

#[test]
fn exhausted_budget_is_unknown_not_zero() {
    let case = Case::new(orders())
        .keep("customers", rows(&["customer_id"], ints(1..101), false))
        .keep(
            "orders",
            rows(
                &["order_id", "customer_id"],
                vec![vec![Some("1".into()), Some("900".into())]],
                true,
            ),
        );
    let v = case.verify(&mut Fake::new(Probed::Budget));
    let d = v.links[0].detail.as_ref().unwrap();
    assert_eq!(
        (d.status, d.reason.as_deref(), d.found),
        (LinkStatus::Unverified, Some("budget"), None)
    );
    // past the deadline nothing is asked at all
    let mut probe = Fake::new(Probed::Found(0));
    let v = case.run(&mut probe, 100, Instant::now() - Duration::from_millis(1));
    assert!(probe.asked.is_empty());
    assert_eq!(
        v.links[0].detail.as_ref().unwrap().reason.as_deref(),
        Some("budget")
    );
}

#[test]
fn a_complete_parent_is_checked_in_memory_and_dangling_values_reject() {
    let case = Case::new(orders())
        .keep("customers", rows(&["customer_id"], ints(1..11), true))
        .keep(
            "orders",
            rows(
                &["order_id", "customer_id"],
                (1..21)
                    .map(|i| vec![Some(i.to_string()), Some((i % 20 + 1).to_string())])
                    .collect(),
                true,
            ),
        );
    let mut probe = Fake::new(Probed::Found(0));
    let v = case.verify(&mut probe);
    assert!(probe.asked.is_empty(), "a complete parent needs no probe");
    assert!(v.links.is_empty());
    let d = v.rejected[0].detail.as_ref().unwrap();
    assert_eq!(
        (d.status, d.method.as_str(), d.checked, d.found),
        (LinkStatus::Rejected, "in_memory", 20, Some(10))
    );
    assert_eq!(d.reason.as_deref(), Some("dangling"));
}

#[test]
fn types_that_differ_are_compared_by_the_engine_not_as_text() {
    // an INTEGER key and a REAL child: "1" and "1.0" are one value to the engine
    let m = meta(vec![
        table("customers", &[("customer_id", "integer", true)]),
        table(
            "orders",
            &[
                ("order_id", "integer", true),
                ("customer_id", "real", false),
            ],
        ),
    ]);
    let case = Case::new(m)
        .keep("customers", rows(&["customer_id"], ints(1..11), true))
        .keep(
            "orders",
            rows(
                &["order_id", "customer_id"],
                (1..11)
                    .map(|i| vec![Some(i.to_string()), Some(format!("{i}.0"))])
                    .collect(),
                true,
            ),
        );
    let mut probe = Fake::new(Probed::Found(0));
    let v = case.verify(&mut probe);
    assert_eq!(probe.asked.len(), 1);
    assert_eq!(
        v.links[0].detail.as_ref().unwrap().status,
        LinkStatus::Verified
    );
}

#[test]
fn cut_values_are_never_probed() {
    let long = "9".repeat(CUT);
    let case = Case::new(orders())
        .keep("customers", rows(&["customer_id"], ints(1..101), false))
        .keep(
            "orders",
            rows(
                &["order_id", "customer_id"],
                vec![
                    vec![Some("1".into()), Some(long.clone())],
                    vec![Some("2".into()), Some("7".into())],
                ],
                true,
            ),
        );
    let mut probe = Fake::new(Probed::Found(0));
    let v = case.verify(&mut probe);
    assert_eq!(probe.asked[0].2, [vec!["7".to_string()]]);
    assert_eq!(v.links[0].detail.as_ref().unwrap().checked, 1);
}

#[test]
fn excluded_column_is_never_probed() {
    let mut case = Case::new(orders())
        .keep("customers", rows(&["customer_id"], ints(1..101), false))
        .keep(
            "orders",
            rows(
                &["order_id", "customer_id"],
                vec![vec![Some("1".into()), Some("7".into())]],
                true,
            ),
        );
    case.excluded
        .push(("customers".into(), "customer_id".into()));
    let mut probe = Fake::new(Probed::Found(0));
    let v = case.verify(&mut probe);
    assert!(probe.asked.is_empty());
    let d = v.links[0].detail.as_ref().unwrap();
    assert_eq!(
        (d.status, d.reason.as_deref()),
        (LinkStatus::Unverified, Some("excluded"))
    );
}

#[test]
fn a_child_never_read_is_unknown() {
    let case = Case::new(orders()).keep("customers", rows(&["customer_id"], ints(1..11), true));
    let v = case.verify(&mut Fake::new(Probed::Found(0)));
    let d = v.links[0].detail.as_ref().unwrap();
    assert_eq!(
        (d.status, d.reason.as_deref()),
        (LinkStatus::Unverified, Some("not_read"))
    );
}

#[test]
fn cardinality_comes_from_repeats_and_a_partial_child_without_repeats_is_unknown() {
    let with = |vals: Vec<u64>, complete| {
        Case::new(orders())
            .keep("customers", rows(&["customer_id"], ints(1..11), true))
            .keep(
                "orders",
                rows(
                    &["order_id", "customer_id"],
                    vals.iter()
                        .enumerate()
                        .map(|(i, v)| vec![Some(i.to_string()), Some(v.to_string())])
                        .collect(),
                    complete,
                ),
            )
            .verify(&mut Fake::new(Probed::Found(0)))
            .links[0]
            .detail
            .clone()
            .unwrap()
            .cardinality
    };
    assert_eq!(with(vec![1, 1, 2], true), Some(Cardinality::ManyToOne));
    assert_eq!(with(vec![1, 1, 2], false), Some(Cardinality::ManyToOne));
    assert_eq!(with(vec![1, 2, 3], true), Some(Cardinality::OneToOne));
    assert_eq!(with(vec![1, 2, 3], false), None);
}

#[test]
fn a_key_to_key_pair_points_at_the_table_the_key_belongs_to_or_stays_unverified() {
    let one = |c: &str| rows(&[c], ints(1..11), true);
    // profiles is keyed by its customer's key: the reference runs to customers
    let m = meta(vec![
        table("customers", &[("customer_id", "integer", true)]),
        table("profiles", &[("customer_id", "integer", true)]),
    ]);
    let case = Case::new(m)
        .keep("customers", one("customer_id"))
        .keep("profiles", one("customer_id"));
    let v = case.verify(&mut Fake::new(Probed::Found(0)));
    let ends: Vec<(&str, &str)> = v
        .links
        .iter()
        .map(|l| (l.from.as_str(), l.to.as_str()))
        .collect();
    assert_eq!(
        ends,
        [("db.profiles.customer_id", "db.customers.customer_id")]
    );
    assert_eq!(
        v.links[0].detail.as_ref().unwrap().status,
        LinkStatus::Verified
    );
    // two tables keyed by a name neither owns: nothing says which way it runs
    let m = meta(vec![
        table("left_side", &[("member_id", "integer", true)]),
        table("right_side", &[("member_id", "integer", true)]),
    ]);
    let case = Case::new(m)
        .keep("left_side", one("member_id"))
        .keep("right_side", one("member_id"));
    let v = case.verify(&mut Fake::new(Probed::Found(0)));
    assert_eq!(v.links.len(), 2);
    for l in &v.links {
        let d = l.detail.as_ref().unwrap();
        assert_eq!(
            (d.status, d.reason.as_deref()),
            (LinkStatus::Unverified, Some("direction")),
            "{l:?}"
        );
    }
}

#[test]
fn past_the_probe_cap_links_are_unverified_and_counted() {
    let mut tables = vec![table("staff", &[("staff_id", "integer", true)])];
    let mut case_rows = Vec::new();
    for i in 0..5 {
        let name = format!("log{i}");
        tables.push(table(&name, &[("staff_id", "integer", false)]));
        case_rows.push(name);
    }
    let mut case = Case::new(meta(tables)).keep("staff", rows(&["staff_id"], ints(1..101), false));
    for n in &case_rows {
        case = case.keep(n, rows(&["staff_id"], vec![vec![Some("500".into())]], true));
    }
    let mut probe = Fake::new(Probed::Found(0));
    let v = case.run(&mut probe, 2, Instant::now() + Duration::from_secs(60));
    assert_eq!(probe.asked.len(), 2);
    assert_eq!(v.probes_cut, 3);
    let capped = v
        .links
        .iter()
        .filter(|l| l.detail.as_ref().unwrap().reason.as_deref() == Some("probe_cap"))
        .count();
    assert_eq!(capped, 3);
}

#[test]
fn a_junction_is_reported_and_nothing_out_holds_a_value() {
    let canary = "zz_canary_value_7f3";
    let m = meta(vec![
        table("posts", &[("post_id", "text", true)]),
        table("tags", &[("tag_id", "text", true)]),
        table(
            "post_tags",
            &[("post_id", "text", true), ("tag_id", "text", true)],
        ),
    ]);
    let case = Case::new(m)
        .keep(
            "posts",
            rows(&["post_id"], vec![vec![Some(canary.into())]], true),
        )
        .keep(
            "tags",
            rows(&["tag_id"], vec![vec![Some("t1".into())]], true),
        )
        .keep(
            "post_tags",
            rows(
                &["post_id", "tag_id"],
                vec![vec![Some(canary.into()), Some("t1".into())]],
                true,
            ),
        );
    let v = case.verify(&mut Fake::new(Probed::Found(0)));
    assert_eq!(v.junctions, ["db.post_tags"]);
    assert_eq!(v.links.len(), 2);
    for l in v.links.iter().chain(&v.rejected) {
        let text = link_json(l).to_string();
        assert!(!text.contains(canary), "{text}");
        assert_eq!(l.detail.as_ref().unwrap().observed_at, 42);
    }
}

#[test]
fn a_verified_link_names_its_ends_like_the_name_rule() {
    let case = Case::new(orders())
        .keep("customers", rows(&["customer_id"], ints(1..11), true))
        .keep(
            "orders",
            rows(
                &["order_id", "customer_id"],
                vec![vec![Some("1".into()), Some("3".into())]],
                true,
            ),
        );
    let v = case.verify(&mut Fake::new(Probed::Found(0)));
    let l = &v.links[0];
    assert_eq!(
        (l.from.as_str(), l.to.as_str(), l.name.as_str()),
        (
            "db.orders.customer_id",
            "db.customers.customer_id",
            "for_customer"
        )
    );
    let d = l.detail.as_ref().unwrap();
    assert_eq!(d.join_from, ["db.orders.customer_id"]);
    assert_eq!(d.predicate, "customer");
    assert!(d.score > 0.0 && d.score <= 1.0);
    assert_eq!(f64::from(l.confidence), d.score as f32 as f64);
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
fn seeded_values_never_reject_without_a_measured_count() {
    let iters = std::env::var("AIKOQL_FUZZ_ITERS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(500);
    for seed in 1..=iters {
        let mut r = Rng(seed);
        let ty = ["integer", "real", "text", ""][r.below(4) as usize];
        let m = meta(vec![
            table("customers", &[("customer_id", "integer", true)]),
            table(
                "orders",
                &[("order_id", "integer", true), ("customer_id", ty, false)],
            ),
        ]);
        let parent_complete = r.below(2) == 0;
        let parent: Vec<Vec<Option<String>>> = (0..r.below(20))
            .map(|i| vec![Some(i.to_string())])
            .collect();
        let child: Vec<Vec<Option<String>>> = (0..r.below(30))
            .map(|i| {
                let v = match r.below(5) {
                    0 => None,
                    1 => Some("9".repeat(CUT + r.below(3) as usize)),
                    _ => Some(r.below(40).to_string()),
                };
                vec![Some(i.to_string()), v]
            })
            .collect();
        let case = Case::new(m)
            .keep("customers", rows(&["customer_id"], parent, parent_complete))
            .keep(
                "orders",
                rows(&["order_id", "customer_id"], child, r.below(2) == 0),
            );
        let answer = [Probed::Found(0), Probed::Budget, Probed::Unsupported][r.below(3) as usize];
        let mut probe = Fake::new(answer);
        let v = case.verify(&mut probe);
        for (tuples, _) in probe.asked.iter().map(|a| (&a.2, ())) {
            assert!(
                tuples.iter().flatten().all(|v| v.chars().count() < CUT),
                "seed {seed}"
            );
        }
        for l in v.links.iter().chain(&v.rejected) {
            let d = l.detail.as_ref().unwrap();
            match d.status {
                LinkStatus::Rejected => {
                    assert!(d.found.is_some_and(|f| f < d.checked), "seed {seed}: {d:?}");
                    // a partial parent is only ever judged by the engine
                    assert!(parent_complete || d.method == "probe", "seed {seed}: {d:?}");
                }
                LinkStatus::Verified => assert!(d.found.is_some(), "seed {seed}"),
                LinkStatus::Unverified => {
                    // only a link checked against too few values carries what was found
                    assert!(d.reason.is_some(), "seed {seed}");
                    assert!(
                        d.found.is_none() || d.reason.as_deref() == Some("few_values"),
                        "seed {seed}: {d:?}"
                    );
                    // a link nothing checked is worth no more than a name alone
                    assert!(
                        d.score <= aikoql_ingestion::UNVERIFIED_MAX,
                        "seed {seed}: {d:?}"
                    );
                }
            }
            assert!(
                d.score.is_finite() && (0.0..=1.0).contains(&d.score),
                "seed {seed}"
            );
        }
    }
}

#[test]
fn a_pair_that_could_run_either_way_is_still_checked_against_the_values() {
    let pair = |left: std::ops::Range<u64>, right: std::ops::Range<u64>| {
        let m = meta(vec![
            table("left_side", &[("member_id", "integer", true)]),
            table("right_side", &[("member_id", "integer", true)]),
        ]);
        Case::new(m)
            .keep("left_side", rows(&["member_id"], ints(left), true))
            .keep("right_side", rows(&["member_id"], ints(right), true))
            .verify(&mut Fake::new(Probed::Found(0)))
    };
    let ends = |ls: &[aikoql_ingestion::LinkSuggestion]| -> Vec<(String, String, LinkStatus)> {
        ls.iter()
            .map(|l| {
                (
                    l.from.clone(),
                    l.to.clone(),
                    l.detail.as_ref().unwrap().status,
                )
            })
            .collect()
    };
    // two keys with no value in common: neither references the other
    let v = pair(1..11, 100..111);
    assert!(v.links.is_empty(), "{:?}", ends(&v.links));
    assert_eq!(v.rejected.len(), 2, "{:?}", ends(&v.rejected));
    // every left key is a right key, not the other way: the data says which way it runs
    let v = pair(1..11, 1..21);
    assert_eq!(
        ends(&v.links),
        [(
            "db.left_side.member_id".to_string(),
            "db.right_side.member_id".to_string(),
            LinkStatus::Verified
        )]
    );
    assert_eq!(
        ends(&v.rejected),
        [(
            "db.right_side.member_id".to_string(),
            "db.left_side.member_id".to_string(),
            LinkStatus::Rejected
        )]
    );
    assert!(v.links[0].detail.as_ref().unwrap().reason.is_none());
}

#[test]
fn a_parent_with_no_rows_is_no_evidence_against_a_link() {
    let m = orders();
    let case = Case::new(m)
        .keep("customers", rows(&["customer_id"], vec![], true))
        .keep(
            "orders",
            rows(
                &["order_id", "customer_id"],
                vec![vec![Some("1".into()), Some("7".into())]],
                true,
            ),
        );
    // the engine would say none of them are there: still not a contradiction
    let mut probe = Fake::new(Probed::Found(0));
    let v = case.verify(&mut probe);
    assert!(v.rejected.is_empty(), "{:?}", v.rejected);
    let l = v
        .links
        .iter()
        .find(|l| l.from == "db.orders.customer_id")
        .expect("the link stays");
    let d = l.detail.as_ref().unwrap();
    assert_eq!(
        (d.status, d.reason.as_deref(), d.found),
        (LinkStatus::Unverified, Some("empty_parent"), None)
    );
    assert!(probe.asked.is_empty(), "an empty parent is never probed");
}

#[test]
fn past_the_deadline_nothing_is_compared_in_memory_either() {
    // a complete parent would be compared in memory: past the deadline it is not
    let case = Case::new(orders())
        .keep("customers", rows(&["customer_id"], ints(1..101), true))
        .keep(
            "orders",
            rows(
                &["order_id", "customer_id"],
                vec![vec![Some("1".into()), Some("900".into())]],
                true,
            ),
        );
    let v = case.run(
        &mut Fake::new(Probed::Found(0)),
        100,
        Instant::now() - Duration::from_millis(1),
    );
    assert!(v.rejected.is_empty(), "{:?}", v.rejected);
    let d = v.links[0].detail.as_ref().unwrap();
    assert_eq!(
        (d.status, d.reason.as_deref(), d.found),
        (LinkStatus::Unverified, Some("budget"), None)
    );
}

#[test]
fn many_text_keys_are_checked_within_the_deadline() {
    // 60 tables keyed by text identifiers of one shape: every pair is a candidate both ways,
    // and each parent holds 2 000 rows; the check must finish near its deadline, not after
    let n = 60;
    let tables: Vec<ContainerInfo> = (0..n)
        .map(|i| {
            let mut t = table(
                &format!("t{i}"),
                &[(&format!("k{i}"), "text", true), ("ref", "text", false)],
            );
            for f in &mut t.fields {
                f.profile = Some(aikoql_ingestion::FieldProfile {
                    distinct: Some(2_000),
                    semantic_types: Some(vec![aikoql_ingestion::TypeCandidate {
                        semantic_type: aikoql_ingestion::SemanticType::Identifier,
                        matched: 2_000,
                        of: 2_000,
                        detector: "test".into(),
                        version: "1".into(),
                    }]),
                    ..Default::default()
                });
            }
            t
        })
        .collect();
    let mut case = Case::new(meta(tables));
    for i in 0..n {
        let vals = (0..2_000)
            .map(|j| {
                vec![
                    Some(format!("id{i}-{j}")),
                    Some(format!("id{}-{j}", (i + 1) % n)),
                ]
            })
            .collect();
        case = case.keep(
            &format!("t{i}"),
            rows(&[&format!("k{i}"), "ref"], vals, true),
        );
    }
    let budget = Duration::from_millis(300);
    let candidates = case.candidates();
    let started = Instant::now();
    let v = case.run_candidates(
        &mut Fake::new(Probed::Found(0)),
        100,
        started + budget,
        &candidates,
    );
    let took = started.elapsed();
    assert!(
        !v.links.is_empty() || !v.rejected.is_empty(),
        "no candidate was checked"
    );
    assert!(v.links.iter().all(|l| l
        .detail
        .as_ref()
        .is_some_and(|d| d.status == LinkStatus::Verified)));
    // generous for slow runners; rebuilding the key sets per candidate took 4.9 s here (debug)
    assert!(took < Duration::from_secs(3), "{took:?}");
}

/// Answers from a parent key set it holds, as an engine would.
struct Keys(std::collections::BTreeSet<String>, usize);

impl KeyProbe for Keys {
    fn probe(&mut self, _: &str, _: &[String], tuples: &[Vec<String>], _: u64) -> Probed {
        self.1 += 1;
        Probed::Found(tuples.iter().filter(|t| self.0.contains(&t[0])).count() as u64)
    }
}

fn child(values: &[&str]) -> KeptRows {
    rows(
        &["order_id", "customer_id"],
        values
            .iter()
            .enumerate()
            .map(|(i, v)| vec![Some(i.to_string()), Some(v.to_string())])
            .collect(),
        true,
    )
}

fn verdict(v: &aikoql_ingestion::Verified) -> (LinkStatus, Option<String>) {
    let l = v.links.iter().chain(&v.rejected).next().unwrap();
    let d = l.detail.as_ref().unwrap();
    (d.status, d.reason.clone())
}

#[test]
fn a_rejection_whose_misses_are_only_placeholders_says_so_and_stays_rejected() {
    let real = ["1", "2", "3", "4", "5", "6", "7", "8", "9"];
    let with = |extra: &[&'static str]| -> Vec<&'static str> {
        real.iter().chain(extra).copied().collect()
    };
    // in memory: a parent read in full
    let parent = rows(&["customer_id"], ints(1..21), true);
    for (extra, reason) in [
        (&["0", "-1"][..], "placeholder"),
        (&["", " "][..], "placeholder"),
        (&["9999", "0"][..], "dangling"),
    ] {
        let case = Case::new(orders())
            .keep("customers", parent.clone())
            .keep("orders", child(&with(extra)));
        let v = case.verify(&mut Fake::new(Probed::Found(0)));
        assert_eq!(
            verdict(&v),
            (LinkStatus::Rejected, Some(reason.into())),
            "{extra:?}"
        );
    }
    // by the engine: the parent was read only in part, so the probe asks again without the placeholders
    for (extra, reason, asked) in [
        (&["0", "-1"][..], "placeholder", 2),
        (&["9999", "8888"][..], "dangling", 1),
    ] {
        let case = Case::new(orders())
            .keep("customers", rows(&["customer_id"], ints(1..3), false))
            .keep("orders", child(&with(extra)));
        let mut probe = Keys((1..=100).map(|i| i.to_string()).collect(), 0);
        let v = case.verify(&mut probe);
        assert_eq!(
            (verdict(&v), probe.1),
            ((LinkStatus::Rejected, Some(reason.into())), asked),
            "{extra:?}"
        );
    }
}

#[test]
fn a_few_values_found_are_too_few_to_verify() {
    let parent = rows(&["customer_id"], ints(1..21), true);
    let few = Case::new(orders())
        .keep("customers", parent.clone())
        .keep("orders", child(&["1", "2", "3", "4", "5"]));
    // at a 10% threshold one miss in fewer than ten values would decide the verdict alone
    assert_eq!(
        verdict(&few.verify(&mut Fake::new(Probed::Found(0)))),
        (LinkStatus::Unverified, Some("few_values".into()))
    );
    let ten: Vec<String> = (1..=10).map(|i| i.to_string()).collect();
    let enough = Case::new(orders()).keep("customers", parent).keep(
        "orders",
        child(&ten.iter().map(String::as_str).collect::<Vec<_>>()),
    );
    assert_eq!(
        verdict(&enough.verify(&mut Fake::new(Probed::Found(0)))),
        (LinkStatus::Verified, None)
    );
}

#[test]
fn a_complete_small_named_reference_can_be_verified() {
    let m = meta(vec![
        table("staff", &[("staff_id", "integer", true)]),
        table("visits", &[("contact_staff_id", "integer", false)]),
    ]);
    let case = Case::new(m)
        .keep("staff", rows(&["staff_id"], ints(1..20), true))
        .keep("visits", rows(&["contact_staff_id"], ints(1..6), true));
    let verified = case.verify(&mut Fake::new(Probed::Unsupported));
    assert_eq!(verdict(&verified), (LinkStatus::Verified, None));
    let candidates = case.candidates();
    let keys = keys(&case.meta);
    let incomplete = verify_links_with_coverage(
        &VerifyInput {
            source: "db",
            meta: &case.meta,
            keys: &keys,
            kept: &case.kept,
            max_chars: CUT,
            excluded: &|_, _| false,
            observed_at: 42,
            deadline: Instant::now() + Duration::from_secs(60),
            max_probes: 100,
            ms: 1_000,
        },
        &candidates,
        &mut Fake::new(Probed::Unsupported),
        false,
    );
    assert_eq!(
        verdict(&incomplete),
        (LinkStatus::Unverified, Some("few_values".into()))
    );
    let partial = case.keep("visits", rows(&["contact_staff_id"], ints(1..6), false));
    assert_eq!(
        verdict(&partial.verify(&mut Fake::new(Probed::Unsupported))),
        (LinkStatus::Unverified, Some("few_values".into()))
    );
}

#[test]
fn a_small_complete_reference_does_not_resolve_competing_parents() {
    let m = meta(vec![
        table("staff", &[("staff_id", "integer", true)]),
        table("staffs", &[("staff_id", "integer", true)]),
        table("visits", &[("contact_staff_id", "integer", false)]),
    ]);
    let case = Case::new(m)
        .keep("staff", rows(&["staff_id"], ints(1..20), true))
        .keep("staffs", rows(&["staff_id"], ints(1..20), true))
        .keep("visits", rows(&["contact_staff_id"], ints(1..6), true));
    let verified = case.verify(&mut Fake::new(Probed::Unsupported));
    let candidates: Vec<_> = verified
        .links
        .iter()
        .filter(|link| link.from == "db.visits.contact_staff_id")
        .collect();
    assert_eq!(candidates.len(), 2);
    assert!(candidates.iter().all(|link| link
        .detail
        .as_ref()
        .is_some_and(|d| d.status == LinkStatus::Unverified)));
}

fn recovered(case: &Case) -> Vec<LinkCandidate> {
    let keys = keys(&case.meta);
    let initial = case.candidates();
    let input = VerifyInput {
        source: "db",
        meta: &case.meta,
        keys: &keys,
        kept: &case.kept,
        max_chars: CUT,
        excluded: &|_, _| false,
        observed_at: 42,
        deadline: Instant::now() + Duration::from_secs(60),
        max_probes: 100,
        ms: 1_000,
    };
    let checked = verify_links(&input, &initial, &mut Fake::new(Probed::Unsupported));
    let plan = recover_complete_candidates(&input, &initial, &checked, 100);
    assert!(!plan.limited);
    let verified = verify_links(
        &input,
        &plan.candidates,
        &mut Fake::new(Probed::Unsupported),
    );
    assert_eq!(verified.links.len(), plan.candidates.len());
    plan.candidates
}

#[test]
fn complete_recovery_discovers_keyless_integer_identifiers() {
    let m = meta(vec![
        table("dorm", &[("dormid", "integer", false)]),
        table("assignment", &[("dormid", "integer", false)]),
    ]);
    let case = Case::new(m)
        .keep("dorm", rows(&["dormid"], ints(1..10), true))
        .keep(
            "assignment",
            rows(
                &["dormid"],
                vec![
                    vec![Some("1".into())],
                    vec![Some("1".into())],
                    vec![Some("2".into())],
                    vec![Some("3".into())],
                    vec![Some("4".into())],
                ],
                true,
            ),
        );
    let links = recovered(&case);
    assert_eq!(links.len(), 1);
    assert_eq!(
        (links[0].parent.as_str(), links[0].rule),
        ("dorm", "observed_key")
    );
    let incomplete = case.keep("dorm", rows(&["dormid"], ints(1..10), false));
    assert!(recovered(&incomplete).is_empty());
}

#[test]
fn a_unique_foreign_identifier_is_not_an_observed_table_key() {
    let m = meta(vec![
        table("audit_log", &[("customer_id", "integer", false)]),
        table("event", &[("customer_id", "integer", false)]),
    ]);
    let case = Case::new(m)
        .keep("audit_log", rows(&["customer_id"], ints(1..10), true))
        .keep("event", rows(&["customer_id"], ints(1..7), true));
    assert!(recovered(&case).is_empty());
}

#[test]
fn complete_recovery_reconsiders_a_contradicted_first_choice() {
    let m = meta(vec![
        table("employee", &[("employee_id", "integer", true)]),
        table("directory", &[("employee_id", "integer", true)]),
        table("visit", &[("employee_id", "integer", false)]),
    ]);
    let case = Case::new(m)
        .keep("employee", rows(&["employee_id"], ints(1..10), true))
        .keep("directory", rows(&["employee_id"], ints(100..110), true))
        .keep("visit", rows(&["employee_id"], ints(100..106), true));
    let links = recovered(&case);
    assert!(links
        .iter()
        .any(|c| c.child == "visit" && c.parent == "directory" && c.rule == "recovered_parent"));
    let unknown = case.keep("employee", rows(&["employee_id"], ints(1..10), false));
    assert!(!recovered(&unknown).iter().any(|c| c.child == "visit"));
}

#[test]
fn complete_recovery_uses_an_alternate_unique_key() {
    let mut parent = table(
        "staff",
        &[("id", "integer", true), ("badge_code", "integer", false)],
    );
    parent.unique_groups = vec![vec!["badge_code".into()]];
    let m = meta(vec![
        parent,
        table("visit", &[("badge_code", "integer", false)]),
    ]);
    let case = Case::new(m)
        .keep(
            "staff",
            rows(
                &["id", "badge_code"],
                (1..10)
                    .map(|i| vec![Some(i.to_string()), Some((100 + i).to_string())])
                    .collect(),
                true,
            ),
        )
        .keep("visit", rows(&["badge_code"], ints(101..107), true));
    assert!(recovered(&case)
        .iter()
        .any(|c| c.parent_cols == ["badge_code"] && c.rule == "alternate_unique"));
}

#[test]
fn complete_recovery_verifies_qualified_composite_tuples() {
    let m = meta(vec![
        table(
            "block",
            &[("floor", "integer", true), ("code", "integer", true)],
        ),
        table(
            "room",
            &[
                ("block_floor", "integer", false),
                ("block_code", "integer", false),
            ],
        ),
    ]);
    let tuples: Vec<_> = (1..13)
        .map(|i| vec![Some(i.to_string()), Some((i + 20).to_string())])
        .collect();
    let case = Case::new(m)
        .keep("block", rows(&["floor", "code"], tuples.clone(), true))
        .keep("room", rows(&["block_floor", "block_code"], tuples, true));
    let links = recovered(&case);
    assert_eq!(links.len(), 1);
    assert_eq!(links[0].child_cols, ["block_floor", "block_code"]);
    assert_eq!(links[0].rule, "qualified_composite");
    let wrong = case.keep(
        "room",
        rows(
            &["block_floor", "block_code"],
            (1..13)
                .map(|i| vec![Some(i.to_string()), Some((33 - i).to_string())])
                .collect(),
            true,
        ),
    );
    assert!(recovered(&wrong).is_empty());
}

#[test]
fn sampled_secondary_identifier_requires_a_complete_engine_uniqueness_check() {
    struct Proof(Option<bool>);
    impl KeyProbe for Proof {
        fn unique_key(&mut self, _: &str, _: &str, _: u64) -> Option<bool> {
            self.0
        }
        fn full_relationship(&mut self, _: &LinkCandidate, _: u64) -> Option<(u64, u64)> {
            Some((200, 200))
        }
        fn probe(&mut self, _: &str, _: &[String], tuples: &[Vec<String>], _: u64) -> Probed {
            Probed::Found(tuples.len() as u64)
        }
    }
    let case = Case::new(meta(vec![
        table(
            "assets",
            &[
                ("id", "integer", true),
                ("asset_external_id", "integer", false),
            ],
        ),
        table("events", &[("asset_external_id", "integer", false)]),
    ]))
    .keep("assets", rows(&["asset_external_id"], ints(10..30), false))
    .keep("events", rows(&["asset_external_id"], ints(10..30), false));
    let keys = keys(&case.meta);
    let input = VerifyInput {
        source: "db",
        meta: &case.meta,
        keys: &keys,
        kept: &case.kept,
        max_chars: CUT,
        excluded: &|_, _| false,
        observed_at: 42,
        deadline: Instant::now() + Duration::from_secs(60),
        max_probes: 10,
        ms: 1000,
    };
    for (proof, expected) in [(None, 0), (Some(false), 0), (Some(true), 1)] {
        let mut probe = Proof(proof);
        let plan = recover_sampled_alternates(&input, &[], &Default::default(), &mut probe, 10, 10);
        assert_eq!(plan.candidates.len(), expected);
        assert_eq!(
            verify_links(&input, &plan.candidates, &mut probe)
                .links
                .len(),
            expected
        );
    }
}

#[test]
fn two_role_groups_need_matching_parent_row_evidence() {
    let m = meta(vec![
        table(
            "person",
            &[("person_id", "integer", true), ("label", "text", false)],
        ),
        table(
            "reviews",
            &[
                ("author_id", "integer", false),
                ("author_label", "text", false),
                ("reviewer_id", "integer", false),
                ("reviewer_label", "text", false),
            ],
        ),
    ]);
    let vals: Vec<_> = (1..15)
        .map(|i| {
            vec![
                Some(i.to_string()),
                Some(format!("label{i}")),
                Some((i + 20).to_string()),
                Some(format!("label{}", i + 20)),
            ]
        })
        .collect();
    let case = Case::new(m).keep(
        "reviews",
        rows(
            &["author_id", "author_label", "reviewer_id", "reviewer_label"],
            vals,
            false,
        ),
    );
    let keys = keys(&case.meta);
    let input = VerifyInput {
        source: "db",
        meta: &case.meta,
        keys: &keys,
        kept: &case.kept,
        max_chars: CUT,
        excluded: &|_, _| false,
        observed_at: 42,
        deadline: Instant::now() + Duration::from_secs(60),
        max_probes: 10,
        ms: 1000,
    };
    let mut good = Fake::new(Probed::Found(1));
    let inferred = recover_role_companions(&input, &[], &Default::default(), &mut good, 10, 10);
    assert_eq!(inferred.candidates.len(), 2);
    assert!(good
        .asked
        .iter()
        .all(|(_, columns, _)| columns == &["person_id", "label"]));
    let mut bad = Fake::new(Probed::Unsupported);
    assert!(
        recover_role_companions(&input, &[], &Default::default(), &mut bad, 10, 10)
            .candidates
            .is_empty()
    );
}

#[test]
fn a_small_self_reference_requires_a_complete_rooted_acyclic_hierarchy() {
    let m = meta(vec![table(
        "employees",
        &[("id", "integer", true), ("reports_to", "integer", false)],
    )]);
    let good = (1..=7)
        .map(|i| {
            vec![
                Some(i.to_string()),
                match i {
                    1 => None,
                    2 | 3 => Some("1".into()),
                    4 | 5 => Some("2".into()),
                    _ => Some("3".into()),
                },
            ]
        })
        .collect::<Vec<_>>();
    let case = Case::new(m).keep("employees", rows(&["id", "reports_to"], good.clone(), true));
    assert!(recovered(&case).iter().any(|c| c.rule == "hierarchy"));
    let mut cyclic = good.clone();
    cyclic[0][1] = Some("2".into());
    cyclic[6][1] = None;
    assert!(
        recovered(&case.keep("employees", rows(&["id", "reports_to"], cyclic, true))).is_empty()
    );
}

#[test]
fn compact_role_identifier_is_verified_by_titles_of_the_referenced_rows() {
    let m = meta(vec![
        table(
            "workers",
            &[("id", "integer", true), ("title", "text", false)],
        ),
        table("tickets", &[("technicalagentid", "integer", false)]),
    ]);
    let parent = vec![
        vec![Some("1".into()), Some("Manager".into())],
        vec![Some("2".into()), Some("Technical Agent".into())],
        vec![Some("3".into()), Some("Technical Agent".into())],
        vec![Some("4".into()), Some("Technical Agent".into())],
    ];
    let case = Case::new(m)
        .keep("workers", rows(&["id", "title"], parent, true))
        .keep("tickets", rows(&["technicalagentid"], ints(2..5), true));
    assert!(recovered(&case).iter().any(|c| c.rule == "role_title"));
    let wrong = case.keep("tickets", rows(&["technicalagentid"], ints(1..4), true));
    assert!(recovered(&wrong).is_empty());
}

#[test]
fn compound_entity_suffix_requires_verified_value_inclusion() {
    let m = meta(vec![
        table("vehicle_makers", &[("id", "integer", true)]),
        table("models", &[("maker", "integer", false)]),
    ]);
    let case = Case::new(m)
        .keep("vehicle_makers", rows(&["id"], ints(1..13), true))
        .keep("models", rows(&["maker"], ints(1..14), true));
    let checked = case.run(
        &mut Fake::new(Probed::Unsupported),
        10,
        Instant::now() + Duration::from_secs(60),
    );
    assert_eq!(checked.links.len(), 1);
    let wrong = case.keep("models", rows(&["maker"], ints(20..35), true));
    assert!(wrong
        .run(
            &mut Fake::new(Probed::Unsupported),
            10,
            Instant::now() + Duration::from_secs(60)
        )
        .links
        .is_empty());
}

#[test]
fn partitioned_sparse_keys_recover_small_subtypes_without_name_overlap() {
    let m = meta(vec![
        table(
            "master_records",
            &[
                ("id", "integer", true),
                ("name", "text", false),
                ("type", "text", false),
                ("note", "text", false),
            ],
        ),
        table(
            "alpha_details",
            &[("alpha_id", "integer", true), ("details", "text", false)],
        ),
        table(
            "beta_details",
            &[("beta_id", "integer", true), ("details", "text", false)],
        ),
        table(
            "gamma_details",
            &[("gamma_id", "integer", true), ("details", "text", false)],
        ),
    ]);
    let value_rows = |values: &[&str]| values.iter().map(|s| vec![Some(s.to_string())]).collect();
    let case = Case::new(m)
        .keep(
            "master_records",
            rows(
                &["id"],
                value_rows(&["101", "203", "307", "409", "503", "607", "701", "809"]),
                true,
            ),
        )
        .keep(
            "alpha_details",
            rows(&["alpha_id"], value_rows(&["101", "203"]), true),
        )
        .keep(
            "beta_details",
            rows(&["beta_id"], value_rows(&["307", "409"]), true),
        )
        .keep(
            "gamma_details",
            rows(&["gamma_id"], value_rows(&["503", "607"]), true),
        );
    assert_eq!(
        recovered(&case)
            .iter()
            .filter(|c| c.rule == "partition_subtype")
            .count(),
        3
    );
    let overlapping = case.keep(
        "gamma_details",
        rows(&["gamma_id"], value_rows(&["101", "607"]), true),
    );
    assert!(!recovered(&overlapping)
        .iter()
        .any(|c| c.rule == "partition_subtype"));
}

#[test]
fn partial_named_sentinel_needs_complete_engine_confirmation() {
    struct Domain(Option<(u64, u64)>);
    impl KeyProbe for Domain {
        fn full_relationship(&mut self, _: &LinkCandidate, _: u64) -> Option<(u64, u64)> {
            self.0
        }
        fn probe(&mut self, _: &str, _: &[String], _: &[Vec<String>], _: u64) -> Probed {
            Probed::Unsupported
        }
    }
    let case = Case::new(meta(vec![
        table("departments", &[("department_id", "integer", true)]),
        table("employees", &[("department_id", "integer", false)]),
    ]))
    .keep("departments", rows(&["department_id"], ints(1..20), true))
    .keep("employees", rows(&["department_id"], ints(0..5), false));
    let good = case.run(
        &mut Domain(Some((12, 11))),
        10,
        Instant::now() + Duration::from_secs(30),
    );
    assert_eq!(good.links.len(), 1);
    assert_eq!(
        good.links[0].detail.as_ref().unwrap().status,
        LinkStatus::Verified
    );
    let bad = case.run(
        &mut Domain(Some((12, 10))),
        10,
        Instant::now() + Duration::from_secs(30),
    );
    assert!(bad.links.is_empty());
}
