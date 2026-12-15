//! Every discovery output becomes proposals in the one envelope: key, link and merge suggestions,
//! the source draft, the document IR path and entity resolution. Each proposal maps one-to-one
//! onto what the adapter was given, carries its score unchanged and labelled as a score, and
//! points at evidence it brings along.

use aikoql_ingestion::proposal_adapters::{
    class_merge_proposals, draft_proposals, identity_proposals, ir_proposals, link_proposals,
    resolution_proposals, ProposalContext, Proposed,
};
use aikoql_ingestion::{
    definition_from_sources, discover_connector_schema, suggest_identities, suggest_links,
    suggest_merges, ClassProposal, ConnectorMetadata, Evidence, LinkDetail, LinkStatus,
    LinkSuggestion, MatchScore, MergeSuggestion, OntologyProposal, PropertyMatch, PropertyProposal,
    RelationshipProposal, ResolutionCandidate, SourceInput,
};
use aikoql_kernel::knowledge::proposal::{Basis, EvidenceKind, ProposalKind};
use aikoql_kernel::{Value, KOID};
use std::collections::BTreeMap;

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
}

fn iters() -> u64 {
    std::env::var("AIKOQL_FUZZ_ITERS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(200)
}

type Col = (&'static str, &'static str, bool, bool, bool);

/// Table and column names that make the suggesters fire: shared names, `<thing>_id` columns,
/// synonyms and keys.
const TABLES: &[&str] = &[
    "customers",
    "clients",
    "accounts",
    "orders",
    "devices",
    "visits",
];
const COLS: &[Col] = &[
    ("id", "integer", true, false, true),
    ("email", "text", false, false, true),
    ("customer_id", "integer", false, true, false),
    ("account_id", "integer", false, true, false),
    ("device_id", "text", false, true, false),
    ("client_id", "integer", false, true, false),
    ("name", "text", false, true, false),
    ("total", "numeric", false, true, false),
];

fn schema(r: &mut Rng, kind: &str) -> ConnectorMetadata {
    let mut tables: Vec<(&str, Vec<Col>)> = Vec::new();
    for t in TABLES {
        if r.below(2) == 0 {
            let cols = COLS.iter().filter(|_| r.below(2) == 0).copied().collect();
            tables.push((t, cols));
        }
    }
    let refs: Vec<(&str, &[Col])> = tables.iter().map(|(t, c)| (*t, c.as_slice())).collect();
    discover_connector_schema(kind, "db", &refs, &[])
}

const SOURCES: &[(&str, &str)] = &[
    ("crm", "postgres"),
    ("shop", "sqlite"),
    ("events", "mongodb"),
];

fn snapshots() -> BTreeMap<String, String> {
    SOURCES
        .iter()
        .map(|(n, _)| (n.to_string(), format!("fp-{n}")))
        .collect()
}

fn ctx<'a>(
    snapshots: &'a BTreeMap<String, String>,
    sources: &'a [SourceInput<'a>],
) -> ProposalContext<'a> {
    ProposalContext {
        tenant: Some("acme"),
        namespace: "sources",
        run: KOID([7; 16]),
        created_at: 1_000,
        sources,
        snapshots,
    }
}

/// What every adapter output must hold, whatever produced it.
fn envelope_law(what: &str, out: &[Proposed]) {
    let mut ids = BTreeMap::new();
    for p in out {
        let id = p.proposal.id(Some("acme")).unwrap();
        assert!(
            ids.insert(id, ()).is_none(),
            "{what}: two proposals share an id"
        );
        let mut refs: Vec<KOID> = p
            .evidence
            .iter()
            .map(|e| e.id(Some("acme")).unwrap())
            .collect();
        refs.sort();
        refs.dedup();
        assert_eq!(p.proposal.evidence_refs, refs, "{what}: evidence_refs");
        assert!(
            !p.evidence.is_empty(),
            "{what}: a proposal without evidence"
        );
        assert!(!p.proposal.policy_version.is_empty(), "{what}");
        assert_eq!(p.proposal.run, KOID([7; 16]));
        assert_eq!(p.proposal.namespace, "sources");
        let m = p.proposal.to_property_map();
        assert!(!m.contains_key("confidence"), "{what}: {m:?}");
        for e in &p.evidence {
            assert!(
                e.summary.values().all(|v| !matches!(v, Value::Float(_))),
                "{what}"
            );
        }
    }
}

