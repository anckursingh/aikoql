//! The proposal envelope every discovery adapter produces, and the evidence behind it.
//!
//! A proposal's id comes from its content: the tenant, the kind, the target namespace, the
//! normalized candidate and the policy version. Nothing else (score, evidence, status, run, time)
//! changes it, so the same inputs always name the same proposal and a retry is a no-op. Both
//! records keep every key this server does not know, like the ontology codec.

use aikoql_kernel::knowledge::proposal::{
    evidence_id, proposal_id, Basis, CompatibilityImpact, EvidenceDef, EvidenceKind, ProposalDef,
    ProposalKind, ProposalSet, ProposalStatus, Signal, SourceRef, EVIDENCE_TYPE, PROPOSAL_TYPE,
};
use aikoql_kernel::*;
use std::collections::BTreeMap;

fn t(s: &str) -> Value {
    Value::Text(s.into())
}

fn map(entries: &[(&str, Value)]) -> Value {
    Value::Map(
        entries
            .iter()
            .map(|(k, v)| (k.to_string(), v.clone()))
            .collect(),
    )
}

fn run(n: u8) -> KOID {
    KOID([n; 16])
}

/// One proposal of every kind the envelope carries, each with a small candidate.
fn one_of_each() -> Vec<(ProposalKind, Value)> {
    vec![
        (ProposalKind::Class, map(&[("name", t("Account"))])),
        (
            ProposalKind::Property,
            map(&[("class", t("Account")), ("name", t("status"))]),
        ),
        (
            ProposalKind::Relationship,
            map(&[
                ("from", t("crm.orders.account_id")),
                ("to", t("crm.accounts.id")),
                ("name", t("for_account")),
            ]),
        ),
        (
            ProposalKind::Mapping,
            map(&[
                ("source", t("crm")),
                ("physical_type", t("accounts")),
                ("class", t("Account")),
            ]),
        ),
        (
            ProposalKind::Identity,
            map(&[
                ("container", t("crm.accounts")),
                ("columns", Value::List(vec![t("id")])),
            ]),
        ),
        (ProposalKind::Term, map(&[("name", t("customer"))])),
        (ProposalKind::Metric, map(&[("name", t("revenue"))])),
        (ProposalKind::Dimension, map(&[("name", t("region"))])),
        (ProposalKind::Constraint, map(&[("name", t("positive"))])),
        (
            ProposalKind::SemanticType,
            map(&[("field", t("code")), ("type", t("enumeration"))]),
        ),
    ]
}

fn proposal(kind: ProposalKind, candidate: Value) -> ProposalDef {
    ProposalDef {
        namespace: "sources".into(),
        kind,
        candidate,
        source_refs: vec![SourceRef {
            source: "crm".into(),
            container: Some("accounts".into()),
            ..Default::default()
        }],
        method: "name-rule".into(),
        method_version: "1".into(),
        basis: Basis::DeterministicInference,
        score: Some(0.7),
        policy_version: "names-v1".into(),
        signals: vec![Signal {
            name: "same-name".into(),
            version: "1".into(),
            score: 0.7,
            ..Default::default()
        }],
        status: ProposalStatus::Proposed,
        created_at: 1_000,
        run: run(1),
        impact: CompatibilityImpact::New,
        ..Default::default()
    }
}

#[test]
fn imported_declaration_is_a_distinct_proposal_basis() {
    let basis = Basis::from_text("imported_declaration");
    assert_eq!(basis.as_str(), "imported_declaration");
    assert!(!matches!(basis, Basis::Other(_)));
    let mut p = proposal(ProposalKind::Class, map(&[("name", t("Order"))]));
    p.basis = basis;
    let decoded = ProposalDef::from_property_map(&p.to_property_map()).unwrap();
    assert_eq!(decoded.basis.as_str(), "imported_declaration");
}

// ---------------------------------------------------------------------------
// Ids
// ---------------------------------------------------------------------------

