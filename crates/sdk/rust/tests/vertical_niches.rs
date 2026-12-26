//! End-to-end verification tests proving AikoQL's Embedded SDK (`aikoql-v2`)
//! supports all five vertical niches documented in `docs/niche-expansion-strategy.md`:
//! - Niche #6: Compliance, Audit & Regulatory Evidence Vault
//! - Niche #7: Contradiction-Aware Engineering Decision Memory
//! - Niche #8: Legal, Contract & Due-Diligence Redline Graph
//! - Niche #9: AI Codebase Governance (`aikoql-guard`)
//! - Niche #10: Clinical & Lab Research Evidence Tracker

use aikoql_sdk::tools::{FindSimilarParams, RelationshipInput, RememberParams};
use aikoql_sdk::{Embedded, EmbeddedCipher};
use serde_json::json;

fn props(v: serde_json::Value) -> serde_json::Map<String, serde_json::Value> {
    v.as_object().unwrap().clone()
}

fn temp_db(tag: &str) -> (std::path::PathBuf, String) {
    let dir = std::env::temp_dir().join(format!("aikoql-niche-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let db = dir.join("db.redb").to_string_lossy().to_string();
    (dir, db)
}

#[tokio::test]
async fn niche6_compliance_audit_vault() {
    let (dir, db) = temp_db("niche6");
    let key = [0x66u8; 32];
    let emb = Embedded::open_encrypted(&db, key, EmbeddedCipher::Aes256Gcm).unwrap();

    let policy = emb
        .remember(RememberParams {
            type_name: "compliance.policy".into(),
            properties: Some(props(json!({
                "framework": "SOC2",
                "control_id": "CC6.1",
                "status": "draft",
                "summary": "All production storage must be encrypted at rest"
            }))),
            ..Default::default()
        })
        .await
        .unwrap();
    let audit_t1_ms = policy.commit_ts >> 16;

    tokio::time::sleep(std::time::Duration::from_millis(20)).await;

    let evidence = emb
        .remember(RememberParams {
            type_name: "compliance.evidence".into(),
            properties: Some(props(json!({
                "artifact_ref": "s3://audit/2026-q4/kms-report.pdf",
                "summary": "AES-256-GCM encryption verified on all volumes"
            }))),
            relationships: Some(vec![RelationshipInput {
                rel_type: "evidences".into(),
                target: policy.koid.clone(),
            }]),
            ..Default::default()
        })
        .await
        .unwrap();

    emb.remember(RememberParams {
        type_name: "compliance.policy".into(),
        koid: Some(policy.koid.clone()),
        properties: Some(props(json!({
            "framework": "SOC2",
            "control_id": "CC6.1",
            "status": "approved",
            "summary": "All production storage must be encrypted at rest"
        }))),
        ..Default::default()
    })
    .await
    .unwrap();

    // Auditor asks: "What was the control state at audit_t1_ms?"
    let snap = emb
        .get_as_of(&policy.koid, audit_t1_ms)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(snap.properties["status"], "draft");

    // Evidence lineage links cleanly to policy
    let expl = emb.explain(&evidence.koid, None).await.unwrap();
    assert_eq!(expl["evidence"][0]["rel_type"], "evidences");
    assert_eq!(expl["evidence"][0]["target"], policy.koid);

    // GDPR erasure cascades child evidence and purges both
    let res = emb
        .forget_cascade(&policy.koid, "erase", "compliance.evidence", "evidences")
        .await
        .unwrap();
    assert_eq!(res["children_deleted"].as_u64().unwrap(), 1);
    assert!(emb.get(&evidence.koid).await.is_err());

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn niche7_engineering_decision_contradictions() {
    let (dir, db) = temp_db("niche7");
    let emb = Embedded::open(&db).unwrap();

    let adr_old = emb
        .remember(RememberParams {
            type_name: "eng.adr".into(),
            properties: Some(props(json!({
                "title": "ADR-012 Queue backend",
                "queue_backend": "rabbitmq",
                "status": "accepted"
            }))),
            embedding: Some(vec![0.9, 0.1, 0.0, 0.0]),
            ..Default::default()
        })
        .await
        .unwrap();
    let adr_new = emb
        .remember(RememberParams {
            type_name: "eng.adr".into(),
            properties: Some(props(json!({
                "title": "ADR-047 Queue backend update",
                "queue_backend": "nats",
                "status": "accepted"
            }))),
            embedding: Some(vec![0.91, 0.09, 0.0, 0.0]),
            ..Default::default()
        })
        .await
        .unwrap();

    let conflicts = emb
        .list_contradictions("eng.adr", "queue_backend", 0.9, 10, Some(&adr_new.koid))
        .await
        .unwrap();
    assert!(!conflicts.is_empty());
    assert!(conflicts.iter().any(|c| {
        (c.koid_a == adr_old.koid && c.koid_b == adr_new.koid)
            || (c.koid_a == adr_new.koid && c.koid_b == adr_old.koid)
    }));

    // Mark old ADR deprecated and verify full revision lineage
    emb.remember(RememberParams {
        type_name: "eng.adr".into(),
        koid: Some(adr_old.koid.clone()),
        properties: Some(props(json!({
            "title": "ADR-012 Queue backend",
            "queue_backend": "rabbitmq",
            "status": "deprecated"
        }))),
        ..Default::default()
    })
    .await
    .unwrap();

    let trace = emb.trace(&adr_old.koid).await.unwrap();
    assert_eq!(trace["versions"].as_u64().unwrap(), 2);
    assert_eq!(trace["revisions"][0]["op"], "create");
    assert_eq!(trace["revisions"][1]["op"], "update");
    assert_eq!(trace["revisions"][1]["parent_version"], 1);

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn niche8_legal_contract_redline_graph() {
    let (dir, db) = temp_db("niche8");
    let key = [0x88u8; 32];

    let (msa_koid, t_before_amend_ms, amend_koid) = {
        let emb = Embedded::open_encrypted(&db, key, EmbeddedCipher::ChaCha20Poly1305).unwrap();
        let msa = emb
            .remember(RememberParams {
                type_name: "legal.clause".into(),
                properties: Some(props(json!({
                    "deal": "Acme-2026",
                    "clause_id": "liability-cap",
                    "cap_usd": 1_000_000
                }))),
                ..Default::default()
            })
            .await
            .unwrap();
        let t1 = msa.commit_ts >> 16;

        tokio::time::sleep(std::time::Duration::from_millis(20)).await;

        let amend = emb
            .remember(RememberParams {
                type_name: "legal.clause".into(),
                properties: Some(props(json!({
                    "deal": "Acme-2026",
                    "clause_id": "liability-cap-amendment-1",
                    "cap_usd": 2_500_000
                }))),
                relationships: Some(vec![RelationshipInput {
                    rel_type: "amends".into(),
                    target: msa.koid.clone(),
                }]),
                ..Default::default()
            })
            .await
            .unwrap();
        emb.remember(RememberParams {
            type_name: "legal.clause".into(),
            koid: Some(msa.koid.clone()),
            properties: Some(props(json!({
                "deal": "Acme-2026",
                "clause_id": "liability-cap",
                "cap_usd": 2_500_000
            }))),
            ..Default::default()
        })
        .await
        .unwrap();
        (msa.koid, t1, amend.koid)
    };

    // Reopen encrypted store and verify historical cap + amendment edge survived
    let emb = Embedded::open_encrypted(&db, key, EmbeddedCipher::ChaCha20Poly1305).unwrap();
    let at_signing = emb
        .get_as_of(&msa_koid, t_before_amend_ms)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(at_signing.properties["cap_usd"], json!(1_000_000));
    let amend_ko = emb.get(&amend_koid).await.unwrap();
    assert_eq!(amend_ko.relationships[0].rel_type, "amends");
    assert_eq!(amend_ko.relationships[0].target, msa_koid);

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn niche9_ai_codebase_governance_guard() {
    let (dir, db) = temp_db("niche9");
    let emb = Embedded::open(&db).unwrap();

    emb.remember(RememberParams {
        type_name: "guard.invariant".into(),
        properties: Some(props(json!({
            "rule_id": "SEC-001",
            "severity": "blocker",
            "enforcement": "deny",
            "text": "tenant identity must come from verified bearer token not caller header"
        }))),
        embedding: Some(vec![0.8, 0.2, 0.0, 0.0]),
        ..Default::default()
    })
    .await
    .unwrap();
    emb.remember(RememberParams {
        type_name: "guard.invariant".into(),
        properties: Some(props(json!({
            "rule_id": "SEC-002",
            "severity": "blocker",
            "enforcement": "allow",
            "text": "tenant identity must come from verified bearer token not caller header"
        }))),
        embedding: Some(vec![0.81, 0.19, 0.0, 0.0]),
        ..Default::default()
    })
    .await
    .unwrap();

    // Coding agent asks for applicable invariants in one hybrid call (no N+1 get)
    let hits = emb
        .find_similar(FindSimilarParams {
            text: Some("bearer token tenant".into()),
            vector: Some(vec![0.8, 0.2, 0.0, 0.0]),
            type_name: Some("guard.invariant".into()),
            include_properties: Some(true),
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(!hits.is_empty());
    assert_eq!(hits[0].fusion_mode.as_deref(), Some("hybrid"));
    assert!(hits[0].properties.as_ref().unwrap().contains_key("rule_id"));

    // Guard detects conflicting enforcement policies on the same security rule
    let conflicts = emb
        .list_contradictions("guard.invariant", "enforcement", 0.9, 10, None)
        .await
        .unwrap();
    assert!(!conflicts.is_empty());

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn niche10_clinical_research_evidence_tracker() {
    let (dir, db) = temp_db("niche10");
    let emb = Embedded::open(&db).unwrap();

    let h1 = emb
        .remember(RememberParams {
            type_name: "research.claim".into(),
            properties: Some(props(json!({
                "topic": "compound-x",
                "result": "effective",
                "confidence": 0.65,
                "source": "phase1-assay-2025"
            }))),
            embedding: Some(vec![0.0, 1.0, 0.0, 0.0]),
            ..Default::default()
        })
        .await
        .unwrap();
    let h2 = emb
        .remember(RememberParams {
            type_name: "research.claim".into(),
            properties: Some(props(json!({
                "topic": "compound-x",
                "result": "ineffective",
                "confidence": 0.92,
                "source": "phase2-trial-2026"
            }))),
            embedding: Some(vec![0.02, 0.99, 0.0, 0.0]),
            ..Default::default()
        })
        .await
        .unwrap();

    let conflicts = emb
        .list_contradictions("research.claim", "result", 0.9, 10, Some(&h1.koid))
        .await
        .unwrap();
    assert!(!conflicts.is_empty());
    assert!(conflicts
        .iter()
        .any(|c| c.koid_b == h2.koid || c.koid_a == h2.koid));

    // Earlier hypothesis version remains intact for scientific audit
    let v1 = emb.get_version(&h1.koid, 1).await.unwrap();
    assert_eq!(v1.properties["result"], "effective");

    let _ = std::fs::remove_dir_all(&dir);
}
