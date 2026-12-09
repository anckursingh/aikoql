//! Governance under real conditions: an on-disk store, racing writers, a restart, a long
//! version chain and a large ontology. Times are printed for the record; the assertions are
//! about outcomes and counts, never about how long something took.

use super::{
    tool_adopt_term, tool_certification_status, tool_certify_element, tool_ontology_history,
    tool_review_proposal, tool_rollback_ontology,
};
use crate::tools::tool_save_ontology;
use crate::{Kernel, Subject, KOID};
use aikoql_kernel::knowledge::governance::{DECISION_TYPE, IMPACT_TYPE};
use serde_json::{json, Value as J};
use std::path::{Path, PathBuf};
use std::sync::Arc;

fn db(tag: &str) -> PathBuf {
    let p = std::env::temp_dir().join(format!("aikoql-gov-rw-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&p);
    p
}

fn open(path: &Path) -> Kernel {
    let engine =
        Arc::new(aikoql_storage_v2::AikoqlStorageEngineV2::open(path).expect("open store"));
    Kernel::open(engine, Arc::new(crate::SystemClock), 0).expect("open kernel")
}

fn who(name: &str, roles: &[&str]) -> J {
    json!({"subject": name, "roles": roles})
}

fn with(base: &J, extra: J) -> J {
    let mut a = base.clone();
    for (k, v) in extra.as_object().unwrap() {
        a[k] = v.clone();
    }
    a
}

fn admin() -> J {
    who("admin", &["admin"])
}

fn definition(classes: &[&str], note: &str) -> J {
    let classes: Vec<J> = classes
        .iter()
        .map(|c| json!({"name": c, "description": note}))
        .collect();
    json!({"namespace": "sources", "version": "1", "classes": classes})
}

fn count(k: &Kernel, ty: &str) -> usize {
    k.scan_by_type(&Subject::with_roles("admin", &["admin"]), ty)
        .unwrap()
        .len()
}

/// Runs `n` copies of `act` at once and returns their results.
fn race<T: Send>(n: usize, act: impl Fn(usize) -> T + Sync) -> Vec<T> {
    let barrier = std::sync::Barrier::new(n);
    std::thread::scope(|s| {
        let handles: Vec<_> = (0..n)
            .map(|i| {
                let (act, barrier) = (&act, &barrier);
                s.spawn(move || {
                    barrier.wait();
                    act(i)
                })
            })
            .collect();
        handles.into_iter().map(|h| h.join().unwrap()).collect()
    })
}

/// What the governance reads answer, for comparing before and after a restart.
/// Every version listed, each old version's definition fetched by its number, and the
/// certifications.
fn reads(k: &Kernel) -> (J, Vec<J>, J) {
    let history = tool_ontology_history(k, &with(&admin(), json!({"limit": 1000}))).unwrap();
    let versions = history["versions"].as_array().unwrap();
    assert!(!versions.is_empty());
    let old = versions
        .iter()
        .map(|v| {
            let one = with(&admin(), json!({"version": v["version"]}));
            let got = tool_ontology_history(k, &one).unwrap();
            assert!(got["versions"][0]["definition"].is_object(), "{got}");
            got
        })
        .collect();
    (
        history,
        old,
        tool_certification_status(k, &admin()).unwrap(),
    )
}

/// Racing writers settle to exactly one winner each time, and a loser leaves nothing behind:
/// saves on one head, certifications of one element, approvals and adoptions of one proposal.
/// Everything reads the same after a restart.
#[test]
fn racing_governance_acts_settle_to_one_and_survive_a_restart() {
    use crate::sources::proposals::tool_sources_proposals;
    use crate::sources::service::tool_sources_discover;
    use crate::sources::testkit::{conn, crm_db, make, sqlite_source, tmp_db};
    use crate::sources::with_test_sources;
    use aikoql_kernel::knowledge::proposal::{ProposalDef, ProposalKind, PROPOSAL_TYPE};
    const N: usize = 8;
    let _serial = crate::http::ontology_serial();
    let path = db("race");
    let crm = crm_db("rw-crm");
    let shop = tmp_db("rw-shop");
    make(
        &shop,
        "CREATE TABLE Orders (OrderID INTEGER PRIMARY KEY, cust_id INTEGER, total REAL);",
    );
    with_test_sources(
        vec![sqlite_source("crm", None), sqlite_source("shop", None)],
        vec![("crm".into(), conn(&crm)), ("shop".into(), conn(&shop))],
        || {
            let k = open(&path);
            let first = tool_save_ontology(
                &k,
                &with(
                    &admin(),
                    json!({"definition": definition(&["Customer"], "")}),
                ),
            )
            .unwrap();

            // saves against one head: one wins, the others leave no impact report or decision
            let saves = race(N, |i| {
                tool_save_ontology(
                    &k,
                    &with(
                        &admin(),
                        json!({"definition": definition(&["Customer", &format!("C{i}")], ""),
                               "expected_version": first["version"]}),
                    ),
                )
            });
            assert_eq!(saves.iter().filter(|r| r.is_ok()).count(), 1, "{saves:?}");
            assert_eq!(count(&k, IMPACT_TYPE), 2);
            assert_eq!(count(&k, DECISION_TYPE), 2);

            // certifications of one element: one wins, the others are out of order
            let bob = who("bob", &["ontology-reviewer"]);
            let certs = race(N, |_| {
                tool_certify_element(
                    &k,
                    &with(
                        &bob,
                        json!({"section": "classes", "element": "Customer", "kind": "certify",
                               "level": "gold", "valid_for_days": 30}),
                    ),
                )
            });
            assert_eq!(certs.iter().filter(|r| r.is_ok()).count(), 1, "{certs:?}");
            assert!(certs
                .iter()
                .filter_map(|r| r.as_ref().err())
                .all(|e| e.contains("ONT-GOV-008")));

            // a discovered term, approved and adopted by racing reviewers
            for s in ["crm", "shop"] {
                tool_sources_discover(&k, &json!({"source": s}), "x").unwrap();
            }
            tool_sources_proposals(
                &k,
                &with(&admin(), json!({"sources": ["crm", "shop"]})),
                "x",
            )
            .unwrap();
            let term = k
                .scan_by_type(&Subject::with_roles("admin", &["admin"]), PROPOSAL_TYPE)
                .unwrap()
                .into_iter()
                .find(|ko| {
                    let p = ProposalDef::from_property_map(&ko.properties).unwrap();
                    p.kind == ProposalKind::Term
                        && format!("{:?}", p.candidate).contains("\"customer id\"")
                })
                .expect("a term proposal")
                .koid
                .to_hex();
            let approvals = race(N, |i| {
                tool_review_proposal(
                    &k,
                    &with(
                        &who(&format!("reviewer{i}"), &["ontology-reviewer"]),
                        json!({"proposal": term, "kind": "approve"}),
                    ),
                )
            });
            assert_eq!(
                approvals.iter().filter(|r| r.is_ok()).count(),
                1,
                "{approvals:?}"
            );
            let head = tool_ontology_history(&k, &admin()).unwrap()["versions"][0]["version"]
                .as_u64()
                .unwrap();
            let adoptions = race(N, |_| {
                tool_adopt_term(
                    &k,
                    &with(
                        &admin(),
                        json!({"proposal": term, "refers_to": {"kind": "class", "class": "Customer"}}),
                    ),
                )
            });
            assert_eq!(
                adoptions.iter().filter(|r| r.is_ok()).count(),
                1,
                "{adoptions:?}"
            );
            let h = tool_ontology_history(&k, &admin()).unwrap();
            assert_eq!(h["versions"][0]["version"], head + 1, "adopted once");
            assert_eq!(h["versions"][0]["decision"]["kind"], "adopt");
            let state = |k: &Kernel| {
                k.review_state(
                    &Subject::with_roles("admin", &["admin"]),
                    &KOID::from_hex(&term).unwrap(),
                )
                .unwrap()
            };
            assert_eq!(state(&k), "adopted");

            // a restart reads the same history, certifications and review state
            let before = reads(&k);
            drop(k);
            let k = open(&path);
            assert_eq!(reads(&k), before);
            assert_eq!(state(&k), "adopted");
        },
    );
    let _ = std::fs::remove_dir_all(&path);
}

/// A thousand versions page back exactly, each with its own impact report and decision, and a
/// rollback to the first is the 1001st. Prints what one page reads.
#[test]
fn a_thousand_version_chain_pages_and_rolls_back() {
    const N: u64 = 1000;
    let _serial = crate::http::ontology_serial();
    let path = db("chain");
    let k = open(&path);
    let started = std::time::Instant::now();
    let mut version = None;
    for i in 1..=N {
        let mut a = with(
            &admin(),
            json!({"definition": definition(&["A", "B"], &format!("n{i}"))}),
        );
        if let Some(v) = version {
            a["expected_version"] = json!(v);
        }
        version = tool_save_ontology(&k, &a).unwrap()["version"].as_u64();
    }
    eprintln!("{N} saves: {:?}", started.elapsed());
    assert_eq!(version, Some(N));
    let started = std::time::Instant::now();
    let mut seen = vec![];
    let mut before: Option<u64> = None;
    let mut pages = 0;
    loop {
        let mut a = with(&admin(), json!({"limit": 100}));
        if let Some(b) = before {
            a["before"] = json!(b);
        }
        let page = tool_ontology_history(&k, &a).unwrap();
        pages += 1;
        for v in page["versions"].as_array().unwrap() {
            let n = v["version"].as_u64().unwrap();
            assert_eq!(v["impact"]["ontology_version"], n, "{v}");
            assert_eq!(v["decision"]["target_version"], n, "{v}");
            seen.push(n);
        }
        if page["more"] == false {
            break;
        }
        before = seen.last().copied();
    }
    // each page reads every version, impact report and decision of the ontology once
    eprintln!(
        "{pages} pages of 100 over {N} versions: {:?}; objects read per page: {}",
        started.elapsed(),
        3 * N
    );
    assert_eq!(seen, (1..=N).rev().collect::<Vec<_>>());
    let out = tool_rollback_ontology(
        &k,
        &with(&admin(), json!({"to_version": 1, "expected_version": N})),
    )
    .unwrap();
    assert_eq!(out["version"], N + 1);
    let newest =
        &tool_ontology_history(&k, &with(&admin(), json!({"limit": 1}))).unwrap()["versions"][0];
    assert_eq!(newest["impact"]["rolled_back_from"], 1);
    assert_eq!(newest["decision"]["kind"], "rollback");
    drop(k);
    let _ = std::fs::remove_dir_all(&path);
}

/// An ontology of ten thousand metrics: a one-metric change is graded as one change, and fifty
/// certifications list once each.
#[test]
fn an_ontology_of_ten_thousand_metrics() {
    use aikoql_kernel::knowledge::metric::AggFunc;
    use aikoql_kernel::{Aggregation, ClassDef, MetricDef, MetricExpr, OntologyDef, SemanticRef};
    const N: usize = 10_000;
    const CERTIFIED: usize = 50;
    let _serial = crate::http::ontology_serial();
    let path = db("metrics");
    let k = open(&path);
    let mut def = OntologyDef {
        namespace: "shop".into(),
        version: "1".into(),
        ..Default::default()
    };
    def.classes.insert(
        "Order".into(),
        ClassDef {
            name: "Order".into(),
            properties: vec!["amount".into()],
            ..Default::default()
        },
    );
    def.property_defs.insert(
        "amount".into(),
        aikoql_kernel::knowledge::ontology::PropertyDef {
            name: "amount".into(),
            value_type: "Float".into(),
            nullable: true,
            ..Default::default()
        },
    );
    def.metrics = (0..N)
        .map(|i| MetricDef {
            id: format!("m{i}"),
            name: format!("m{i}"),
            aliases: vec![],
            description: None,
            expression: MetricExpr::Agg {
                func: AggFunc::Sum,
                arg: Box::new(MetricExpr::Property {
                    class: "Order".into(),
                    property: "amount".into(),
                }),
                filter: None,
            },
            grain: vec![SemanticRef::Class("Order".into())],
            dimensions: vec![],
            filters: vec![],
            unit: None,
            aggregation: Some(Aggregation::Additive),
            time: None,
            on_empty: Some(aikoql_kernel::OnEmpty::Zero),
            evidence_refs: vec![],
            certification: None,
            status: aikoql_kernel::DefinitionStatus::Draft,
        })
        .collect();
    let to_json =
        |d: &OntologyDef| crate::helpers::value_to_json(&crate::Value::Map(d.to_property_map()));
    let started = std::time::Instant::now();
    let first =
        tool_save_ontology(&k, &with(&admin(), json!({"definition": to_json(&def)}))).unwrap();
    eprintln!("save of {N} metrics: {:?}", started.elapsed());
    let started = std::time::Instant::now();
    for i in 0..CERTIFIED {
        tool_certify_element(
            &k,
            &with(
                &admin(),
                json!({"section": "metrics", "element": format!("m{i}"), "kind": "certify",
                       "level": "gold", "valid_for_days": 30}),
            ),
        )
        .unwrap();
    }
    eprintln!("{CERTIFIED} certifications: {:?}", started.elapsed());
    def.metrics[7].description = Some("now documented".into());
    let started = std::time::Instant::now();
    let next = tool_save_ontology(
        &k,
        &with(
            &admin(),
            json!({"definition": to_json(&def), "expected_version": first["version"]}),
        ),
    )
    .unwrap();
    eprintln!(
        "a one-metric change to {N} metrics: {:?}",
        started.elapsed()
    );
    assert_eq!(
        next["semantic_version"], "1.0.1",
        "a doc change is a patch: {next}"
    );
    let h = tool_ontology_history(&k, &with(&admin(), json!({"limit": 1}))).unwrap();
    let changes = h["versions"][0]["impact"]["changes"]
        .as_array()
        .unwrap()
        .clone();
    assert_eq!(changes.len(), 1, "{changes:?}");
    assert_eq!(changes[0]["element"], "m7");
    let started = std::time::Instant::now();
    let listed = tool_certification_status(&k, &admin()).unwrap();
    eprintln!(
        "listing {CERTIFIED} certifications: {:?}",
        started.elapsed()
    );
    let listed = listed["certifications"].as_array().unwrap();
    assert_eq!(listed.len(), CERTIFIED);
    let stale: Vec<_> = listed.iter().filter(|c| c["state"] == "stale").collect();
    assert_eq!(stale.len(), 1, "only the changed metric: {stale:?}");
    assert_eq!(stale[0]["element"], "m7");
    drop(k);
    let _ = std::fs::remove_dir_all(&path);
}