fn score_of(confidence: f32) -> Option<f64> {
    Some(f64::from(confidence))
}

fn bits(s: Option<f64>) -> Option<u64> {
    s.map(f64::to_bits)
}

#[test]
fn suggestions_become_proposals_one_to_one() {
    let snaps = snapshots();
    let mut fired = [0usize; 3];
    for seed in 1..=iters() {
        let mut r = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
        let metas: Vec<ConnectorMetadata> =
            SOURCES.iter().map(|(_, k)| schema(&mut r, k)).collect();
        let inputs: Vec<SourceInput> = SOURCES
            .iter()
            .zip(&metas)
            .map(|((name, kind), meta)| SourceInput {
                name,
                kind,
                meta,
                admit: &aikoql_ingestion::NO_ADMIT,
            })
            .collect();

        let keys = suggest_identities(&inputs);
        let got = identity_proposals(&keys, &ctx(&snaps, &inputs)).unwrap();
        assert_eq!(got.len(), keys.len(), "seed {seed}: keys");
        envelope_law("keys", &got);
        for (s, p) in keys.iter().zip(&got) {
            let p = &p.proposal;
            assert_eq!(p.kind, ProposalKind::Identity);
            let Value::Map(c) = &p.candidate else {
                panic!()
            };
            assert_eq!(c["container"], Value::Text(s.container.clone()));
            let cols: Vec<Value> = s.columns.iter().map(|c| Value::Text(c.clone())).collect();
            assert_eq!(c["columns"], Value::List(cols));
            assert_eq!(bits(p.score), bits(score_of(s.confidence)), "seed {seed}");
            let basis = if s.declared {
                Basis::ObservedFact
            } else {
                Basis::DeterministicInference
            };
            assert_eq!(p.basis, basis);
            let source = s.container.split('.').next().unwrap();
            assert_eq!(
                p.source_refs[0].snapshot.as_deref(),
                Some(snaps[source].as_str())
            );
        }
        fired[0] += keys.len();

        let declared: BTreeMap<String, Vec<String>> = keys
            .iter()
            .map(|k| (k.container.clone(), k.columns.clone()))
            .collect();
        let links = suggest_links(&inputs, &declared);
        let got = link_proposals(&links, &ctx(&snaps, &inputs)).unwrap();
        assert_eq!(got.len(), links.len(), "seed {seed}: links");
        envelope_law("links", &got);
        for (s, p) in links.iter().zip(&got) {
            let p = &p.proposal;
            assert_eq!(p.kind, ProposalKind::Relationship);
            let Value::Map(c) = &p.candidate else {
                panic!()
            };
            for (k, v) in [("from", &s.from), ("to", &s.to), ("name", &s.name)] {
                assert_eq!(c[k], Value::Text(v.clone()), "seed {seed}");
            }
            assert_eq!(bits(p.score), bits(score_of(s.confidence)), "seed {seed}");
            assert_eq!(p.source_refs.len(), 2, "both ends");
        }
        fired[1] += links.len();

        let merges = suggest_merges(&inputs);
        let got = class_merge_proposals(&merges, &ctx(&snaps, &inputs)).unwrap();
        assert_eq!(got.len(), merges.len(), "seed {seed}: merges");
        envelope_law("merges", &got);
        for (s, p) in merges.iter().zip(&got) {
            assert_eq!(p.proposal.kind, ProposalKind::Class);
            assert_eq!(bits(p.proposal.score), bits(score_of(s.confidence)));
            // the pair names one proposal in either order
            let swapped = MergeSuggestion {
                a: s.b.clone(),
                b: s.a.clone(),
                properties: s
                    .properties
                    .iter()
                    .map(|m| PropertyMatch {
                        a_field: m.b_field.clone(),
                        b_field: m.a_field.clone(),
                        ..m.clone()
                    })
                    .collect(),
                ..s.clone()
            };
            let back = class_merge_proposals(&[swapped], &ctx(&snaps, &inputs)).unwrap();
            assert_eq!(
                back[0].proposal.id(Some("acme")).unwrap(),
                p.proposal.id(Some("acme")).unwrap(),
                "seed {seed}"
            );
        }
        fired[2] += merges.len();
    }
    assert!(
        fired.iter().all(|n| *n > 0),
        "an adapter was never exercised: {fired:?}"
    );
}