/// Pinned when the envelope was introduced: an id that changes between releases makes every stored
/// proposal look new, so these never change. A change here is a breaking change.
const GOLDEN: &[&str] = &[
    "92c7ad138a1c43315ec10fd9d63dd7f7",
    "ac1467f074b9228ffac6a76bb84d6cf3",
    "7c254f06fc7939484541b3165c0cb6ea",
    "382ae579db80022c5f6547df9cf560f1",
    "5f1168911e8d44a462b9888c52d368a4",
    "7167a6237954ac43d757952771285f1c",
    "613d8655237113acc6fd95ade53dc031",
    "dc835916821e35356f464545e444e121",
    "37c817bb3c008797597dbda62db29362",
    // semantic_type, appended later: the ids above did not move
    "04941ed40d13a65d5a7623a7e417c41c",
];

#[test]
fn proposal_ids_are_stable() {
    let kinds = one_of_each();
    assert_eq!(kinds.len(), GOLDEN.len());
    let mut seen = BTreeMap::new();
    for ((kind, candidate), golden) in kinds.into_iter().zip(GOLDEN) {
        let p = proposal(kind.clone(), candidate.clone());
        let id = p.id(Some("acme")).unwrap();
        assert_eq!(id.to_hex(), *golden, "{kind:?}");
        assert_eq!(
            id,
            proposal_id(Some("acme"), &kind, "sources", &candidate, "names-v1").unwrap()
        );
        assert!(
            seen.insert(id, kind).is_none(),
            "two kinds share an id: {id:?}"
        );
    }
}

#[test]
fn a_proposal_id_depends_on_its_content_only() {
    for (kind, candidate) in one_of_each() {
        let base = proposal(kind.clone(), candidate.clone());
        let id = base.id(Some("acme")).unwrap();
        // what a proposal says about itself does not name it
        let mut other = base.clone();
        other.score = Some(0.1);
        other.signals.clear();
        other.evidence_refs = vec![run(9)];
        other.status = ProposalStatus::Other("rejected".into());
        other.created_at = 99;
        other.run = run(2);
        other.warnings = vec!["ONT-REL-001".into()];
        other.impact = CompatibilityImpact::ConflictsWithPublished;
        other.method = "other".into();
        other.source_refs.clear();
        assert_eq!(other.id(Some("acme")).unwrap(), id, "{kind:?}");
        // what it proposes, where, for whom and under which policy does
        let mut changed = Vec::new();
        let mut p = base.clone();
        p.namespace = "other".into();
        changed.push(p);
        let mut p = base.clone();
        p.policy_version = "names-v2".into();
        changed.push(p);
        let mut p = base.clone();
        p.candidate = map(&[("name", t("Other"))]);
        changed.push(p);
        for p in changed {
            assert_ne!(p.id(Some("acme")).unwrap(), id, "{kind:?}");
        }
        assert_ne!(base.id(Some("beta")).unwrap(), id, "{kind:?}: tenant");
        assert_ne!(base.id(None).unwrap(), id, "{kind:?}: no tenant");
    }
}

#[test]
fn a_candidate_names_one_proposal_whatever_order_it_was_built_in() {
    let mut rng = 0x9E37_79B9_7F4A_7C15u64;
    for (kind, candidate) in one_of_each() {
        let Value::Map(m) = &candidate else {
            unreachable!()
        };
        let id = proposal(kind.clone(), candidate.clone())
            .id(Some("acme"))
            .unwrap();
        for _ in 0..50 {
            let mut entries: Vec<_> = m.iter().collect();
            for i in (1..entries.len()).rev() {
                rng ^= rng << 13;
                rng ^= rng >> 7;
                rng ^= rng << 17;
                entries.swap(i, (rng % (i as u64 + 1)) as usize);
            }
            let rebuilt: BTreeMap<String, Value> = entries
                .into_iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            let p = proposal(kind.clone(), Value::Map(rebuilt));
            assert_eq!(p.id(Some("acme")).unwrap(), id, "{kind:?}");
        }
    }
}

