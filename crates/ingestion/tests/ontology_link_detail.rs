//! A link read from names alone keeps the proposal it always had. A link checked against the
//! values of its source carries what names the join (both ends, every column, the cardinality and
//! the predicate) in its candidate, and what was measured (counts and ratios, never a value) in
//! its evidence, under a policy of its own.

use aikoql_ingestion::proposal_adapters::{link_proposals, ProposalContext, Proposed};
use aikoql_ingestion::{
    discover_connector_schema, link_json, Cardinality, ConnectorMetadata, LinkDetail, LinkStatus,
    LinkSuggestion, SourceInput,
};
use aikoql_kernel::knowledge::proposal::EvidenceKind;
use aikoql_kernel::{Value, KOID};
use std::collections::BTreeMap;

fn shop() -> ConnectorMetadata {
    discover_connector_schema(
        "sqlite",
        "db",
        &[
            ("customers", &[("id", "integer", true, false, true)][..]),
            (
                "orders",
                &[
                    ("id", "integer", true, false, true),
                    ("customer_id", "integer", false, true, false),
                ][..],
            ),
        ],
        &[],
    )
}

fn name_rule() -> LinkSuggestion {
    LinkSuggestion {
        name: "for_customer".into(),
        from: "shop.orders.customer_id".into(),
        to: "shop.customers.id".into(),
        confidence: 0.7,
        evidence: vec!["customer_id names the key of Customer (shop.customers.id)".into()],
        detail: None,
        unchecked: Some("not_checked".into()),
    }
}

fn checked(checked: u64, found: u64) -> LinkSuggestion {
    LinkSuggestion {
        confidence: 0.9,
        detail: Some(LinkDetail {
            predicate: "customer".into(),
            join_from: vec!["shop.orders.customer_id".into()],
            join_to: vec!["shop.customers.id".into()],
            cardinality: Some(Cardinality::ManyToOne),
            signals: vec![("name".into(), 0.7), ("inclusion".into(), 1.0)],
            score: 0.9,
            status: LinkStatus::Verified,
            reason: None,
            method: "in_memory".into(),
            checked,
            found: Some(found),
            observed_at: 5_000,
        }),
        unchecked: None,
        ..name_rule()
    }
}

fn propose(links: &[LinkSuggestion]) -> Vec<Proposed> {
    let meta = shop();
    let inputs = [SourceInput {
        name: "shop",
        kind: "sqlite",
        meta: &meta,
        admit: &aikoql_ingestion::NO_ADMIT,
    }];
    let snaps: BTreeMap<String, String> = [("shop".to_string(), "fp-shop".to_string())].into();
    let ctx = ProposalContext {
        tenant: Some("acme"),
        namespace: "sources",
        run: KOID([7; 16]),
        created_at: 1_000,
        sources: &inputs,
        snapshots: &snaps,
    };
    link_proposals(links, &ctx).unwrap()
}

#[test]
fn a_name_rule_link_versions_its_proposal_and_evidence() {
    let meta = shop();
    let inputs = [SourceInput {
        name: "shop",
        kind: "sqlite",
        meta: &meta,
        admit: &aikoql_ingestion::NO_ADMIT,
    }];
    let snaps: BTreeMap<String, String> = [("shop".to_string(), "fp-shop".to_string())].into();
    let ctx = ProposalContext {
        tenant: Some("acme"),
        namespace: "sources",
        run: KOID([7; 16]),
        created_at: 1_000,
        sources: &inputs,
        snapshots: &snaps,
    };
    let proposed = link_proposals(&[name_rule()], &ctx).unwrap();
    let p = &proposed[0].proposal;
    assert_eq!(p.policy_version, "suggest_links/3");
    assert_eq!(p.method_version, "3");
    assert!(p.signals.iter().all(|signal| signal.version == "3"));
    assert!(proposed[0]
        .evidence
        .iter()
        .all(|evidence| evidence.method_version == "3"));
    assert_eq!(
        p.id(Some("acme")).unwrap().to_hex(),
        "c43d604fae903588f25b3537b2682d34"
    );
}