#[test]
fn the_source_draft_becomes_one_proposal_per_definition() {
    let snaps = snapshots();
    let mut r = Rng(42);
    let metas: Vec<ConnectorMetadata> = SOURCES.iter().map(|(_, k)| schema(&mut r, k)).collect();
    let inputs: Vec<SourceInput> = SOURCES
        .iter()
        .zip(&metas)
        .map(|((name, kind), meta)| SourceInput {
            name,
            kind,
            meta,
            admit: &aikoql_ingestion::NO_ADMIT,
        })
        .collect();
    let draft = definition_from_sources(&inputs, &[]);
    let got = draft_proposals(&draft, &ctx(&snaps, &inputs)).unwrap();
    envelope_law("draft", &got);
    let count = |section: &str| match &draft.definition[section] {
        serde_json::Value::Array(a) => a.len(),
        _ => 0,
    };
    for (kind, section) in [
        (ProposalKind::Class, "classes"),
        (ProposalKind::Mapping, "mappings"),
        (ProposalKind::Property, "property_defs"),
        (ProposalKind::Relationship, "relationships"),
    ] {
        let n = got.iter().filter(|p| p.proposal.kind == kind).count();
        assert_eq!(n, count(section), "{section}");
    }
    assert!(
        got.iter().all(|p| p.proposal.score.is_none()),
        "a draft is not scored"
    );
}

fn ir_evidence() -> Vec<Evidence> {
    vec![Evidence {
        document_id: Some("doc-1".into()),
        page: Some(3),
        source: None,
        extractor: "mock".into(),
        model: Some("mock-v1".into()),
        confidence: 0.6,
    }]
}

#[test]
fn the_document_path_is_labelled_experimental() {
    let snaps = snapshots();
    let ir = OntologyProposal {
        classes: vec![ClassProposal {
            name: "Invoice".into(),
            parent: None,
            description: Some("from a document".into()),
            signal_count: 2,
            confidence: 0.55,
            evidence: ir_evidence(),
        }],
        properties: vec![PropertyProposal {
            name: "total".into(),
            class_name: "Invoice".into(),
            value_type: "Float".into(),
            required: false,
            confidence: 0.4,
            evidence: ir_evidence(),
        }],
        relationships: vec![RelationshipProposal {
            name: "billed_to".into(),
            domain: Some("Invoice".into()),
            range: Some("Account".into()),
            cardinality: None,
            confidence: 0.3,
            evidence: ir_evidence(),
        }],
        document_id: Some("doc-1".into()),
        method: "ir-discovery-mock".into(),
    };
    let got = ir_proposals(&ir, &ctx(&snaps, &[])).unwrap();
    assert_eq!(got.len(), 3);
    envelope_law("ir", &got);
    let want = [0.55f32, 0.4, 0.3];
    for (p, c) in got.iter().zip(want) {
        assert!(
            p.proposal.warnings.contains(&"ONT-GOV-001".to_string()),
            "{p:?}"
        );
        assert_eq!(bits(p.proposal.score), bits(score_of(c)));
        assert_eq!(p.proposal.method, "ir-discovery-mock");
    }
}

#[test]
fn entity_resolution_becomes_identity_proposals() {
    let snaps = snapshots();
    let cand = |name: &str, matched: Option<&str>, c: f32| ResolutionCandidate {
        entity_name: name.into(),
        entity_type: Some("Organization".into()),
        matched_koid: matched.map(String::from),
        candidates: matched
            .map(|k| {
                vec![MatchScore {
                    koid: k.into(),
                    name: name.into(),
                    score: c,
                    method: "exact_name".into(),
                }]
            })
            .unwrap_or_default(),
        needs_creation: matched.is_none(),
        confidence: c,
        evidence: ir_evidence(),
    };
    let input = vec![
        cand("Acme", Some("01a245a7e0f00000000000000000a9c9"), 0.9),
        cand("Globex", None, 0.0),
    ];
    let got = resolution_proposals(&input, &ctx(&snaps, &[])).unwrap();
    assert_eq!(got.len(), 2);
    envelope_law("resolution", &got);
    for (c, p) in input.iter().zip(&got) {
        assert_eq!(p.proposal.kind, ProposalKind::Identity);
        assert_eq!(bits(p.proposal.score), bits(score_of(c.confidence)));
    }
}