#[test]
fn a_float_in_a_candidate_is_refused() {
    // a float's text differs by platform and precision: it can't name anything
    for c in [
        map(&[("score", Value::Float(0.7))]),
        map(&[(
            "nested",
            Value::List(vec![map(&[("x", Value::Float(1.0))])]),
        )]),
    ] {
        let e = proposal(ProposalKind::Class, c)
            .id(Some("acme"))
            .unwrap_err()
            .to_string();
        assert!(e.contains("candidate_definition"), "{e}");
    }
}

#[test]
fn evidence_ids_come_from_content() {
    let e = evidence();
    let id = e.id(Some("acme")).unwrap();
    assert_eq!(id, evidence_id(Some("acme"), &e).unwrap());
    let mut same = e.clone();
    same.observed_at = 7;
    same.signals.clear();
    assert_eq!(
        same.id(Some("acme")).unwrap(),
        id,
        "time and scores don't name evidence"
    );
    let mut other = e.clone();
    other.method_version = "2".into();
    assert_ne!(other.id(Some("acme")).unwrap(), id);
    let mut other = e.clone();
    other.summary.insert("rows".into(), Value::Int(11));
    assert_ne!(other.id(Some("acme")).unwrap(), id);
    let mut other = e.clone();
    other.subject = "crm.accounts.email".into();
    assert_ne!(other.id(Some("acme")).unwrap(), id);
    assert_ne!(e.id(Some("beta")).unwrap(), id);
}

// ---------------------------------------------------------------------------
// Codec
// ---------------------------------------------------------------------------

fn evidence() -> EvidenceDef {
    EvidenceDef {
        subject: "crm.accounts.id".into(),
        kind: EvidenceKind::DeclaredSchema,
        source_ref: Some(SourceRef {
            source: "crm".into(),
            container: Some("accounts".into()),
            field: Some("id".into()),
            snapshot: Some("fp-1".into()),
            ..Default::default()
        }),
        method: "declared-key".into(),
        method_version: "1".into(),
        observed_at: 1_000,
        summary: [("declared".to_string(), Value::Bool(true))].into(),
        signals: vec![Signal {
            name: "declared".into(),
            version: "1".into(),
            score: 1.0,
            ..Default::default()
        }],
        ..Default::default()
    }
}

#[test]
fn every_proposal_kind_round_trips() {
    for (kind, candidate) in one_of_each() {
        let mut p = proposal(kind, candidate);
        p.evidence_refs = vec![run(3), run(4)];
        p.warnings = vec!["ONT-REL-001".into()];
        p.target_version = Some("1.0".into());
        let m = p.to_property_map();
        let back = ProposalDef::from_property_map(&m).unwrap();
        assert!(
            back.extra.is_empty(),
            "a known key was kept as unknown: {:?}",
            back.extra
        );
        assert!(back.source_refs.iter().all(|r| r.extra.is_empty()));
        assert!(back.signals.iter().all(|s| s.extra.is_empty()));
        assert_eq!(back, p);
        assert_eq!(back.to_property_map(), m);
    }
    for kind in [
        ProposalKind::Other("federated".into()),
        ProposalKind::Other("<b>x</b>".into()),
    ] {
        let p = proposal(kind, map(&[("name", t("x"))]));
        assert_eq!(
            ProposalDef::from_property_map(&p.to_property_map()).unwrap(),
            p
        );
    }
    let e = evidence();
    let back = EvidenceDef::from_property_map(&e.to_property_map()).unwrap();
    assert!(back.extra.is_empty() && back.source_ref.as_ref().unwrap().extra.is_empty());
    assert_eq!(back, e);
    assert_eq!(PROPOSAL_TYPE, "aikoql:proposal");
    assert_eq!(EVIDENCE_TYPE, "aikoql:evidence");
}