#[test]
fn a_checked_link_names_its_join_under_its_own_policy() {
    let p = &propose(&[checked(10, 10)])[0].proposal;
    assert_eq!(p.policy_version, "suggest_links/2");
    assert_eq!(p.confidence, None);
    assert_eq!(p.score, Some(0.9));
    let Value::Map(c) = &p.candidate else {
        panic!("{:?}", p.candidate)
    };
    assert_eq!(c["predicate"], Value::Text("customer".into()));
    assert_eq!(c["cardinality"], Value::Text("many_to_one".into()));
    assert_eq!(
        c["join_from"],
        Value::List(vec![Value::Text("shop.orders.customer_id".into())])
    );
    let sig: Vec<(&str, &str, f64)> = p
        .signals
        .iter()
        .map(|s| (s.name.as_str(), s.version.as_str(), s.score))
        .collect();
    assert_eq!(sig, [("name", "2", 0.7), ("inclusion", "2", 1.0)]);
    let id = p.id(Some("acme")).unwrap().to_hex();
    assert_ne!(id, "544541467a867417a46c866a64d0ebb6");
    assert_eq!(id, "a5d61b8aa1c9a6e13310c0e946d3b789");
}

#[test]
fn the_same_join_with_other_counts_is_one_proposal_with_other_evidence() {
    let a = &propose(&[checked(10, 10)])[0];
    let b = &propose(&[checked(12, 12)])[0];
    assert_eq!(
        a.proposal.id(Some("acme")).unwrap(),
        b.proposal.id(Some("acme")).unwrap()
    );
    assert_ne!(a.proposal.evidence_refs, b.proposal.evidence_refs);
}

#[test]
fn a_checked_links_evidence_holds_counts_never_values() {
    let got = &propose(&[checked(10, 9)])[0];
    let overlap: Vec<_> = got
        .evidence
        .iter()
        .filter(|e| e.kind == EvidenceKind::ValueOverlap)
        .collect();
    assert_eq!(overlap.len(), 1, "{:?}", got.evidence);
    let e = overlap[0];
    let keys: Vec<&str> = e.summary.keys().map(String::as_str).collect();
    assert_eq!(keys, ["checked", "found", "method", "status"]);
    assert_eq!(e.summary["found"], Value::Int(9));
    assert_eq!(e.verification.as_deref(), Some("verified"));
    assert_eq!(e.observed_at, 5_000);
}

#[test]
fn the_preview_shape_of_a_name_rule_link_adds_only_that_nothing_checked_it() {
    let j = link_json(&name_rule());
    // as a set: a workspace build orders JSON keys as written (serde_json preserve_order)
    let mut keys: Vec<&str> = j.as_object().unwrap().keys().map(String::as_str).collect();
    keys.sort_unstable();
    assert_eq!(
        keys,
        [
            "confidence",
            "evidence",
            "from",
            "name",
            "to",
            "verification"
        ]
    );
    assert_eq!(
        j["verification"],
        serde_json::json!({"status": "unchecked", "reason": "not_checked"})
    );
    let j = link_json(&checked(10, 9));
    assert_eq!(j["join"]["from"][0], "shop.orders.customer_id");
    assert_eq!(j["join"]["cardinality"], "many_to_one");
    assert_eq!(j["predicate"], "customer");
    assert_eq!(j["policy_version"], "suggest_links/2");
    assert_eq!(j["verification"]["status"], "verified");
    assert_eq!(j["verification"]["found"], 9);
    assert_eq!(j["signals"][1]["name"], "inclusion");
}