#[test]
fn score_without_calibration_is_labelled_score() {
    // every adapter's every proposal: a score with its policy, or no score; never a confidence
    let snaps = snapshots();
    let mut r = Rng(7);
    let metas: Vec<ConnectorMetadata> = SOURCES.iter().map(|(_, k)| schema(&mut r, k)).collect();
    let inputs: Vec<SourceInput> = SOURCES
        .iter()
        .zip(&metas)
        .map(|((name, kind), meta)| SourceInput {
            name,
            kind,
            meta,
            admit: &aikoql_ingestion::NO_ADMIT,
        })
        .collect();
    let keys = suggest_identities(&inputs);
    let declared = keys
        .iter()
        .map(|k| (k.container.clone(), k.columns.clone()))
        .collect();
    let c = ctx(&snaps, &inputs);
    let mut all = identity_proposals(&keys, &c).unwrap();
    let links = suggest_links(&inputs, &declared);
    // the same links as if checked against their source's values
    let checked: Vec<LinkSuggestion> = links
        .iter()
        .map(|l| LinkSuggestion {
            detail: Some(LinkDetail {
                predicate: "thing".into(),
                join_from: vec![l.from.clone()],
                join_to: vec![l.to.clone()],
                cardinality: None,
                signals: vec![("name".into(), 0.7), ("inclusion".into(), 1.0)],
                score: 0.85,
                status: LinkStatus::Unverified,
                reason: Some("partial_parent".into()),
                method: "none".into(),
                checked: 0,
                found: None,
                observed_at: 1,
            }),
            ..l.clone()
        })
        .collect();
    assert!(!checked.is_empty());
    all.extend(link_proposals(&links, &c).unwrap());
    all.extend(link_proposals(&checked, &c).unwrap());
    all.extend(class_merge_proposals(&suggest_merges(&inputs), &c).unwrap());
    all.extend(draft_proposals(&definition_from_sources(&inputs, &[]), &c).unwrap());
    assert!(all.len() > 3);
    for p in &all {
        let m = p.proposal.to_property_map();
        assert!(
            !m.contains_key("confidence") && !m.contains_key("calibration"),
            "{m:?}"
        );
        assert!(m.contains_key("policy_version"));
        assert_eq!(p.proposal.confidence, None);
        for s in &p.proposal.signals {
            assert!(!s.name.is_empty() && !s.version.is_empty());
        }
    }
}

