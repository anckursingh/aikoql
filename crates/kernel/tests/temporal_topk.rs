//! P0 · 4 — Temporal validity must be applied BEFORE top-k truncation in
//! `Kernel::find_similar` / `IndexCoordinator::search_valid_at`.
//!
//! With k = 3 and five readable records ranked [expired, future, valid, valid, valid],
//! filtering `valid_at(now)` after truncation returns only 1 result; filtering
//! before truncation fills all 3 slots with eligible records.

use aikoql_kernel::knowledge::kom::{
    EpistemicStatus, KnowledgeObject, Metadata, Origin, SemanticBlock, Value,
};
use aikoql_kernel::storage::store::MemoryEngine;
use aikoql_kernel::transaction::kernel::{
    Fusion, Kernel, KnowledgeContext, ManualClock, RememberRequest, SimilarityQuery, Subject,
};
use aikoql_kernel::*;
use std::sync::Arc;

fn meta(t: &str) -> Metadata {
    Metadata {
        type_name: t.into(),
        tenant: None,
        schema_version: 1,
        tags: vec![],
    }
}

fn note(k: &Kernel, owner: &Subject, body: &str, emb: [f32; 2], valid_from: Option<i64>) -> KOID {
    let mut req = RememberRequest::create(KnowledgeContext::new(owner.clone()), meta("note"));
    req.properties
        .insert("body".into(), Value::Text(body.into()));
    req.semantic = Some(SemanticBlock {
        embedding_model: Some("bge-m3".into()),
        embedding: Some(emb.to_vec()),
        confidence: None,
        source: None,
        summary: None,
    });
    if let Some(vf) = valid_from {
        req.extensions
            .insert(KnowledgeObject::EXT_VALID_FROM.into(), Value::Int(vf));
    }
    k.remember(req).unwrap().koid
}

fn setup() -> (Kernel, Subject, [KOID; 3], KOID, KOID) {
    let clock = Arc::new(ManualClock::new(10_000));
    let k = Kernel::open(Arc::new(MemoryEngine::new()), clock.clone(), 0x709C).unwrap();
    let alice = Subject::new("alice");

    // Rank 1 (expired): exact match on vector and query text, then superseded at t=5_000.
    let expired = note(
        &k,
        &alice,
        "alpha beta gamma delta",
        [1.0, 0.0],
        Some(1_000),
    );
    clock.set(5_000);
    let successor = note(&k, &alice, "unrelated zzz", [0.0, 1.0], None);
    k.admin_transition_epistemic(
        alice.clone(),
        &expired,
        EpistemicStatus::Superseded,
        Origin::System,
        Some(successor),
        None,
        Some("expired before query time".into()),
    )
    .unwrap();

    clock.set(10_000);
    // Rank 2 (future): valid_from in the future relative to query time 10_000.
    let _future = note(&k, &alice, "alpha beta gamma", [0.99, 0.01], Some(50_000));
    // Ranks 3, 4, 5 (valid): all eligible at t=10_000.
    let v1 = note(&k, &alice, "alpha beta one", [0.95, 0.05], Some(1_000));
    let v2 = note(&k, &alice, "alpha beta two", [0.90, 0.10], Some(1_000));
    let v3 = note(&k, &alice, "alpha beta three", [0.85, 0.15], Some(1_000));

    (k, alice, [v1, v2, v3], expired, _future)
}

#[test]
fn find_similar_fills_top_k_with_valid_records_exact_paths() {
    let (k, alice, expected, expired, future) = setup();
    let fusions = [
        ("VectorOnly", Fusion::VectorOnly, Some(vec![1.0, 0.0]), None),
        (
            "TextOnly",
            Fusion::TextOnly,
            None,
            Some("alpha beta gamma delta".into()),
        ),
        (
            "Weighted",
            Fusion::Weighted { wv: 0.5, wt: 0.5 },
            Some(vec![1.0, 0.0]),
            Some("alpha beta gamma delta".into()),
        ),
        (
            "Rrf",
            Fusion::Rrf { k0: 60 },
            Some(vec![1.0, 0.0]),
            Some("alpha beta gamma delta".into()),
        ),
        ("Exact", Fusion::Exact, Some(vec![1.0, 0.0]), None),
    ];

    for (name, fusion, vector, text) in fusions {
        let is_exact = matches!(fusion, Fusion::Exact);
        let res = k
            .find_similar(SimilarityQuery {
                context: KnowledgeContext::new(alice.clone()),
                vector,
                text,
                k: 3,
                fusion,
                filter: None,
                embedding_model: Some("bge-m3".into()),
            })
            .unwrap();
        let got: Vec<KOID> = res.iter().map(|s| s.ko.koid).collect();
        assert_eq!(
            got.len(),
            3,
            "{name}: expected 3 valid hits, got {}: {:?}",
            got.len(),
            got
        );
        assert!(
            !got.contains(&expired) && !got.contains(&future),
            "{name}: ineligible record leaked into top-k: {got:?}"
        );
        if !is_exact {
            for id in &expected {
                assert!(
                    got.contains(id),
                    "{name}: missing valid record {id:?} in {got:?}"
                );
            }
        }
    }
}