#[test]
fn a_score_is_never_stored_as_confidence() {
    let m = proposal(ProposalKind::Class, map(&[("name", t("A"))])).to_property_map();
    assert!(m.contains_key("score") && m.contains_key("policy_version"));
    assert!(!m.contains_key("confidence"), "{m:?}");
    // a calibrated confidence needs its calibration
    let mut p = proposal(ProposalKind::Class, map(&[("name", t("A"))]));
    p.confidence = Some(0.9);
    let mut m = p.to_property_map();
    let e = ProposalDef::from_property_map(&m).unwrap_err().to_string();
    assert!(e.contains("calibration"), "{e}");
    m.insert("calibration".into(), t("cal-2026-12"));
    let back = ProposalDef::from_property_map(&m).unwrap();
    assert_eq!(back.confidence, Some(0.9));
}

#[test]
fn a_malformed_field_is_refused_by_name() {
    let good = proposal(ProposalKind::Class, map(&[("name", t("A"))])).to_property_map();
    for (key, v) in [
        ("kind", Value::Int(1)),
        ("ontology_namespace", Value::Null),
        ("score", t("high")),
        ("created_at", Value::Int(-1)),
        ("discovery_run_id", t("not-hex")),
        ("evidence_refs", Value::List(vec![t("zz")])),
        ("signals", Value::List(vec![t("x")])),
        ("warnings", Value::List(vec![Value::Int(3)])),
        (
            "source_refs",
            Value::List(vec![map(&[("source", Value::Int(1))])]),
        ),
    ] {
        let mut m = good.clone();
        m.insert(key.into(), v.clone());
        let e = ProposalDef::from_property_map(&m)
            .expect_err(&format!("{key} {v:?}"))
            .to_string();
        assert!(e.contains(key), "{key}: {e}");
    }
    let good = evidence().to_property_map();
    for (key, v) in [
        ("evidence_kind", Value::Bool(true)),
        ("subject", Value::Int(2)),
        ("observed_at", t("now")),
        ("summary", Value::List(vec![])),
    ] {
        let mut m = good.clone();
        m.insert(key.into(), v.clone());
        let e = EvidenceDef::from_property_map(&m)
            .expect_err(&format!("{key} {v:?}"))
            .to_string();
        assert!(e.contains(key), "{key}: {e}");
    }
}

#[test]
fn a_schema_version_is_kept_and_a_malformed_one_is_refused_by_code() {
    for (decode, mut m) in [
        (
            0,
            proposal(ProposalKind::Class, map(&[("name", t("A"))])).to_property_map(),
        ),
        (1, evidence().to_property_map()),
    ] {
        let check = |m: &PropertyMap| -> KResult<PropertyMap> {
            if decode == 0 {
                ProposalDef::from_property_map(m).map(|p| p.to_property_map())
            } else {
                EvidenceDef::from_property_map(m).map(|e| e.to_property_map())
            }
        };
        m.insert("schema_version".into(), Value::Int(2));
        assert_eq!(check(&m).unwrap(), m, "a newer version reads and is kept");
        for bad in [Value::Int(0), Value::Int(-3), t("2"), Value::Float(1.0)] {
            m.insert("schema_version".into(), bad.clone());
            let e = check(&m).expect_err(&format!("{bad:?}")).to_string();
            assert!(e.contains("ONT-CODEC-002"), "{bad:?}: {e}");
        }
    }
}

// ---------------------------------------------------------------------------
// Unknown keys, seeded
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
        match self.below(if depth > 2 { 6 } else { 8 }) {
            0 => Value::Null,
            1 => Value::Bool(self.below(2) == 0),
            2 => Value::Int([0, -1, i64::MIN, i64::MAX][self.below(4) as usize]),
            3 => Value::Float([1.5, -0.0, f64::MAX][self.below(3) as usize]),
            4 => t(["", "x", "ünï", "a\nb"][self.below(4) as usize]),
            5 => Value::Bytes(vec![0, 255]),
            6 => Value::List((0..self.below(3)).map(|_| self.value(depth + 1)).collect()),
            _ => Value::Map(
                (0..self.below(3))
                    .map(|i| (format!("k{i}"), self.value(depth + 1)))
                    .collect(),
            ),
        }
    }
}

