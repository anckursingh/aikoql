//! Verification checks each candidate against the values its source's profile already read. A
//! child value is called dangling only against a parent read in full, or by the engine itself
//! through a bounded probe; anything else is unknown, never a miss. What comes out holds names,
//! counts and ratios, never a value.

use aikoql_ingestion::{
    link_candidates, link_json, verify_links, Cardinality, ConnectorMetadata, ContainerInfo,
    FieldInfo, KeptRows, KeyProbe, LinkCandidate, LinkStatus, Probed, VerifyInput,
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
            &self.candidates(),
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
    let started = Instant::now();
    let v = case.run(&mut Fake::new(Probed::Found(0)), 100, started + budget);
    let took = started.elapsed();
    assert!(v.links.len() + v.rejected.len() > n, "{}", v.links.len());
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