#[test]
fn a_stored_link_reads_back_as_it_was_shown() {
    use aikoql_ingestion::link_from_json;
    for l in [name_rule(), checked(10, 9)] {
        assert_eq!(link_from_json(&link_json(&l)).unwrap(), l);
    }
    let mut unknown = checked(3, 1);
    if let Some(d) = unknown.detail.as_mut() {
        d.status = LinkStatus::Unverified;
        d.reason = Some("budget".into());
        d.cardinality = None;
        d.found = None;
    }
    assert_eq!(link_from_json(&link_json(&unknown)).unwrap(), unknown);
    // a record a newer server wrote, or a damaged one, is refused rather than guessed at
    let mut bad = link_json(&checked(1, 1));
    bad["verification"]["status"] = "maybe".into();
    assert!(link_from_json(&bad).is_none());
    assert!(link_from_json(&serde_json::json!({"name": "x"})).is_none());
}

#[test]
fn every_name_rule_link_says_no_check_stands_behind_it_and_why() {
    let meta = discover_connector_schema(
        "sqlite",
        "db",
        &[
            ("customers", &[("id", "integer", true, false, true)][..]),
            (
                "orders",
                &[
                    ("id", "integer", true, false, true),
                    ("customer_id", "text", false, true, false),
                ][..],
            ),
            (
                "returns",
                &[
                    ("id", "integer", true, false, true),
                    ("customer_id", "integer", false, true, false),
                ][..],
            ),
        ],
        &[],
    );
    let inputs = [SourceInput {
        name: "shop",
        kind: "sqlite",
        meta: &meta,
        admit: &aikoql_ingestion::NO_ADMIT,
    }];
    let links = aikoql_ingestion::suggest_links(&inputs, &BTreeMap::new());
    let verification = |from: &str| {
        let l = links.iter().find(|l| l.from == from).expect(from);
        link_json(l)["verification"].clone()
    };
    // text against an integer key ('1' against 1) is never compared, and says so: not a miss
    assert_eq!(
        verification("shop.orders.customer_id"),
        serde_json::json!({"status": "unchecked", "reason": "incompatible"})
    );
    assert_eq!(
        verification("shop.returns.customer_id"),
        serde_json::json!({"status": "unchecked", "reason": "not_checked"})
    );
    // and what link_json writes reads back as the same link
    for l in &links {
        let j = link_json(l);
        let back = aikoql_ingestion::link_from_json(&j).map(|x| link_json(&x));
        assert_eq!(back, Some(j));
    }
}

#[test]
fn a_recorded_link_says_why_it_was_not_verified_and_every_reason_stays_its_own() {
    // what a reviewer reads in the proposal: its status and reason, one evidence item that says so
    let said = |l: LinkSuggestion| {
        let got = &propose(&[l])[0];
        let e: Vec<_> = got
            .evidence
            .iter()
            .filter(|e| e.verification.is_some())
            .collect();
        assert_eq!(e.len(), 1, "{:?}", got.evidence);
        (
            e[0].verification.clone().unwrap(),
            e[0].summary.get("reason").cloned(),
        )
    };
    let unchecked = |why: &str| LinkSuggestion {
        unchecked: Some(why.into()),
        ..name_rule()
    };
    let unverified = |why: &str| {
        let mut l = checked(3, 0);
        let d = l.detail.as_mut().unwrap();
        d.status = LinkStatus::Unverified;
        d.reason = Some(why.into());
        d.found = None;
        d.cardinality = None;
        l
    };
    let mut seen = std::collections::BTreeSet::new();
    for (l, status, why) in [
        (unchecked("not_checked"), "unchecked", "not_checked"),
        (unchecked("incompatible"), "unchecked", "incompatible"),
        (unverified("empty_parent"), "unverified", "empty_parent"),
        (unverified("unsupported"), "unverified", "unsupported"),
        (unverified("budget"), "unverified", "budget"),
        (unverified("few_values"), "unverified", "few_values"),
    ] {
        let got = said(l);
        assert_eq!(got, (status.to_string(), Some(Value::Text(why.into()))));
        assert!(seen.insert(format!("{got:?}")), "two reasons read the same");
    }
}