fn iters() -> u64 {
    std::env::var("AIKOQL_FUZZ_ITERS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(500)
}

/// Inserts `x_<n>` keys at the top of `m` and inside the first map of each list key.
fn with_unknown(m: &mut PropertyMap, r: &mut Rng, lists: &[&str]) -> usize {
    let mut added = 0;
    for i in 0..r.below(3) {
        m.insert(format!("x_top_{i}"), r.value(0));
        added += 1;
    }
    for key in lists {
        if let Some(Value::List(l)) = m.get_mut(*key) {
            if let Some(Value::Map(item)) = l.first_mut() {
                if r.below(2) == 0 {
                    item.insert("x_item".into(), r.value(0));
                    added += 1;
                }
            }
        }
    }
    if let Some(Value::Map(sr)) = m.get_mut("source_ref") {
        sr.insert("x_ref".into(), Value::Int(1));
        added += 1;
    }
    added
}

#[test]
fn unknown_keys_survive_any_seeded_round_trip() {
    let mut exercised = 0;
    for seed in 1..=iters() {
        let mut r = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
        let kinds = one_of_each();
        let (kind, candidate) = kinds[r.below(kinds.len() as u64) as usize].clone();
        let mut m = proposal(kind, candidate).to_property_map();
        exercised += with_unknown(&mut m, &mut r, &["source_refs", "signals"]);
        let p = ProposalDef::from_property_map(&m).unwrap_or_else(|e| panic!("seed {seed}: {e}"));
        assert_eq!(p.to_property_map(), m, "seed {seed}");
        let mut m = evidence().to_property_map();
        exercised += with_unknown(&mut m, &mut r, &["signal_scores"]);
        let e = EvidenceDef::from_property_map(&m).unwrap_or_else(|e| panic!("seed {seed}: {e}"));
        assert_eq!(e.to_property_map(), m, "seed {seed}");
    }
    assert!(exercised > 0, "no seed added an unknown key");
}

// ---------------------------------------------------------------------------
// Merging
// ---------------------------------------------------------------------------

/// A proposal of one fixed candidate, as one run saw it: seeded evidence, sources, warnings,
/// unknown keys and scalars.
fn seen_by(r: &mut Rng, n: u8) -> ProposalDef {
    let mut p = proposal(
        ProposalKind::Identity,
        map(&[
            ("container", t("crm.accounts")),
            ("columns", Value::List(vec![t("id")])),
        ]),
    );
    p.evidence_refs = (0..r.below(4))
        .map(|_| run(r.below(6) as u8 + 10))
        .collect();
    p.source_refs = (0..r.below(3))
        .map(|_| SourceRef {
            source: ["crm", "shop"][r.below(2) as usize].into(),
            snapshot: Some(format!("fp-{}", r.below(3))),
            ..Default::default()
        })
        .collect();
    p.warnings = (0..r.below(3))
        .map(|_| ["ONT-REL-001", "ONT-REL-002"][r.below(2) as usize].into())
        .collect();
    p.score = Some(r.below(100) as f64 / 100.0);
    p.created_at = r.below(4);
    p.run = run(n);
    let mut m = p.to_property_map();
    if r.below(2) == 0 {
        m.insert(format!("x_run_{n}"), Value::Int(i64::from(n)));
    }
    ProposalDef::from_property_map(&m).unwrap()
}

fn sorted<T: Ord + Clone>(v: impl IntoIterator<Item = T>) -> Vec<T> {
    let mut v: Vec<T> = v.into_iter().collect();
    v.sort();
    v.dedup();
    v
}

#[test]
fn merge_keeps_every_evidence() {
    for seed in 1..=iters() {
        let mut r = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
        let (a, b, c) = (seen_by(&mut r, 1), seen_by(&mut r, 2), seen_by(&mut r, 3));
        let ab_c = a.merge(&b).unwrap().merge(&c).unwrap();
        // every order gives the same proposal
        for (x, y, z) in [
            (&a, &c, &b),
            (&b, &a, &c),
            (&b, &c, &a),
            (&c, &a, &b),
            (&c, &b, &a),
        ] {
            assert_eq!(x.merge(y).unwrap().merge(z).unwrap(), ab_c, "seed {seed}");
        }
        assert_eq!(
            a.merge(&b.merge(&c).unwrap()).unwrap(),
            ab_c,
            "seed {seed}: grouping"
        );
        assert_eq!(ab_c.merge(&ab_c).unwrap(), ab_c, "seed {seed}: idempotent");
        assert_eq!(
            ab_c.merge(&a).unwrap(),
            ab_c,
            "seed {seed}: a part adds nothing"
        );
        // nothing any run saw is lost
        let all = [&a, &b, &c];
        assert_eq!(
            ab_c.evidence_refs,
            sorted(all.iter().flat_map(|p| p.evidence_refs.clone())),
            "seed {seed}"
        );
        assert_eq!(
            ab_c.warnings,
            sorted(all.iter().flat_map(|p| p.warnings.clone())),
            "seed {seed}"
        );
        for p in all {
            for s in &p.source_refs {
                assert!(ab_c.source_refs.contains(s), "seed {seed}: lost {s:?}");
            }
            for (k, v) in p.extra.iter() {
                assert_eq!(ab_c.extra.get(k), Some(v), "seed {seed}: lost {k}");
            }
        }
        // what a run computed comes from the latest run
        let latest = all.iter().max_by_key(|p| (p.created_at, p.run)).unwrap();
        assert_eq!(
            (ab_c.score, ab_c.run, ab_c.created_at),
            (latest.score, latest.run, latest.created_at),
            "seed {seed}"
        );
        assert_eq!(ab_c.id(Some("acme")).unwrap(), a.id(Some("acme")).unwrap());
    }
}

#[test]
fn proposals_with_different_ids_never_merge() {
    let a = proposal(ProposalKind::Class, map(&[("name", t("A"))]));
    for b in [
        proposal(ProposalKind::Class, map(&[("name", t("B"))])),
        proposal(ProposalKind::Term, map(&[("name", t("A"))])),
        ProposalDef {
            policy_version: "names-v2".into(),
            ..a.clone()
        },
        ProposalDef {
            namespace: "other".into(),
            ..a.clone()
        },
    ] {
        assert!(a.merge(&b).is_err(), "{b:?}");
    }
}

#[test]
fn conflicting_candidates_stay_visible() {
    let key = |cols: &[&str]| {
        proposal(
            ProposalKind::Identity,
            map(&[
                ("container", t("crm.accounts")),
                ("columns", Value::List(cols.iter().map(|c| t(c)).collect())),
            ]),
        )
    };
    let (by_id, by_email) = (key(&["id"]), key(&["email"]));
    let mut again = by_id.clone();
    again.evidence_refs = vec![run(7)];
    for order in [
        vec![&by_id, &by_email, &again],
        vec![&by_email, &again, &by_id],
    ] {
        let mut set = ProposalSet::new(Some("acme"));
        for p in order {
            set.add(p.clone()).unwrap();
        }
        let got: Vec<_> = set.iter().map(|(_, p)| p.candidate.clone()).collect();
        assert_eq!(got.len(), 2, "two keys for one container are two proposals");
        assert!(got.contains(&by_id.candidate) && got.contains(&by_email.candidate));
        let id = by_id.id(Some("acme")).unwrap();
        assert_eq!(set.get(&id).unwrap().evidence_refs, vec![run(7)]);
    }
}