/// PR 12 C3: two DIFFERENT sources whose revealed low-cardinality columns share a code list
/// yield one Identity proposal (method identity_overlap/1) with counts-only evidence; a
/// coincidental vocabulary proposes nothing; a same-source pair is never compared; the candidate
/// names only the endpoint pair, so the same fixture proposes the same id twice.
#[test]
fn identity_overlap_proposes_a_shared_code_list_and_nothing_coincidental() {
    use aikoql_ingestion::proposal_adapters::identity_overlap_proposals;
    use aikoql_ingestion::{ConnectorMetadata, ContainerInfo, FieldInfo, FieldProfile};

    let field = |name: &str, code_list: Vec<String>| FieldInfo {
        name: name.into(),
        data_type: "text".into(),
        is_primary_key: false,
        nullable: true,
        is_unique: false,
        provenance: Default::default(),
        profile: Some(FieldProfile {
            code_list: Some(code_list.clone()),
            distinct: Some(code_list.len() as u64),
            null_ratio: Some(0.05),
            uniqueness: Some(1.0),
            ..Default::default()
        }),
    };
    let lgd = ConnectorMetadata {
        containers: vec![ContainerInfo {
            name: "lgd_district".into(),
            fields: vec![
                field(
                    "district_code",
                    (101..=108).map(|i| i.to_string()).collect(),
                ),
                // a same-source pair: never compared, whatever it shares
                field("alt_code", (101..=108).map(|i| i.to_string()).collect()),
                // a cross-source stop-set vocabulary: proposes nothing
                field("sex", vec!["m".into(), "f".into(), "y".into()]),
            ],
            ..Default::default()
        }],
        ..Default::default()
    };
    let udyam = ConnectorMetadata {
        containers: vec![ContainerInfo {
            name: "udyam_units".into(),
            fields: vec![
                field(
                    "district_code",
                    (102..=109).map(|i| i.to_string()).collect(),
                ),
                field("sex", vec!["m".into(), "f".into(), "x".into()]),
            ],
            ..Default::default()
        }],
        ..Default::default()
    };
    let inputs = [
        SourceInput {
            name: "lgd",
            kind: "postgres",
            meta: &lgd,
            admit: &aikoql_ingestion::NO_ADMIT,
        },
        SourceInput {
            name: "udyam",
            kind: "postgres",
            meta: &udyam,
            admit: &aikoql_ingestion::NO_ADMIT,
        },
    ];
    let snaps = BTreeMap::from([
        ("lgd".to_string(), "fp-lgd".to_string()),
        ("udyam".to_string(), "fp-udyam".to_string()),
    ]);
    let profiled = [("lgd", &lgd), ("udyam", &udyam)];
    let got =
        identity_overlap_proposals(&ctx(&snaps, &inputs), &profiled, &mut Vec::new()).unwrap();
    // the two code-list pairs (alt_code overlaps udyam's list too); the same-source pair and
    // the stop-set vocabulary propose nothing
    assert_eq!(got.len(), 2, "{got:?}");
    let subjects: Vec<&str> = got.iter().map(|p| p.evidence[0].subject.as_str()).collect();
    assert!(
        subjects
            .iter()
            .any(|s| s.starts_with("lgd.lgd_district.district_code ~ udyam")),
        "{subjects:?}"
    );
    assert!(
        subjects
            .iter()
            .any(|s| s.starts_with("lgd.lgd_district.alt_code ~ udyam")),
        "{subjects:?}"
    );
    assert!(
        subjects.iter().all(|s| !s.contains("sex")),
        "the stop-set proposes nothing: {subjects:?}"
    );
    assert!(
        subjects.iter().all(|s| !s.contains("~ lgd.")),
        "a same-source pair is never compared: {subjects:?}"
    );
    let p = &got[0].proposal;
    assert_eq!(p.kind, ProposalKind::Identity);
    assert_eq!(p.method, "identity_overlap");
    assert_eq!(p.method_version, "1");
    assert!(
        p.score.unwrap() > 0.4,
        "the shared code list scores high: {p:?}"
    );
    let Value::Map(c) = &p.candidate else {
        panic!("candidate is the endpoint pair")
    };
    for k in ["a", "b"] {
        let Value::Map(e) = &c[k] else {
            panic!("{k} is an endpoint map")
        };
        assert!(e.contains_key("source") && e.contains_key("container") && e.contains_key("field"));
    }
    assert_eq!(p.source_refs.len(), 2);
    // evidence: counts and ratios only — never a source value
    let ev = &got[0].evidence;
    assert_eq!(ev.len(), 1);
    assert_eq!(ev[0].kind, EvidenceKind::ValueOverlap);
    // the summary's texts are ratios and statuses only — no key of it is a source value
    for (k, v) in &ev[0].summary {
        match v {
            Value::Int(_) => {}
            Value::Text(t) => assert!(
                t.parse::<f64>().is_ok(),
                "the summary holds a source value under {k}: {t:?}"
            ),
            other => panic!("the summary holds {other:?} under {k}"),
        }
    }
    // the same fixture proposes the same id: a re-measurement cannot evade a rejection
    let again =
        identity_overlap_proposals(&ctx(&snaps, &inputs), &profiled, &mut Vec::new()).unwrap();
    assert_eq!(
        got[0].proposal.id(Some("acme")).unwrap(),
        again[0].proposal.id(Some("acme")).unwrap()
    );
}
