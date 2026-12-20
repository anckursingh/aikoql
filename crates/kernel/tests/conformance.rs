//! KS-ABI Conformance & Acceptance Suite (MRFC-0011 §11, MRFC-0001 §14).
//!
//! Every backend and every future adapter MUST pass this suite unchanged.
//! Deterministic by construction: ManualClock + fixed IdGen salt => identical
//! journals across runs (Determinism Law, MRFC-0011 §7).

use aikoql_kernel::codec;
use aikoql_kernel::*;
use std::collections::BTreeSet;
use std::sync::Arc;

// ---------------------------------------------------------------------------
// Harness
// ---------------------------------------------------------------------------

fn mk() -> (Kernel, Arc<ManualClock>) {
    let clock = Arc::new(ManualClock::new(10_000));
    let k = Kernel::open(Arc::new(MemoryEngine::new()), clock.clone(), 0xC0FFEE).unwrap();
    (k, clock)
}

fn mk_with_store() -> (Kernel, Arc<MemoryEngine>, Arc<ManualClock>) {
    let clock = Arc::new(ManualClock::new(10_000));
    let store = Arc::new(MemoryEngine::new());
    let k = Kernel::open(store.clone(), clock.clone(), 0xC0FFEE).unwrap();
    (k, store, clock)
}

fn meta(t: &str) -> Metadata {
    Metadata {
        type_name: t.into(),
        tenant: None,
        schema_version: 1,
        tags: vec![],
    }
}

fn alice() -> Subject {
    Subject::new("alice")
}

/// A fresh kernel journals the P5-M7 catalog version row at open — one
/// system event (kind Created, actor aikoql:system) precedes every user
/// event. Journal-length and position pins below count it as entry #1.
const CATALOG_PREAMBLE: usize = 1;

fn ke_store_key(seq: u64) -> Vec<u8> {
    let mut v = b"ke/".to_vec();
    v.extend_from_slice(&seq.to_be_bytes());
    v
}

fn obj_store_key(koid: &KOID, ts: u64) -> Vec<u8> {
    let mut v = b"ko/".to_vec();
    v.extend_from_slice(koid.as_bytes());
    v.extend_from_slice(&ts.to_be_bytes());
    v
}

/// Drive a fresh KO to `target` along the legal chain.
fn drive_to(k: &Kernel, s: &Subject, koid: &KOID, target: LifecycleState) {
    use LifecycleState::*;
    let path: &[LifecycleState] = match target {
        Draft => &[],
        Active => &[Active],
        Verified => &[Active, Verified],
        Archived => &[Active, Verified, Archived],
        Deleted => &[Active, Verified, Archived, Deleted],
        // MRFC-0070 states: not reachable from Draft via legacy path.
        // KOs in these states are created directly at that state.
        Discovered | Extracted | Proposed | Validated | Accepted | Updated | Superseded => &[],
    };
    for t in path {
        k.evolve(s, koid, *t, Origin::System, None, None).unwrap();
    }
}

fn create_fact(k: &Kernel, s: &Subject, t: &str) -> KOID {
    k.remember(RememberRequest::create(s.clone(), meta(t)))
        .unwrap()
        .koid
}

// ---------------------------------------------------------------------------
// remember / OCC / idempotency
// ---------------------------------------------------------------------------

#[test]
fn t01_create_persists_all_blocks_and_emits_created() {
    let (k, _c) = mk();
    let mut req = RememberRequest::create(alice(), meta("fact"));
    req.properties
        .insert("revenue".into(), Value::Int(1_000_000));
    req.semantic = Some(SemanticBlock {
        embedding_model: Some("bge-m3".into()),
        embedding: Some(vec![0.1, 0.2]),
        confidence: Some(0.99),
        source: Some("sec-filing".into()),
        summary: None,
    });
    req.extensions
        .insert("x-future".into(), Value::Text("preserved".into()));
    let r = k.remember(req).unwrap();
    assert_eq!(r.version, 1);

    let ko = k.get(alice(), &r.koid).unwrap();
    assert_eq!(ko.version, 1);
    assert_eq!(ko.properties.get("revenue"), Some(&Value::Int(1_000_000)));
    assert_eq!(
        ko.semantic.as_ref().unwrap().source.as_deref(),
        Some("sec-filing")
    );
    assert_eq!(
        ko.extensions.get("x-future"),
        Some(&Value::Text("preserved".into())),
        "unknown extension fields must survive (MRFC-0001 req 9)"
    );
    assert_eq!(ko.lifecycle.state, LifecycleState::Draft);
    assert_eq!(ko.security.owner, "alice");
    assert_eq!(ko.event_refs.len(), 1);

    let journal = k.journal().unwrap();
    assert_eq!(journal.len(), 1 + CATALOG_PREAMBLE);
    assert_eq!(journal[CATALOG_PREAMBLE].kind, EventKind::Created);
    assert_eq!(journal[CATALOG_PREAMBLE].actor, "alice");
}

#[test]
fn t02_update_with_correct_occ_version_commits() {
    let (k, _c) = mk();
    let id = create_fact(&k, &alice(), "fact");
    let mut req = RememberRequest::update(alice(), id, meta("fact"));
    req.expected_version = Some(1);
    let r = k.remember(req).unwrap();
    assert_eq!(r.version, 2);
}

#[test]
fn t03_stale_occ_version_conflicts_deterministically() {
    let (k, _c) = mk();
    let id = create_fact(&k, &alice(), "fact");
    k.remember(RememberRequest::update(alice(), id, meta("fact")))
        .unwrap(); // -> v2
    let mut req = RememberRequest::update(alice(), id, meta("fact"));
    req.expected_version = Some(1);
    let err = k.remember(req).unwrap_err();
    assert!(matches!(
        err,
        KError::VersionConflict {
            expected: 1,
            found: 2,
            ..
        }
    ));
}

#[test]
fn t04_create_over_existing_koid_conflicts() {
    let (k, _c) = mk();
    let id = create_fact(&k, &alice(), "fact");
    let mut req = RememberRequest::create(alice(), meta("fact"));
    req.koid = Some(id);
    assert!(matches!(
        k.remember(req).unwrap_err(),
        KError::VersionConflict {
            expected: 0,
            found: 1,
            ..
        }
    ));
}

#[test]
fn t05_update_missing_koid_is_not_found() {
    let (k, _c) = mk();
    let ghost = k.new_koid();
    let req = RememberRequest::update(alice(), ghost, meta("fact"));
    assert!(matches!(k.remember(req).unwrap_err(), KError::NotFound(_)));
}

#[test]
fn t06_idempotent_retry_commits_exactly_once() {
    let (k, _c) = mk();
    let mut req = RememberRequest::create(alice(), meta("fact"));
    req.idempotency_key = Some("req-123".into());
    let r1 = k.remember(req.clone()).unwrap();
    let r2 = k.remember(req).unwrap(); // retry, e.g. after client timeout
    assert_eq!(r1, r2);
    assert_eq!(k.journal().unwrap().len(), 1 + CATALOG_PREAMBLE);
}

#[test]
fn t06f_resolve_idempotency_then_update_replaces_content() {
    let (k, _c) = mk();
    let mut req = RememberRequest::create(alice(), meta("fact"));
    req.idempotency_key = Some("req-456".into());
    let r1 = k.remember(req.clone()).unwrap();

    // Replay alone keeps stale content — the re-ingest trap.
    let mut stale = req;
    stale
        .properties
        .insert("body".into(), Value::Text("new".into()));
    let r2 = k.remember(stale).unwrap();
    assert_eq!(r2.version, r1.version);
    assert!(
        !k.get(alice(), &r1.koid)
            .unwrap()
            .properties
            .contains_key("body"),
        "replay must not overwrite content"
    );

    // Resolve-then-update (what ingest-dir does) writes the new content.
    let (koid, _, _) = k
        .resolve_idempotency("req-456")
        .unwrap()
        .expect("idem resolved");
    let mut upd = RememberRequest::update(alice(), koid, meta("fact"));
    upd.properties
        .insert("body".into(), Value::Text("new".into()));
    let r3 = k.remember(upd).unwrap();
    assert_eq!(r3.version, r1.version + 1);
    let ko = k.get(alice(), &koid).unwrap();
    assert_eq!(ko.properties.get("body"), Some(&Value::Text("new".into())));
}

#[test]
fn t06g_idempotency_key_is_tenant_scoped() {
    let (k, _c) = mk();
    let mut r_a = RememberRequest::create(alice(), meta_tenant("device", "tenant-a"));
    r_a.idempotency_key = Some("twin".into());
    let a = k.remember(r_a.clone()).unwrap();

    // Same key under a different tenant is an independent write, not a
    // replay of tenant-a's commit (POC P3-009 probe P6).
    let mut r_b = RememberRequest::create(alice(), meta_tenant("device", "tenant-b"));
    r_b.idempotency_key = Some("twin".into());
    let b = k.remember(r_b).unwrap();
    assert_ne!(a.koid, b.koid, "idempotency must not replay across tenants");
    assert_eq!(b.version, 1, "tenant-b's write must persist, not vanish");

    // Same-tenant retry stays exact-once.
    assert_eq!(k.remember(r_a).unwrap(), a);
}

// ---------------------------------------------------------------------------
// referential integrity (MRFC-0001 §7)
// ---------------------------------------------------------------------------

#[test]
fn t06b_strict_referential_policy_rejects_dangling_ref() {
    let (k, _c) = mk();
    let mut req = RememberRequest::create(alice(), meta("fact"));
    req.referential_policy = ReferentialPolicy::Strict;
    req.relationships.push(RelationshipRef {
        rel_type: "cites".into(),
        target: k.new_koid(),
        direction: Direction::Outbound,
    });
    assert!(matches!(
        k.remember(req).unwrap_err(),
        KError::InvalidObject(_)
    ));
}

#[test]
fn t06c_strict_referential_policy_accepts_existing_target() {
    let (k, _c) = mk();
    let target = create_fact(&k, &alice(), "source");
    let mut req = RememberRequest::create(alice(), meta("fact"));
    req.referential_policy = ReferentialPolicy::Strict;
    req.relationships.push(RelationshipRef {
        rel_type: "cites".into(),
        target,
        direction: Direction::Outbound,
    });
    let r = k.remember(req).unwrap();
    assert_eq!(r.version, 1);
    let ko = k.get(alice(), &r.koid).unwrap();
    assert_eq!(ko.relationships.len(), 1);
}

#[test]
fn t06d_permissive_policy_allows_dangling_ref() {
    let (k, _c) = mk();
    let mut req = RememberRequest::create(alice(), meta("fact"));
    req.referential_policy = ReferentialPolicy::Permissive;
    req.relationships.push(RelationshipRef {
        rel_type: "cites".into(),
        target: k.new_koid(),
        direction: Direction::Outbound,
    });
    let r = k.remember(req).unwrap();
    assert_eq!(r.version, 1);
}

// ---------------------------------------------------------------------------
// schema registry (MRFC-0001 §10 automatic schema validation)
// ---------------------------------------------------------------------------

#[test]
fn t06e_registered_schema_rejects_missing_required_property() {
    let (k, _c) = mk();
    k.register_schema(Schema::new("fact", 1).require("title"))
        .unwrap();
    let req = RememberRequest::create(alice(), meta("fact"));
    assert!(matches!(
        k.remember(req).unwrap_err(),
        KError::InvalidSchema(_)
    ));
}

#[test]
fn t06f_registered_schema_rejects_version_mismatch() {
    let (k, _c) = mk();
    k.register_schema(Schema::new("fact", 2)).unwrap();
    let req = RememberRequest::create(alice(), meta("fact"));
    assert!(matches!(
        k.remember(req).unwrap_err(),
        KError::InvalidSchema(_)
    ));
}

#[test]
fn t06g_registered_schema_accepts_conforming_object() {
    let (k, _c) = mk();
    k.register_schema(Schema::new("fact", 1).require("title"))
        .unwrap();
    let mut req = RememberRequest::create(alice(), meta("fact"));
    req.properties
        .insert("title".into(), Value::Text("ok".into()));
    let r = k.remember(req).unwrap();
    assert_eq!(r.version, 1);
}

#[test]
fn t06h_unregistered_type_is_not_validated() {
    let (k, _c) = mk();
    k.register_schema(Schema::new("claim", 1).require("title"))
        .unwrap();
    // "fact" is not registered, so remember succeeds without required props.
    let req = RememberRequest::create(alice(), meta("fact"));
    let r = k.remember(req).unwrap();
    assert_eq!(r.version, 1);
}

#[test]
fn t06i_registered_closed_schema_rejects_unknown_core_field() {
    let (k, _c) = mk();
    k.register_schema(Schema::new("fact", 1).require("title").allow("title"))
        .unwrap();
    let mut req = RememberRequest::create(alice(), meta("fact"));
    req.properties
        .insert("title".into(), Value::Text("ok".into()));
    req.properties
        .insert("extra".into(), Value::Text("surprise".into()));
    assert!(matches!(
        k.remember(req).unwrap_err(),
        KError::InvalidSchema(_)
    ));

    // same KO without the extra field succeeds
    let mut req2 = RememberRequest::create(alice(), meta("fact"));
    req2.properties
        .insert("title".into(), Value::Text("ok".into()));
    assert_eq!(k.remember(req2).unwrap().version, 1);
}

// ---------------------------------------------------------------------------
// multi-object transactions (MRFC-0011 §6 atomic batch commit)
// ---------------------------------------------------------------------------

#[test]
fn t06j_transact_creates_multiple_objects_atomically() {
    let (k, _c) = mk();
    let r1 = RememberRequest::create(alice(), meta("fact"));
    let r2 = RememberRequest::create(alice(), meta("note"));
    let res = k
        .transact(vec![
            TransactionOp::new(alice(), r1),
            TransactionOp::new(alice(), r2),
        ])
        .unwrap();
    assert_eq!(res.len(), 2);
    assert_eq!(res[0].version, 1);
    assert_eq!(res[1].version, 1);
    assert_eq!(k.journal().unwrap().len(), 2 + CATALOG_PREAMBLE);
    // both heads are readable
    assert!(k.get(alice(), &res[0].koid).is_ok());
    assert!(k.get(alice(), &res[1].koid).is_ok());
}

#[test]
fn t06k_transact_is_all_or_nothing() {
    let (k, _c) = mk();
    let id = create_fact(&k, &alice(), "fact");
    // first op will conflict (stale version); second op is valid.
    let mut stale = RememberRequest::update(alice(), id, meta("fact"));
    stale.expected_version = Some(0);
    let ok = RememberRequest::create(alice(), meta("note"));
    assert!(matches!(
        k.transact(vec![
            TransactionOp::new(alice(), stale),
            TransactionOp::new(alice(), ok)
        ])
        .unwrap_err(),
        KError::VersionConflict { .. }
    ));
    // journal remains untouched
    assert_eq!(k.journal().unwrap().len(), 1 + CATALOG_PREAMBLE);
}

#[test]
fn t06l_transact_strict_referential_allows_intra_batch_targets() {
    let (k, _c) = mk();
    let parent_koid = KOID([0xab; KOID_LEN]);
    let mut parent = RememberRequest::create(alice(), meta("fact"));
    parent.koid = Some(parent_koid);
    parent.expected_version = Some(0);
    parent.referential_policy = ReferentialPolicy::Strict;

    let mut child = RememberRequest::create(alice(), meta("fact"));
    child.referential_policy = ReferentialPolicy::Strict;
    child.relationships.push(RelationshipRef {
        rel_type: "child-of".into(),
        target: parent_koid,
        direction: Direction::Outbound,
    });
    let res = k
        .transact(vec![
            TransactionOp::new(alice(), parent),
            TransactionOp::new(alice(), child),
        ])
        .unwrap();
    assert_eq!(res.len(), 2);
    // child exists and its relationship target exists
    assert!(k.get(alice(), &res[1].koid).is_ok());
}

// ---------------------------------------------------------------------------
// evolve / lifecycle (MRFC-0001 §6 full matrix)
// ---------------------------------------------------------------------------

#[test]
fn t07_lifecycle_matrix_all_25_pairs() {
    let (k, _c) = mk();
    use LifecycleState::*;
    let states = [Draft, Active, Verified, Archived, Deleted];
    for from in states {
        for to in states {
            let id = create_fact(&k, &alice(), "fact");
            drive_to(&k, &alice(), &id, from);
            let res = k.evolve(alice(), &id, to, Origin::System, None, None);
            if from.can_transition(to) {
                assert!(res.is_ok(), "{} -> {} must succeed", from, to);
            } else {
                assert!(
                    matches!(res.unwrap_err(), KError::InvalidState { .. }),
                    "{} -> {} must be INVALID_STATE",
                    from,
                    to
                );
            }
        }
    }
}

#[test]
fn t08_evolve_emits_lifecycle_changed_with_actor_and_note() {
    let (k, _c) = mk();
    let id = create_fact(&k, &alice(), "fact");
    let e = k
        .evolve(
            alice(),
            &id,
            LifecycleState::Active,
            Origin::Human,
            None,
            Some("promote".into()),
        )
        .unwrap();
    assert_eq!(e.version, 2);
    let journal = k.journal().unwrap();
    let ke = &journal[1 + CATALOG_PREAMBLE];
    assert_eq!(ke.kind, EventKind::LifecycleChanged);
    assert_eq!(ke.actor, "alice");
    assert_eq!(ke.note.as_deref(), Some("promote"));
}

// ---------------------------------------------------------------------------
// forget: tombstone & legal erasure
// ---------------------------------------------------------------------------

#[test]
fn t09_forget_tombstone_marks_deleted_but_retains_lineage() {
    let (k, _c) = mk();
    let id = create_fact(&k, &alice(), "fact");
    let f = k
        .forget(
            alice(),
            &id,
            ForgetMode::Tombstone,
            None,
            Some("gdpr-req-1".into()),
        )
        .unwrap();
    assert_eq!(f.version, 2);
    let ko = k.get(alice(), &id).unwrap();
    assert_eq!(ko.lifecycle.state, LifecycleState::Deleted);
    // lineage retained: both versions still traceable
    let lineage = k.trace(alice(), &id).unwrap();
    assert_eq!(lineage.versions.len(), 2);
    assert_eq!(lineage.events.len(), 2);
    // RET-CHAT-002/003: retained audit metadata follows policy — the
    // Forgotten event names the actor, the reason note, and when.
    let forgotten = &lineage.events[1];
    assert_eq!(forgotten.kind, EventKind::Forgotten);
    assert_eq!(forgotten.actor, "alice");
    assert_eq!(forgotten.note.as_deref(), Some("gdpr-req-1"));
    assert!(forgotten.commit_ts >= lineage.events[0].commit_ts);
}

#[test]
fn t10_forget_erase_removes_versions_but_keeps_proof_possible() {
    let (k, _c) = mk();
    let victim = create_fact(&k, &alice(), "secret");
    let witness = create_fact(&k, &alice(), "fact");
    k.forget(alice(), &victim, ForgetMode::Erase, None, None)
        .unwrap();

    assert!(matches!(k.get(alice(), &victim), Err(KError::NotFound(_))));
    // journal retained (3 events: 2 creates + 1 forgotten)
    assert_eq!(k.journal().unwrap().len(), 3 + CATALOG_PREAMBLE);
    // audit chain over the whole journal still verifies, via tombstone stub
    let proof = k.prove(alice(), &witness).unwrap();
    assert!(
        proof.chain_valid,
        "chain must remain valid after legal erasure"
    );
}

fn erase(k: &Kernel, koid: &KOID) {
    k.forget(alice(), koid, ForgetMode::Erase, None, None)
        .unwrap();
}

#[test]
fn t10f_an_update_that_keeps_an_edge_to_an_erased_record_does_not_write_it_back_to_the_index() {
    // A's stored relationships still name B after B is erased; rewriting A must not restore the index row
    let (k, _c) = mk();
    let b = create_fact(&k, &alice(), "b");
    let edge = || RelationshipRef {
        rel_type: "cites".into(),
        target: b,
        direction: Direction::Outbound,
    };
    let mut ra = RememberRequest::create(alice(), meta("a"));
    ra.relationships.push(edge());
    let a = k.remember(ra).unwrap().koid;
    erase(&k, &b);
    let mut upd = RememberRequest::update(alice(), a, meta("a"));
    upd.relationships.push(edge());
    k.remember(upd).unwrap();
    assert!(
        k.inbound_edges(&b, None).unwrap().is_empty(),
        "the edge to the erased record came back"
    );
    assert!(k
        .outbound_edges(&a, None)
        .unwrap()
        .iter()
        .all(|(_, d)| *d != b));
}

#[test]
fn t10g_an_edge_to_a_record_created_again_at_an_erased_koid_is_indexed() {
    // fixed koids (a document saved again, identity_koid) come back after an erase: their edges must index
    let (k, _c) = mk();
    let b = create_fact(&k, &alice(), "b");
    erase(&k, &b);
    let mut again = RememberRequest::create(alice(), meta("b"));
    again.koid = Some(b);
    again.expected_version = Some(0);
    k.remember(again).unwrap();
    let mut ra = RememberRequest::create(alice(), meta("a"));
    ra.relationships.push(RelationshipRef {
        rel_type: "cites".into(),
        target: b,
        direction: Direction::Outbound,
    });
    let a = k.remember(ra).unwrap().koid;
    assert!(
        k.inbound_edges(&b, None)
            .unwrap()
            .iter()
            .any(|(_, s)| *s == a),
        "the edge to the record created again was not indexed"
    );
}

#[test]
fn t10h_a_transaction_that_keeps_an_edge_to_an_erased_record_does_not_index_it() {
    let (k, _c) = mk();
    let b = create_fact(&k, &alice(), "b");
    let edge = || RelationshipRef {
        rel_type: "cites".into(),
        target: b,
        direction: Direction::Outbound,
    };
    let mut ra = RememberRequest::create(alice(), meta("a"));
    ra.relationships.push(edge());
    let a = k.remember(ra).unwrap().koid;
    erase(&k, &b);
    let mut upd = RememberRequest::update(alice(), a, meta("a"));
    upd.relationships.push(edge());
    k.transact(vec![TransactionOp::new(alice(), upd)]).unwrap();
    assert!(
        k.inbound_edges(&b, None).unwrap().is_empty(),
        "the transaction wrote the edge to the erased record back"
    );
}

#[test]
fn t10i_a_record_created_again_at_an_erased_koid_and_linked_in_the_same_transaction_is_indexed() {
    let (k, _c) = mk();
    let b = create_fact(&k, &alice(), "b");
    erase(&k, &b);
    let mut again = RememberRequest::create(alice(), meta("b"));
    again.koid = Some(b);
    again.expected_version = Some(0);
    let mut ra = RememberRequest::create(alice(), meta("a"));
    ra.relationships.push(RelationshipRef {
        rel_type: "cites".into(),
        target: b,
        direction: Direction::Outbound,
    });
    let res = k
        .transact(vec![
            TransactionOp::new(alice(), again),
            TransactionOp::new(alice(), ra),
        ])
        .unwrap();
    assert!(
        k.inbound_edges(&b, None)
            .unwrap()
            .iter()
            .any(|(_, s)| *s == res[1].koid),
        "the edge to the record created again in the same transaction was not indexed"
    );
}

#[test]
fn t10j_rebuilding_the_derived_indexes_does_not_restore_an_edge_to_an_erased_record() {
    let (k, _c) = mk();
    let b = create_fact(&k, &alice(), "b");
    let mut ra = RememberRequest::create(alice(), meta("a"));
    ra.relationships.push(RelationshipRef {
        rel_type: "cites".into(),
        target: b,
        direction: Direction::Outbound,
    });
    k.remember(ra).unwrap();
    erase(&k, &b);
    k.rebuild_derived_indexes().unwrap();
    assert!(
        k.inbound_edges(&b, None).unwrap().is_empty(),
        "the rebuild restored the edge to the erased record"
    );
}

#[test]
fn t10k_an_erase_records_its_seq_so_a_purge_knows_it_is_due() {
    let (k, store, clock) = mk_with_store();
    assert_eq!(k.last_erase_seq().unwrap(), 0, "nothing erased yet");
    let a = create_fact(&k, &alice(), "a");
    let b = create_fact(&k, &alice(), "b");
    erase(&k, &a);
    let first = k.last_erase_seq().unwrap();
    assert!(first > 0);
    k.forget(alice(), &b, ForgetMode::Tombstone, None, None)
        .unwrap();
    assert_eq!(
        k.last_erase_seq().unwrap(),
        first,
        "a soft delete is not an erase"
    );
    erase(&k, &b);
    let second = k.last_erase_seq().unwrap();
    assert!(second > first, "a later erase moves it forward");
    drop(k);
    let k = Kernel::open(store, clock, 0xC0FFEE).unwrap();
    assert_eq!(k.last_erase_seq().unwrap(), second);
    let mut erased = k.erasures().unwrap();
    erased.sort_by_key(|e| e.1);
    assert_eq!(
        erased,
        vec![(a, first), (b, second)],
        "the ledger source lists each erase once, with its seq"
    );
}

#[test]
fn t10l_an_erase_removes_the_notes_of_the_records_earlier_writes_and_the_chain_still_proves() {
    // AK-7: the chain binds a note's hash; its text lives apart and goes with the erase
    let (k, _c) = mk();
    let mut req = RememberRequest::create(alice(), meta("note"));
    req.note = Some("CANARY-created".into());
    let victim = k.remember(req).unwrap().koid;
    let mut upd = RememberRequest::update(alice(), victim, meta("note"));
    upd.note = Some("CANARY-updated".into());
    k.remember(upd).unwrap();
    let witness = create_fact(&k, &alice(), "note");
    let notes = |k: &Kernel| {
        k.journal()
            .unwrap()
            .into_iter()
            .filter_map(|e| e.note)
            .collect::<Vec<_>>()
    };
    assert!(
        notes(&k).iter().any(|n| n == "CANARY-updated"),
        "a note reads back before the erase"
    );
    erase(&k, &victim);
    let after = notes(&k);
    assert!(
        !after.iter().any(|n| n.contains("CANARY")),
        "a note of the erased record's earlier writes remains: {after:?}"
    );
    assert_eq!(
        after.iter().filter(|n| *n == "[erased]").count(),
        2,
        "{after:?}"
    );
    assert!(
        k.prove(alice(), &witness).unwrap().chain_valid,
        "the chain no longer proves"
    );
}

#[test]
fn t10m_erase_many_erases_each_record_like_forget_with_one_idempotency_scan() {
    // the scheduler's compaction erases many deleted records at once: one scan of the idempotency rows, not one each
    let (k, _c) = mk();
    let mut koids = Vec::new();
    for i in 0..3 {
        let mut r = RememberRequest::create(alice(), meta("note"));
        r.idempotency_key = Some(format!("many-{i}"));
        koids.push(k.remember(r).unwrap().koid);
    }
    let keep = create_fact(&k, &alice(), "note");
    let out = k.erase_many(alice(), &koids);
    assert!(out.iter().all(|(_, r)| r.is_ok()), "{out:?}");
    for (i, x) in koids.iter().enumerate() {
        assert!(k.get(alice(), x).is_err());
        assert!(k
            .resolve_idempotency_scoped(None, &format!("many-{i}"))
            .unwrap()
            .is_none());
    }
    assert!(k.get(alice(), &keep).is_ok());
    assert_eq!(k.erasures().unwrap().len(), 3);
}

#[test]
fn t10e_a_program_name_can_be_deployed_again_after_its_record_is_erased() {
    // natural idempotency keys (deploy-program-{name}, ingest-file:{path}) must not be blocked for good by an erase
    let (k, _c) = mk();
    let first = k
        .deploy_program("p", "RETURN 1", "aikoql", &alice())
        .unwrap()
        .koid;
    erase(&k, &first);
    let again = k
        .deploy_program("p", "RETURN 2", "aikoql", &alice())
        .unwrap()
        .koid;
    assert_ne!(again, first);
    assert!(
        k.get(alice(), &again).is_ok(),
        "the redeployed program must be readable"
    );
}

#[test]
fn t10c_a_replayed_idempotency_key_after_an_erase_never_returns_the_erased_record() {
    // AK-7 step 1: the key stops resolving to the erased koid, also after a restart; a replay is a new write
    let (k, store, clock) = mk_with_store();
    let mut req = RememberRequest::create(alice(), meta("secret"));
    req.idempotency_key = Some("idem-erased-1".into());
    let victim = k.remember(req.clone()).unwrap().koid;
    erase(&k, &victim);
    assert!(k
        .resolve_idempotency_scoped(None, "idem-erased-1")
        .unwrap()
        .is_none());
    drop(k);
    let k2 = Kernel::open(store, clock, 0xC0FFEE).unwrap();
    assert!(k2
        .resolve_idempotency_scoped(None, "idem-erased-1")
        .unwrap()
        .is_none());
    assert_ne!(
        k2.remember(req).unwrap().koid,
        victim,
        "the replay returned the erased koid"
    );
}

#[test]
fn t10d_a_replayed_supersede_whose_successor_was_erased_never_returns_it() {
    let (k, _c) = mk();
    let old = create_fact(&k, &alice(), "fact");
    let sup = || {
        let mut r = SupersedeRequest::new(alice(), old, "fact");
        r.idempotency_key = Some("idem-sup-1".into());
        r.evidence = vec![Evidence::new("doc/sup.md", EvidenceMethod::DocExtraction)];
        r
    };
    let new = k.supersede(sup()).unwrap().new.expect("a successor");
    erase(&k, &new);
    let replay = k.supersede(sup());
    assert!(
        !matches!(replay, Ok(SupersedeResult { new: Some(n), .. }) if n == new),
        "the replay returned the erased successor: {replay:?}"
    );
}

#[test]
fn t10b_forget_erase_leaves_no_edge_idempotency_row_or_caller_note() {
    // AK-7: an erase removes the rows that name the koid (edges both ways, the idempotency row) and keeps no caller text in the audit event
    let (k, _c) = mk();
    let other = create_fact(&k, &alice(), "other");
    let mut req = RememberRequest::create(alice(), meta("secret"));
    req.idempotency_key = Some("idem-secret-1".into());
    req.relationships.push(RelationshipRef {
        rel_type: "mentions".into(),
        target: other,
        direction: Direction::Outbound,
    });
    let victim = k.remember(req).unwrap().koid;
    let mut back = RememberRequest::create(alice(), meta("pointer"));
    back.relationships.push(RelationshipRef {
        rel_type: "cites".into(),
        target: victim,
        direction: Direction::Outbound,
    });
    k.remember(back).unwrap();
    assert!(!k.outbound_edges(&victim, None).unwrap().is_empty());
    assert!(!k.inbound_edges(&victim, None).unwrap().is_empty());
    assert!(k
        .resolve_idempotency_scoped(None, "idem-secret-1")
        .unwrap()
        .is_some());

    k.forget(
        alice(),
        &victim,
        ForgetMode::Erase,
        None,
        Some("CANARY-note-text".into()),
    )
    .unwrap();

    assert!(
        k.outbound_edges(&victim, None).unwrap().is_empty(),
        "outbound edge rows of the erased koid remain"
    );
    assert!(
        k.inbound_edges(&victim, None).unwrap().is_empty(),
        "inbound edge rows of the erased koid remain"
    );
    assert!(
        k.resolve_idempotency_scoped(None, "idem-secret-1")
            .unwrap()
            .is_none(),
        "the idempotency key still resolves to the erased koid"
    );
    let events = k.journal().unwrap();
    assert!(
        events
            .iter()
            .all(|e| e.note.as_deref() != Some("CANARY-note-text")),
        "the caller's note was kept in the audit event"
    );
}

// ---------------------------------------------------------------------------
// MVP-QA-001 MVP-KO-003: delete a KO; no dangling relationship is exposed
// ---------------------------------------------------------------------------

#[test]
fn mvp_ko_003_deleted_endpoint_is_not_exposed_by_traversal() {
    let (k, _c) = mk();
    let b = create_fact(&k, &alice(), "dst_doc");
    let mut req = RememberRequest::create(alice(), meta("src_doc"));
    req.relationships.push(RelationshipRef {
        rel_type: "cites".into(),
        target: b,
        direction: Direction::Outbound,
    });
    let _a = k.remember(req).unwrap().koid;

    let plan = aikoql_compiler::parser::compile_with_subject(
        "MATCH src_doc TRAVERSE cites RETURN *",
        "alice",
    )
    .unwrap();

    // Sanity: the relationship resolves while B is live.
    let live = aikoql_runtime::Interpreter::execute(&k, &plan).unwrap();
    match live {
        aikoql_runtime::RowSet::Traversal(hits) => {
            assert!(hits.iter().any(|(koid, _rt, _d)| *koid == b));
        }
        other => panic!("expected traversal rowset, got {other:?}"),
    }

    // Delete B (tombstone).
    k.forget(
        alice(),
        &b,
        ForgetMode::Tombstone,
        None,
        Some("gdpr".into()),
    )
    .unwrap();
    assert_eq!(
        k.get(alice(), &b).unwrap().lifecycle.state,
        LifecycleState::Deleted
    );

    // MVP-KO-003: the deleted KO is not exposed as a dangling relationship
    // endpoint through traversal.
    let after = aikoql_runtime::Interpreter::execute(&k, &plan).unwrap();
    match after {
        aikoql_runtime::RowSet::Traversal(hits) => {
            assert!(
                !hits.iter().any(|(koid, _rt, _d)| *koid == b),
                "tombstoned endpoint must not appear in traversal results"
            );
        }
        other => panic!("expected traversal rowset, got {other:?}"),
    }
}

// ---------------------------------------------------------------------------
// verify / ACL (kernel-boundary enforcement, MRFC-0001 §12)
// ---------------------------------------------------------------------------

#[test]
fn t11_default_deny_for_non_owner() {
    let (k, _c) = mk();
    let id = create_fact(&k, &alice(), "fact");
    let bob = Subject::new("bob");
    assert!(matches!(k.get(&bob, &id), Err(KError::AccessDenied { .. })));
    assert!(matches!(
        k.remember(RememberRequest::update(bob.clone(), id, meta("fact")))
            .unwrap_err(),
        KError::AccessDenied { .. }
    ));
    assert!(matches!(
        k.evolve(
            &bob,
            &id,
            LifecycleState::Active,
            Origin::System,
            None,
            None
        )
        .unwrap_err(),
        KError::AccessDenied { .. }
    ));
    assert!(matches!(
        k.forget(&bob, &id, ForgetMode::Tombstone, None, None)
            .unwrap_err(),
        KError::AccessDenied { .. }
    ));
}

#[test]
fn t12_acl_allow_deny_precedence_and_admin_role() {
    let (k, _c) = mk();
    let sec = SecurityDescriptor {
        owner: "alice".into(),
        acl: vec![
            AclEntry {
                principal: "bob".into(),
                action: Action::Read,
                effect: Effect::Allow,
            },
            AclEntry {
                principal: "bob".into(),
                action: Action::Write,
                effect: Effect::Deny,
            },
            AclEntry {
                principal: "editors".into(),
                action: Action::Write,
                effect: Effect::Allow,
            },
        ],
        classification: None,
    };
    let mut req = RememberRequest::create(alice(), meta("fact"));
    req.security = Some(sec);
    let id = k.remember(req).unwrap().koid;

    let bob = Subject::new("bob");
    assert!(k.get(&bob, &id).is_ok(), "explicit Allow read");
    assert!(
        matches!(
            k.remember(RememberRequest::update(bob, id, meta("fact")))
                .unwrap_err(),
            KError::AccessDenied { .. }
        ),
        "explicit Deny beats nothing"
    );

    let ed = Subject::with_roles("carol", &["editors"]);
    assert!(
        k.remember(RememberRequest::update(ed, id, meta("fact")))
            .is_ok(),
        "role grant works"
    );

    let root = Subject::with_roles("root", &["admin"]);
    assert!(k.get(&root, &id).is_ok(), "admin role bypasses");
    assert!(k.verify(&root, &id, Action::Delete).is_ok());
}

#[test]
fn history_refuses_versions_after_current_head_revokes_reader() {
    let (k, _c) = mk();
    let readable = SecurityDescriptor {
        owner: "alice".into(),
        acl: vec![AclEntry {
            principal: "bob".into(),
            action: Action::Read,
            effect: Effect::Allow,
        }],
        classification: None,
    };
    let mut create = RememberRequest::create(alice(), meta("fact"));
    create.security = Some(readable);
    let id = k.remember(create).unwrap().koid;
    let bob = Subject::new("bob");
    assert_eq!(k.history(&bob, &id).unwrap().len(), 1);
    assert_eq!(k.authorized_head_type_name(&bob, &id).unwrap(), "fact");

    let mut revoke = RememberRequest::update(alice(), id, meta("fact"));
    revoke.security = Some(SecurityDescriptor {
        owner: "alice".into(),
        acl: vec![],
        classification: None,
    });
    k.remember(revoke).unwrap();
    assert!(matches!(
        k.history(&bob, &id),
        Err(KError::AccessDenied { .. })
    ));
    assert!(matches!(
        k.authorized_head_type_name(&bob, &id),
        Err(KError::AccessDenied { .. })
    ));
}

/// AG-11: "*" in an ACL entry names every principal — inside tenant
/// confinement, which runs first: a shared object never reaches another
/// tenant, and "*" never grants a write the entry does not name.
#[test]
fn t12b_acl_wildcard_is_everyone_in_the_tenant() {
    let (k, _c) = mk();
    let in_acme = |name: &str| Subject::scoped(name.into(), vec![], Some("acme".into()));
    let wildcard = |effect| SecurityDescriptor {
        owner: "alice".into(),
        acl: vec![AclEntry {
            principal: "*".into(),
            action: Action::Read,
            effect,
        }],
        classification: None,
    };
    let mut m = meta("fact");
    m.tenant = Some("acme".into());
    let mut req = RememberRequest::create(in_acme("alice"), m.clone());
    req.security = Some(wildcard(Effect::Allow));
    let shared = k.remember(req).unwrap().koid;
    assert!(
        k.get(in_acme("bob"), &shared).is_ok(),
        "anyone in the tenant reads"
    );
    let globex = Subject::scoped("carol".into(), vec![], Some("globex".into()));
    assert!(
        k.get(globex.clone(), &shared).is_err(),
        "never another tenant"
    );
    assert!(
        matches!(
            k.remember(RememberRequest::update(in_acme("bob"), shared, m.clone()))
                .unwrap_err(),
            KError::AccessDenied { .. }
        ),
        "a read grant is not a write"
    );
    let mut req = RememberRequest::create(in_acme("alice"), m);
    req.security = Some(wildcard(Effect::Deny));
    let denied = k.remember(req).unwrap().koid;
    assert!(
        k.get(in_acme("bob"), &denied).is_err(),
        "a wildcard deny refuses everyone"
    );
    assert!(k.get(in_acme("alice"), &denied).is_ok(), "except the owner");
}

// ---------------------------------------------------------------------------
// MVCC snapshot isolation (MRFC-0001 §8)
// ---------------------------------------------------------------------------

#[test]
fn t13_snapshot_reads_are_stable_under_concurrent_commits() {
    let (k, clock) = mk();
    let id = create_fact(&k, &alice(), "fact");
    let snap = k.snapshot();
    clock.tick(10);
    let mut req = RememberRequest::update(alice(), id, meta("fact"));
    req.properties.insert("v".into(), Value::Int(2));
    k.remember(req).unwrap();

    let old = k.get_at(alice(), &id, snap).unwrap();
    assert_eq!(old.version, 1);
    assert_eq!(old.properties.get("v"), None);
    let new = k.get(alice(), &id).unwrap();
    assert_eq!(new.version, 2);
    assert_eq!(new.properties.get("v"), Some(&Value::Int(2)));
}

// ---------------------------------------------------------------------------
// trace / explain (provenance as queries — the moat, review §10.1)
// ---------------------------------------------------------------------------

#[test]
fn t14_trace_returns_full_lineage() {
    let (k, _c) = mk();
    let id = create_fact(&k, &alice(), "fact");
    k.evolve(
        alice(),
        &id,
        LifecycleState::Active,
        Origin::Human,
        None,
        None,
    )
    .unwrap();
    k.remember(RememberRequest::update(alice(), id, meta("fact")))
        .unwrap();

    let lin = k.trace(alice(), &id).unwrap();
    assert_eq!(lin.versions.len(), 3);
    assert_eq!(lin.events.len(), 3);
    assert_eq!(
        lin.events.iter().map(|e| e.kind).collect::<Vec<_>>(),
        vec![
            EventKind::Created,
            EventKind::LifecycleChanged,
            EventKind::Updated
        ]
    );
    assert!(lin.events.windows(2).all(|w| w[0].seq < w[1].seq));
}

#[test]
fn t15_explain_answers_why_believed() {
    let (k, _c) = mk();
    let evidence_id = create_fact(&k, &alice(), "evidence");
    let mut req = RememberRequest::create(alice(), meta("claim"));
    req.semantic = Some(SemanticBlock {
        embedding_model: None,
        embedding: None,
        confidence: Some(0.99),
        source: Some("sec-10k-filing".into()),
        summary: None,
    });
    req.relationships.push(RelationshipRef {
        rel_type: "supported-by".into(),
        target: evidence_id,
        direction: Direction::Outbound,
    });
    let claim = k.remember(req).unwrap().koid;
    drive_to(&k, &alice(), &claim, LifecycleState::Verified);

    let ex = k.explain(alice(), &claim, None).unwrap();
    assert_eq!(ex.source.as_deref(), Some("sec-10k-filing"));
    assert_eq!(ex.confidence, Some(0.99));
    assert!(ex.verified);
    assert_eq!(ex.evidence, vec![("supported-by".to_string(), evidence_id)]);
    assert!(!ex.event_refs.is_empty());
}

// §33 memory explainability — explain/trace answer what, why, where, when.
#[test]
fn t15b_explain_answers_what_why_where_when() {
    let (k, _c) = mk();
    let mut req = AssertionRequest::new(alice(), "preference");
    req.properties
        .insert("prefers".into(), Value::Text("concise".into()));
    req.authority = Some("human_approved".into());
    req.evidence = vec![Evidence::new("src/prefs.md", EvidenceMethod::HumanProvided)];
    let id = k.assert_knowledge(req).unwrap().koid;

    // what: the stated value, as committed
    let ko = k.get(alice(), &id).unwrap();
    assert_eq!(
        ko.properties.get("prefers"),
        Some(&Value::Text("concise".into()))
    );
    // why: source + confidence from the evidence trail
    let ex = k.explain(alice(), &id, None).unwrap();
    assert_eq!(ex.source.as_deref(), Some("src/prefs.md"));
    assert!(ex.confidence.is_some());
    // still valid (never deleted) + who can access (owner)
    assert_ne!(ko.lifecycle.state, LifecycleState::Deleted);
    assert_eq!(ko.security.owner, "alice");
    // where: the artifact (same trail) — when: the commit timestamp
    let tr = k.trace(alice(), &id).unwrap();
    assert_eq!(tr.versions.len(), 1);
    let when = tr.versions[0].commit_ts;
    assert!(when > 0);
    assert_eq!(tr.events.len(), 1);
    assert_eq!(tr.events[0].commit_ts, when);
}

// ---------------------------------------------------------------------------
// prove (hash-chained audit — tamper evidence)
// ---------------------------------------------------------------------------

#[test]
fn t16_prove_valid_chain() {
    let (k, _c) = mk();
    let a = create_fact(&k, &alice(), "fact");
    let b = create_fact(&k, &alice(), "fact");
    k.evolve(
        alice(),
        &a,
        LifecycleState::Active,
        Origin::System,
        None,
        None,
    )
    .unwrap();
    k.remember(RememberRequest::update(alice(), b, meta("fact")))
        .unwrap();

    let proof = k.prove(alice(), &a).unwrap();
    assert!(proof.chain_valid);
    assert_eq!(proof.events, 4 + CATALOG_PREAMBLE as u64);
    let (seq, audit) = k.journal_head().unwrap();
    assert_eq!(seq, 4 + CATALOG_PREAMBLE as u64);
    assert_eq!(audit, proof.head_audit_hash);
}

#[test]
fn t17_prove_detects_tampered_event() {
    let (k, store, _c) = mk_with_store();
    let id = create_fact(&k, &alice(), "fact");
    k.remember(RememberRequest::update(alice(), id, meta("fact")))
        .unwrap();

    // attacker rewrites the note of event #1 in storage
    let raw = store
        .get(&ke_store_key(1 + CATALOG_PREAMBLE as u64))
        .unwrap()
        .unwrap();
    let mut ke = codec::decode_ke(&raw).unwrap();
    ke.note = Some("forged".into());
    let mut b = WriteBatch::new();
    b.put(ke_store_key(1), codec::encode_ke(&ke));
    store.write_batch(&b).unwrap();

    let proof = k.prove(alice(), &id).unwrap();
    assert!(
        !proof.chain_valid,
        "tampered event must break the audit chain"
    );
}

#[test]
fn t18_prove_detects_tampered_object_payload() {
    let (k, store, _c) = mk_with_store();
    let id = create_fact(&k, &alice(), "fact");
    // entry CATALOG_PREAMBLE: the catalog bootstrap row precedes the fact
    let ts = k.journal().unwrap()[CATALOG_PREAMBLE].commit_ts;

    let key = obj_store_key(&id, ts);
    let mut bytes = store.get(&key).unwrap().unwrap();
    let n = bytes.len();
    bytes[n - 1] ^= 0xFF; // flip a bit in the stored object
    let mut b = WriteBatch::new();
    b.put(key, bytes);
    store.write_batch(&b).unwrap();

    let proof = k.prove(alice(), &id).unwrap();
    assert!(!proof.chain_valid, "tampered payload must be detected");
}

#[test]
fn t18b_prove_with_signing_key_verifies_signatures() {
    let clock = Arc::new(ManualClock::new(10_000));
    let k = Kernel::open(Arc::new(MemoryEngine::new()), clock, 0xC0FFEE)
        .unwrap()
        .with_signing_key([0x11; 32]);
    let id = create_fact(&k, &alice(), "fact");
    k.remember(RememberRequest::update(alice(), id, meta("fact")))
        .unwrap();

    let proof = k.prove(alice(), &id).unwrap();
    assert!(proof.chain_valid);
    assert!(proof.signatures_verified);
    // every user event carries a signature; the catalog bootstrap row is
    // journaled at open, before the signing key exists — legitimately
    // unsigned, like any pre-signing history
    for ke in k.journal().unwrap().into_iter().skip(CATALOG_PREAMBLE) {
        assert!(ke.signature.is_some(), "signed kernel must sign every KE");
    }
}

#[test]
fn t18c_prove_detects_tampered_signature() {
    let clock = Arc::new(ManualClock::new(10_000));
    let store = Arc::new(MemoryEngine::new());
    let k = Kernel::open(store.clone(), clock, 0xC0FFEE)
        .unwrap()
        .with_signing_key([0x22; 32]);
    let id = create_fact(&k, &alice(), "fact");

    let raw = store
        .get(&ke_store_key(1 + CATALOG_PREAMBLE as u64))
        .unwrap()
        .unwrap();
    let mut ke = codec::decode_ke(&raw).unwrap();
    ke.signature = ke.signature.map(|mut s| {
        s[0] ^= 0xFF;
        s
    });
    let mut b = WriteBatch::new();
    b.put(ke_store_key(1), codec::encode_ke(&ke));
    store.write_batch(&b).unwrap();

    let proof = k.prove(alice(), &id).unwrap();
    assert!(!proof.signatures_verified, "bad signature must be detected");
}

// ---------------------------------------------------------------------------
// find_similar (hybrid recall: vector + text + filters + ACL)
// ---------------------------------------------------------------------------

fn create_with_vec(k: &Kernel, s: &Subject, t: &str, body: &str, emb: Vec<f32>) -> KOID {
    let mut req = RememberRequest::create(s.clone(), meta(t));
    req.properties
        .insert("body".into(), Value::Text(body.into()));
    req.semantic = Some(SemanticBlock {
        embedding_model: Some("test-model".into()),
        embedding: Some(emb),
        confidence: None,
        source: None,
        summary: None,
    });
    k.remember(req).unwrap().koid
}

#[test]
fn t19_vector_recall_orders_by_cosine() {
    let (k, _c) = mk();
    let a = create_with_vec(&k, &alice(), "fact", "alpha", vec![1.0, 0.0]);
    let b = create_with_vec(&k, &alice(), "fact", "beta", vec![0.9, 0.1]);
    let _c2 = create_with_vec(&k, &alice(), "fact", "gamma", vec![0.0, 1.0]);

    let res = k
        .find_similar(SimilarityQuery {
            context: alice().into(),
            filter: None,
            text: None,
            vector: Some(vec![1.0, 0.0]),
            embedding_model: None,
            k: 2,
            fusion: Fusion::VectorOnly,
        })
        .unwrap();
    assert_eq!(res.len(), 2);
    assert_eq!(res[0].ko.koid, a);
    assert_eq!(res[1].ko.koid, b);
    assert!(res[0].score > res[1].score);
}

#[test]
fn t20_text_recall_and_type_filter() {
    let (k, _c) = mk();
    let _a = create_with_vec(&k, &alice(), "fact", "cats are great", vec![1.0, 0.0]);
    let b = create_with_vec(&k, &alice(), "note", "dogs are loyal", vec![0.0, 1.0]);

    // type filter restricts to "note" only
    let res = k
        .find_similar(SimilarityQuery {
            context: alice().into(),
            filter: Some(PropertyFilter {
                type_name: Some("note".into()),
                required: vec![],
            }),
            text: Some("dogs".into()),
            vector: None,
            embedding_model: None,
            k: 5,
            fusion: Fusion::TextOnly,
        })
        .unwrap();
    assert_eq!(res.len(), 1);
    assert_eq!(res[0].ko.koid, b);
    assert!(res[0].score > 0.0);
}

#[test]
fn t21_rrf_fuses_vector_and_text_rankings() {
    let (k, _c) = mk();
    // A: strong vector match AND strong text match (ranks in both lists).
    // C: strong text match, orthogonal vector (ranks only in text).
    let a = create_with_vec(&k, &alice(), "fact", "cats", vec![1.0, 0.0]);
    let c = create_with_vec(&k, &alice(), "fact", "cats and dogs", vec![0.0, 1.0]);

    let res = k
        .find_similar(SimilarityQuery {
            context: alice().into(),
            filter: None,
            text: Some("cats".into()),
            vector: Some(vec![1.0, 0.0]),
            embedding_model: None,
            k: 3,
            fusion: Fusion::Rrf { k0: 60 },
        })
        .unwrap();
    assert_eq!(res.len(), 2);
    // A wins: it ranks in BOTH lists; C ranks only in text
    assert_eq!(res[0].ko.koid, a);
    assert_eq!(res[1].ko.koid, c);
    assert!(res[0].score > res[1].score);
}

#[test]
fn t22_find_similar_respects_acl_silently() {
    let (k, _c) = mk();
    let secret = create_with_vec(&k, &alice(), "fact", "classified", vec![1.0, 0.0]);
    let bob = Subject::new("bob");
    let res = k
        .find_similar(SimilarityQuery {
            context: bob.into(),
            filter: None,
            text: None,
            vector: Some(vec![1.0, 0.0]),
            embedding_model: None,
            k: 10,
            fusion: Fusion::VectorOnly,
        })
        .unwrap();
    assert!(res.is_empty(), "no existence leak for {}", secret);
}

// ---------------------------------------------------------------------------
// notify (CDC stream)
// ---------------------------------------------------------------------------

#[test]
fn t23_notify_delivers_commits_in_order_with_filter() {
    let (k, _c) = mk();
    let a = create_fact(&k, &alice(), "fact");
    let b = create_fact(&k, &alice(), "fact");

    let rx_a = k
        .notify(EventFilter {
            koid: Some(a),
            kinds: None,
        })
        .unwrap();
    let rx_b_created = k
        .notify(EventFilter {
            koid: Some(b),
            kinds: Some(vec![EventKind::Created]),
        })
        .unwrap();

    k.evolve(
        alice(),
        &a,
        LifecycleState::Active,
        Origin::System,
        None,
        None,
    )
    .unwrap();
    k.remember(RememberRequest::update(alice(), b, meta("fact")))
        .unwrap();

    let e1 = rx_a
        .recv_timeout(std::time::Duration::from_secs(1))
        .unwrap();
    assert_eq!(e1.kind, EventKind::LifecycleChanged);
    assert_eq!(e1.koid, a);

    // b's subscriber only wants Created, which happened BEFORE subscribe: empty
    assert!(rx_b_created.try_recv().is_err());
}

// ---------------------------------------------------------------------------
// determinism (MRFC-0011 §7 + §11: replay => identical journal)
// ---------------------------------------------------------------------------

#[test]
fn t24_deterministic_replay_produces_identical_journal() {
    fn script(k: &Kernel) {
        let a = create_fact(k, &alice(), "fact");
        k.evolve(
            alice(),
            &a,
            LifecycleState::Active,
            Origin::Human,
            None,
            Some("go".into()),
        )
        .unwrap();
        let mut req = RememberRequest::update(alice(), a, meta("fact"));
        req.properties.insert("n".into(), Value::Int(7));
        k.remember(req).unwrap();
        let _b = create_fact(k, &alice(), "note");
        k.forget(alice(), &a, ForgetMode::Tombstone, None, None)
            .unwrap();
    }
    let (k1, _c1) = mk();
    let (k2, _c2) = mk();
    script(&k1);
    script(&k2);
    let j1 = k1.journal().unwrap();
    let j2 = k2.journal().unwrap();
    assert_eq!(
        j1, j2,
        "identical script + clock schedule => identical journal"
    );
    assert_eq!(j1.len(), 5 + CATALOG_PREAMBLE);
    // byte-identical encodings too
    let b1: Vec<u8> = j1.iter().flat_map(codec::encode_ke).collect();
    let b2: Vec<u8> = j2.iter().flat_map(codec::encode_ke).collect();
    assert_eq!(b1, b2);
}

// ---------------------------------------------------------------------------
// concurrency (single-writer pipeline correctness)
// ---------------------------------------------------------------------------

#[test]
fn t25_concurrent_creators_get_unique_koids_and_gapless_journal() {
    let clock = Arc::new(ManualClock::new(50_000));
    let k = Arc::new(Kernel::open(Arc::new(MemoryEngine::new()), clock, 0xAB).unwrap());
    let mut handles = Vec::new();
    for t in 0..4 {
        let k = k.clone();
        handles.push(std::thread::spawn(move || {
            let mut ids = Vec::new();
            for i in 0..25 {
                let s = Subject::new(&format!("worker-{}-{}", t, i));
                ids.push(
                    k.remember(RememberRequest::create(s, meta("fact")))
                        .unwrap()
                        .koid,
                );
            }
            ids
        }));
    }
    let mut all: BTreeSet<KOID> = BTreeSet::new();
    for h in handles {
        for id in h.join().unwrap() {
            assert!(all.insert(id), "duplicate KOID across threads");
        }
    }
    assert_eq!(all.len(), 100);
    let journal = k.journal().unwrap();
    assert_eq!(journal.len(), 100 + CATALOG_PREAMBLE);
    // gapless sequence despite concurrency
    for (i, ke) in journal.iter().enumerate() {
        assert_eq!(ke.seq, (i + 1) as u64);
    }
}

// DB-004: mixed readers/writers — writes serialize on the pipe lock and
// heads move forward atomically, so a reader racing the writers must only
// ever observe complete committed KOs (no torn state, no version
// regression) and every write must land exactly once.
#[test]
fn t25b_concurrent_readers_and_writers_see_only_committed_state() {
    let (k, _clock) = mk();
    let k = Arc::new(k);
    // Seed hot KO: version 1, n = -1 (the only non-writer value).
    let mut seed = RememberRequest::create(alice(), meta("fact"));
    seed.properties.insert("n".into(), Value::Int(-1));
    let hot = k.remember(seed).unwrap().koid;

    const WRITERS: usize = 4;
    const UPDATES: usize = 40;
    let mut handles = Vec::new();
    for t in 0..WRITERS {
        let k = k.clone();
        handles.push(std::thread::spawn(move || {
            for i in 0..UPDATES {
                // Half the load is fresh KOs, half is hot-KO updates.
                if i % 2 == 0 {
                    let s = Subject::new(&format!("w{}-{}", t, i));
                    k.remember(RememberRequest::create(s, meta("fact")))
                        .unwrap();
                } else {
                    let mut req = RememberRequest::update(alice(), hot, meta("fact"));
                    req.properties
                        .insert("n".into(), Value::Int((t * 1000 + i) as i64));
                    k.remember(req).unwrap();
                }
            }
        }));
    }
    // Readers watch the hot KO through the whole storm.
    for r in 0..3 {
        let k = k.clone();
        handles.push(std::thread::spawn(move || {
            let mut last_v = 0u64;
            for _ in 0..200 {
                let ko = k.get(alice(), &hot).unwrap();
                let v = ko.version;
                assert!(v >= last_v, "reader {r}: version regressed {v} < {last_v}");
                last_v = v;
                match ko.properties.get("n") {
                    // Every observed n is a value a writer committed — a
                    // torn read would surface a mixed/none value.
                    Some(Value::Int(n)) => assert!(
                        *n == -1 || (0..(WRITERS * 1000) as i64).contains(n),
                        "reader {r}: torn value {n}"
                    ),
                    other => panic!("reader {r}: hot KO lost its n: {other:?}"),
                }
            }
        }));
    }
    for h in handles {
        h.join().unwrap();
    }
    // Every write landed exactly once: 1 seed + WRITERS×UPDATES entries,
    // gapless sequence, and the hot KO ends at 1 + (WRITERS×UPDATES/2).
    let journal = k.journal().unwrap();
    assert_eq!(journal.len(), 1 + WRITERS * UPDATES + CATALOG_PREAMBLE);
    for (i, ke) in journal.iter().enumerate() {
        assert_eq!(ke.seq, (i + 1) as u64);
    }
    let hot_ko = k.get(alice(), &hot).unwrap();
    assert_eq!(hot_ko.version, (1 + WRITERS * UPDATES / 2) as u64);
}

// §42 cache correctness — a warmed read cache must never serve a stale head
// after an update, and must drop the KO after deletion.
#[test]
fn t35_cache_never_serves_stale_heads() {
    let clock = Arc::new(ManualClock::new(10_000));
    let k = Kernel::open(Arc::new(MemoryEngine::new()), clock, 0xC0FFEE)
        .unwrap()
        .with_cache(64);
    let id = create_fact(&k, &alice(), "fact");
    let _ = k.get(alice(), &id).unwrap(); // warm the cache

    let mut req = RememberRequest::update(alice(), id, meta("fact"));
    req.properties.insert("v".into(), Value::Int(2));
    k.remember(req).unwrap();

    let ko = k.get(alice(), &id).unwrap();
    assert_eq!(ko.version, 2, "cache served the stale head");
    assert_eq!(ko.properties.get("v"), Some(&Value::Int(2)));

    k.forget(alice(), &id, ForgetMode::Tombstone, None, None)
        .unwrap();
    let ko = k.get(alice(), &id).unwrap();
    assert_eq!(
        ko.lifecycle.state,
        LifecycleState::Deleted,
        "cache served a pre-deletion head"
    );
}

// ---------------------------------------------------------------------------
// kernel reopen (journal recovery)
// ---------------------------------------------------------------------------

#[test]
fn t26_reopen_recovers_journal_head_and_continues_chain() {
    let clock = Arc::new(ManualClock::new(70_000));
    let store = Arc::new(MemoryEngine::new());
    let id;
    let (seq0, audit0);
    {
        let k = Kernel::open(store.clone(), clock.clone(), 1).unwrap();
        id = create_fact(&k, &alice(), "fact");
        let head = k.journal_head().unwrap();
        seq0 = head.0;
        audit0 = head.1;
    }
    // "restart": new Kernel over the same store
    let k2 = Kernel::open(store.clone(), clock.clone(), 1).unwrap();
    let (seq, audit) = k2.journal_head().unwrap();
    assert_eq!((seq, audit), (seq0, audit0));
    // chain continues unbroken after reopen
    k2.remember(RememberRequest::update(alice(), id, meta("fact")))
        .unwrap();
    let proof = k2.prove(alice(), &id).unwrap();
    assert!(proof.chain_valid);
    assert_eq!(proof.events, 2 + CATALOG_PREAMBLE as u64);
}

// ---------------------------------------------------------------------------
// MRFC-0060 Phase C2: uniqueness constraints
// ---------------------------------------------------------------------------

#[test]
fn t06m_unique_constraint_prevents_duplicate() {
    let (k, _c) = mk();
    k.register_schema(Schema::new("User", 1).unique(&["email"], UniquenessScope::Type))
        .unwrap();
    let mut r1 = RememberRequest::create(alice(), meta("User"));
    r1.properties
        .insert("email".into(), Value::Text("dup@b.com".into()));
    assert!(k.remember(r1).is_ok());

    // Same email → rejected
    let mut r2 = RememberRequest::create(alice(), meta("User"));
    r2.properties
        .insert("email".into(), Value::Text("dup@b.com".into()));
    let err = k.remember(r2).unwrap_err();
    assert!(matches!(err, KError::InvalidSchema(_)));
}

#[test]
fn t06n_composite_unique_enforced() {
    let (k, _c) = mk();
    k.register_schema(Schema::new("Org", 1).unique(&["tenant", "slug"], UniquenessScope::Type))
        .unwrap();
    let mut r1 = RememberRequest::create(alice(), meta("Org"));
    r1.properties
        .insert("tenant".into(), Value::Text("t1".into()));
    r1.properties
        .insert("slug".into(), Value::Text("acme".into()));
    assert!(k.remember(r1).is_ok());

    // Same tenant + same slug → rejected
    let mut r2 = RememberRequest::create(alice(), meta("Org"));
    r2.properties
        .insert("tenant".into(), Value::Text("t1".into()));
    r2.properties
        .insert("slug".into(), Value::Text("acme".into()));
    assert!(k.remember(r2).is_err());

    // Same tenant + different slug → ok
    let mut r3 = RememberRequest::create(alice(), meta("Org"));
    r3.properties
        .insert("tenant".into(), Value::Text("t1".into()));
    r3.properties
        .insert("slug".into(), Value::Text("beta".into()));
    assert!(k.remember(r3).is_ok());
}

#[test]
fn t06o_unique_update_same_value_does_not_conflict_with_self() {
    let (k, _c) = mk();
    k.register_schema(Schema::new("User", 1).unique(&["name"], UniquenessScope::Type))
        .unwrap();
    let mut r1 = RememberRequest::create(alice(), meta("User"));
    r1.properties
        .insert("name".into(), Value::Text("Alice".into()));
    let res = k.remember(r1).unwrap();

    // Update same KO with same name → ok (not a conflict with itself)
    let mut r2 = RememberRequest::update(alice(), res.koid, meta("User"));
    r2.expected_version = Some(res.version);
    r2.properties
        .insert("name".into(), Value::Text("Alice".into()));
    assert!(k.remember(r2).is_ok());
}

// ---- MRFC-0060 Phase C3: cardinality + ontology relationship enforcement ----

#[test]
fn t06p_cardinality_1to1_prevents_duplicate_target() {
    use std::collections::BTreeMap;
    let (k, _c) = mk();

    // Register ontology: Person worksAt Organization (1:1)
    let mut classes = BTreeMap::new();
    classes.insert(
        "Person".into(),
        ClassDef {
            name: "Person".into(),
            parent: None,
            description: None,
            properties: Vec::new(),
            ..Default::default()
        },
    );
    classes.insert(
        "Organization".into(),
        ClassDef {
            name: "Organization".into(),
            parent: None,
            description: None,
            properties: Vec::new(),
            ..Default::default()
        },
    );
    let mut relationships = BTreeMap::new();
    relationships.insert(
        ("worksAt".into(), Some("Person".into())),
        RelDef {
            name: "worksAt".into(),
            domain: Some("Person".into()),
            range: Some("Organization".into()),
            cardinality: Some(Cardinality::OneToOne),
            max_count: None,
            ..Default::default()
        },
    );
    let ontology = OntologyDef {
        namespace: "test".into(),
        version: "1".into(),
        classes,
        relationships,
        property_defs: BTreeMap::new(),
        mappings: vec![],
        ..Default::default()
    };
    k.register_ontology(OntologyRegistry::new(ontology).expect("valid ontology"));

    // Create target Organization
    let org = k
        .remember(RememberRequest::create(alice(), meta("Organization")))
        .unwrap();

    // First Person → worksAt → Org (ok)
    let mut r1 = RememberRequest::create(alice(), meta("Person"));
    r1.referential_policy = ReferentialPolicy::Enforced;
    r1.relationships.push(RelationshipRef {
        rel_type: "worksAt".into(),
        target: org.koid,
        direction: Direction::Outbound,
    });
    assert!(k.remember(r1).is_ok());

    // Second Person → worksAt → same Org (cardinality violation)
    let mut r2 = RememberRequest::create(alice(), meta("Person"));
    r2.referential_policy = ReferentialPolicy::Enforced;
    r2.relationships.push(RelationshipRef {
        rel_type: "worksAt".into(),
        target: org.koid,
        direction: Direction::Outbound,
    });
    let err = k.remember(r2).unwrap_err();
    assert!(matches!(err, KError::InvalidObject(_)));
}

#[test]
fn t06q_domain_mismatch_rejected_under_enforced() {
    use std::collections::BTreeMap;
    let (k, _c) = mk();

    // Ontology: "worksAt" domain=Person
    let mut classes = BTreeMap::new();
    classes.insert(
        "Person".into(),
        ClassDef {
            name: "Person".into(),
            parent: None,
            description: None,
            properties: Vec::new(),
            ..Default::default()
        },
    );
    classes.insert(
        "Document".into(),
        ClassDef {
            name: "Document".into(),
            parent: None,
            description: None,
            properties: Vec::new(),
            ..Default::default()
        },
    );
    let mut relationships = BTreeMap::new();
    relationships.insert(
        ("worksAt".into(), Some("Person".into())),
        RelDef {
            name: "worksAt".into(),
            domain: Some("Person".into()),
            range: None,
            cardinality: None,
            max_count: None,
            ..Default::default()
        },
    );
    let ontology = OntologyDef {
        namespace: "test".into(),
        version: "1".into(),
        classes,
        relationships,
        property_defs: BTreeMap::new(),
        mappings: vec![],
        ..Default::default()
    };
    k.register_ontology(OntologyRegistry::new(ontology).expect("valid ontology"));

    // A Document cannot have a "worksAt" relationship (domain mismatch)
    let mut r = RememberRequest::create(alice(), meta("Document"));
    r.referential_policy = ReferentialPolicy::Enforced;
    r.relationships.push(RelationshipRef {
        rel_type: "worksAt".into(),
        target: KOID::ZERO,
        direction: Direction::Outbound,
    });
    let err = k.remember(r).unwrap_err();
    assert!(matches!(err, KError::InvalidObject(_)));
}

#[test]
fn t06r_range_mismatch_rejected_under_enforced() {
    use std::collections::BTreeMap;
    let (k, _c) = mk();

    // Ontology: "worksAt" range=Organization
    let mut classes = BTreeMap::new();
    classes.insert(
        "Person".into(),
        ClassDef {
            name: "Person".into(),
            parent: None,
            description: None,
            properties: Vec::new(),
            ..Default::default()
        },
    );
    classes.insert(
        "Organization".into(),
        ClassDef {
            name: "Organization".into(),
            parent: None,
            description: None,
            properties: Vec::new(),
            ..Default::default()
        },
    );
    classes.insert(
        "Document".into(),
        ClassDef {
            name: "Document".into(),
            parent: None,
            description: None,
            properties: Vec::new(),
            ..Default::default()
        },
    );
    let mut relationships = BTreeMap::new();
    relationships.insert(
        ("worksAt".into(), Some("Person".into())),
        RelDef {
            name: "worksAt".into(),
            domain: Some("Person".into()),
            range: Some("Organization".into()),
            cardinality: None,
            max_count: None,
            ..Default::default()
        },
    );
    let ontology = OntologyDef {
        namespace: "test".into(),
        version: "1".into(),
        classes,
        relationships,
        property_defs: BTreeMap::new(),
        mappings: vec![],
        ..Default::default()
    };
    k.register_ontology(OntologyRegistry::new(ontology).expect("valid ontology"));

    // Create a Document as target (wrong type for range=Organization)
    let doc = k
        .remember(RememberRequest::create(alice(), meta("Document")))
        .unwrap();

    // Person → worksAt → Document (range mismatch: Document ≠ Organization)
    let mut r = RememberRequest::create(alice(), meta("Person"));
    r.referential_policy = ReferentialPolicy::Enforced;
    r.relationships.push(RelationshipRef {
        rel_type: "worksAt".into(),
        target: doc.koid,
        direction: Direction::Outbound,
    });
    let err = k.remember(r).unwrap_err();
    assert!(matches!(err, KError::InvalidObject(_)));
}

#[test]
fn t06s_permissive_policy_skips_ontology_checks() {
    use std::collections::BTreeMap;
    let (k, _c) = mk();

    // Same 1:1 ontology as t06p
    let mut classes = BTreeMap::new();
    classes.insert(
        "Person".into(),
        ClassDef {
            name: "Person".into(),
            parent: None,
            description: None,
            properties: Vec::new(),
            ..Default::default()
        },
    );
    classes.insert(
        "Organization".into(),
        ClassDef {
            name: "Organization".into(),
            parent: None,
            description: None,
            properties: Vec::new(),
            ..Default::default()
        },
    );
    let mut relationships = BTreeMap::new();
    relationships.insert(
        ("worksAt".into(), Some("Person".into())),
        RelDef {
            name: "worksAt".into(),
            domain: Some("Person".into()),
            range: Some("Organization".into()),
            cardinality: Some(Cardinality::OneToOne),
            max_count: None,
            ..Default::default()
        },
    );
    let ontology = OntologyDef {
        namespace: "test".into(),
        version: "1".into(),
        classes,
        relationships,
        property_defs: BTreeMap::new(),
        mappings: vec![],
        ..Default::default()
    };
    k.register_ontology(OntologyRegistry::new(ontology).expect("valid ontology"));

    let org = k
        .remember(RememberRequest::create(alice(), meta("Organization")))
        .unwrap();

    // Both use Permissive (default) — ontology checks are skipped
    let mut r1 = RememberRequest::create(alice(), meta("Person"));
    r1.relationships.push(RelationshipRef {
        rel_type: "worksAt".into(),
        target: org.koid,
        direction: Direction::Outbound,
    });
    assert!(k.remember(r1).is_ok());

    // Second Person → same Org also ok under Permissive
    let mut r2 = RememberRequest::create(alice(), meta("Person"));
    r2.relationships.push(RelationshipRef {
        rel_type: "worksAt".into(),
        target: org.koid,
        direction: Direction::Outbound,
    });
    assert!(k.remember(r2).is_ok());
}

// ---- MRFC-0060 Phase C3: enhanced cardinality (bidirectional, max_count, transact) ----

#[test]
fn t06t_one_to_many_inbound_exclusivity() {
    use std::collections::BTreeMap;
    let (k, _c) = mk();

    let mut classes = BTreeMap::new();
    classes.insert(
        "Employee".into(),
        ClassDef {
            name: "Employee".into(),
            parent: None,
            description: None,
            properties: Vec::new(),
            ..Default::default()
        },
    );
    classes.insert(
        "Department".into(),
        ClassDef {
            name: "Department".into(),
            parent: None,
            description: None,
            properties: Vec::new(),
            ..Default::default()
        },
    );
    let mut relationships = BTreeMap::new();
    relationships.insert(
        ("belongsTo".into(), Some("Employee".into())),
        RelDef {
            name: "belongsTo".into(),
            domain: Some("Employee".into()),
            range: Some("Department".into()),
            cardinality: Some(Cardinality::OneToMany),
            max_count: None,
            ..Default::default()
        },
    );
    let ontology = OntologyDef {
        namespace: "test".into(),
        version: "1".into(),
        classes,
        relationships,
        property_defs: BTreeMap::new(),
        mappings: vec![],
        ..Default::default()
    };
    k.register_ontology(OntologyRegistry::new(ontology).expect("valid ontology"));

    let dept = k
        .remember(RememberRequest::create(alice(), meta("Department")))
        .unwrap();

    // First Employee → belongsTo → Department (ok)
    let mut r1 = RememberRequest::create(alice(), meta("Employee"));
    r1.referential_policy = ReferentialPolicy::Enforced;
    r1.relationships.push(RelationshipRef {
        rel_type: "belongsTo".into(),
        target: dept.koid,
        direction: Direction::Outbound,
    });
    assert!(k.remember(r1).is_ok());

    // Second Employee → belongsTo → same Department (rejected — 1:N inbound exclusivity)
    let mut r2 = RememberRequest::create(alice(), meta("Employee"));
    r2.referential_policy = ReferentialPolicy::Enforced;
    r2.relationships.push(RelationshipRef {
        rel_type: "belongsTo".into(),
        target: dept.koid,
        direction: Direction::Outbound,
    });
    let err = k.remember(r2).unwrap_err();
    assert!(matches!(err, KError::InvalidObject(_)));
}

#[test]
fn t06u_max_count_enforced() {
    use std::collections::BTreeMap;
    let (k, _c) = mk();

    let mut classes = BTreeMap::new();
    classes.insert(
        "Person".into(),
        ClassDef {
            name: "Person".into(),
            parent: None,
            description: None,
            properties: Vec::new(),
            ..Default::default()
        },
    );
    classes.insert(
        "Project".into(),
        ClassDef {
            name: "Project".into(),
            parent: None,
            description: None,
            properties: Vec::new(),
            ..Default::default()
        },
    );
    let mut relationships = BTreeMap::new();
    relationships.insert(
        ("memberOf".into(), Some("Person".into())),
        RelDef {
            name: "memberOf".into(),
            domain: Some("Person".into()),
            range: Some("Project".into()),
            cardinality: Some(Cardinality::ManyToMany),
            max_count: Some(2),
            ..Default::default()
        },
    );
    let ontology = OntologyDef {
        namespace: "test".into(),
        version: "1".into(),
        classes,
        relationships,
        property_defs: BTreeMap::new(),
        mappings: vec![],
        ..Default::default()
    };
    k.register_ontology(OntologyRegistry::new(ontology).expect("valid ontology"));

    let p1 = k
        .remember(RememberRequest::create(alice(), meta("Project")))
        .unwrap();
    let p2 = k
        .remember(RememberRequest::create(alice(), meta("Project")))
        .unwrap();
    let p3 = k
        .remember(RememberRequest::create(alice(), meta("Project")))
        .unwrap();

    // 3 memberOf relationships in one request → rejected (max 2)
    let mut r = RememberRequest::create(alice(), meta("Person"));
    r.referential_policy = ReferentialPolicy::Enforced;
    r.relationships.push(RelationshipRef {
        rel_type: "memberOf".into(),
        target: p1.koid,
        direction: Direction::Outbound,
    });
    r.relationships.push(RelationshipRef {
        rel_type: "memberOf".into(),
        target: p2.koid,
        direction: Direction::Outbound,
    });
    r.relationships.push(RelationshipRef {
        rel_type: "memberOf".into(),
        target: p3.koid,
        direction: Direction::Outbound,
    });
    let err = k.remember(r).unwrap_err();
    assert!(matches!(err, KError::InvalidObject(_)));
}

#[test]
fn t06v_max_count_within_limit_passes() {
    use std::collections::BTreeMap;
    let (k, _c) = mk();

    let mut classes = BTreeMap::new();
    classes.insert(
        "Person".into(),
        ClassDef {
            name: "Person".into(),
            parent: None,
            description: None,
            properties: Vec::new(),
            ..Default::default()
        },
    );
    classes.insert(
        "Project".into(),
        ClassDef {
            name: "Project".into(),
            parent: None,
            description: None,
            properties: Vec::new(),
            ..Default::default()
        },
    );
    let mut relationships = BTreeMap::new();
    relationships.insert(
        ("memberOf".into(), Some("Person".into())),
        RelDef {
            name: "memberOf".into(),
            domain: Some("Person".into()),
            range: Some("Project".into()),
            cardinality: Some(Cardinality::ManyToMany),
            max_count: Some(2),
            ..Default::default()
        },
    );
    let ontology = OntologyDef {
        namespace: "test".into(),
        version: "1".into(),
        classes,
        relationships,
        property_defs: BTreeMap::new(),
        mappings: vec![],
        ..Default::default()
    };
    k.register_ontology(OntologyRegistry::new(ontology).expect("valid ontology"));

    let p1 = k
        .remember(RememberRequest::create(alice(), meta("Project")))
        .unwrap();
    let p2 = k
        .remember(RememberRequest::create(alice(), meta("Project")))
        .unwrap();

    // 2 memberOf relationships → ok (exactly at limit)
    let mut r = RememberRequest::create(alice(), meta("Person"));
    r.referential_policy = ReferentialPolicy::Enforced;
    r.relationships.push(RelationshipRef {
        rel_type: "memberOf".into(),
        target: p1.koid,
        direction: Direction::Outbound,
    });
    r.relationships.push(RelationshipRef {
        rel_type: "memberOf".into(),
        target: p2.koid,
        direction: Direction::Outbound,
    });
    assert!(k.remember(r).is_ok());
}

#[test]
fn t06w_one_to_one_outbound_source_side() {
    use std::collections::BTreeMap;
    let (k, _c) = mk();

    let mut classes = BTreeMap::new();
    classes.insert(
        "Person".into(),
        ClassDef {
            name: "Person".into(),
            parent: None,
            description: None,
            properties: Vec::new(),
            ..Default::default()
        },
    );
    classes.insert(
        "Organization".into(),
        ClassDef {
            name: "Organization".into(),
            parent: None,
            description: None,
            properties: Vec::new(),
            ..Default::default()
        },
    );
    let mut relationships = BTreeMap::new();
    relationships.insert(
        ("worksAt".into(), Some("Person".into())),
        RelDef {
            name: "worksAt".into(),
            domain: Some("Person".into()),
            range: Some("Organization".into()),
            cardinality: Some(Cardinality::OneToOne),
            max_count: None,
            ..Default::default()
        },
    );
    let ontology = OntologyDef {
        namespace: "test".into(),
        version: "1".into(),
        classes,
        relationships,
        property_defs: BTreeMap::new(),
        mappings: vec![],
        ..Default::default()
    };
    k.register_ontology(OntologyRegistry::new(ontology).expect("valid ontology"));

    let org1 = k
        .remember(RememberRequest::create(alice(), meta("Organization")))
        .unwrap();
    let org2 = k
        .remember(RememberRequest::create(alice(), meta("Organization")))
        .unwrap();

    // One Person with two worksAt → rejected (1:1 outbound)
    let mut r = RememberRequest::create(alice(), meta("Person"));
    r.referential_policy = ReferentialPolicy::Enforced;
    r.relationships.push(RelationshipRef {
        rel_type: "worksAt".into(),
        target: org1.koid,
        direction: Direction::Outbound,
    });
    r.relationships.push(RelationshipRef {
        rel_type: "worksAt".into(),
        target: org2.koid,
        direction: Direction::Outbound,
    });
    let err = k.remember(r).unwrap_err();
    assert!(matches!(err, KError::InvalidObject(_)));
}

#[test]
fn t06x_transact_cardinality_inbound_across_batch() {
    use std::collections::BTreeMap;
    let (k, _c) = mk();

    let mut classes = BTreeMap::new();
    classes.insert(
        "Employee".into(),
        ClassDef {
            name: "Employee".into(),
            parent: None,
            description: None,
            properties: Vec::new(),
            ..Default::default()
        },
    );
    classes.insert(
        "Department".into(),
        ClassDef {
            name: "Department".into(),
            parent: None,
            description: None,
            properties: Vec::new(),
            ..Default::default()
        },
    );
    let mut relationships = BTreeMap::new();
    relationships.insert(
        ("belongsTo".into(), Some("Employee".into())),
        RelDef {
            name: "belongsTo".into(),
            domain: Some("Employee".into()),
            range: Some("Department".into()),
            cardinality: Some(Cardinality::OneToMany),
            max_count: None,
            ..Default::default()
        },
    );
    k.register_ontology(
        OntologyRegistry::new(OntologyDef {
            namespace: "test".into(),
            version: "1".into(),
            classes,
            relationships,
            property_defs: BTreeMap::new(),
            mappings: vec![],
            ..Default::default()
        })
        .expect("valid ontology"),
    );

    // Create Department + two Employees in one transact
    let dept_koid = KOID::from_bytes([1u8; 16]);
    let emp1_koid = KOID::from_bytes([2u8; 16]);
    let emp2_koid = KOID::from_bytes([3u8; 16]);

    let mut r_dept = RememberRequest::create(alice(), meta("Department"));
    r_dept.koid = Some(dept_koid);
    r_dept.referential_policy = ReferentialPolicy::Enforced;

    let mut r1 = RememberRequest::create(alice(), meta("Employee"));
    r1.koid = Some(emp1_koid);
    r1.referential_policy = ReferentialPolicy::Enforced;
    r1.relationships.push(RelationshipRef {
        rel_type: "belongsTo".into(),
        target: dept_koid,
        direction: Direction::Outbound,
    });

    let mut r2 = RememberRequest::create(alice(), meta("Employee"));
    r2.koid = Some(emp2_koid);
    r2.referential_policy = ReferentialPolicy::Enforced;
    r2.relationships.push(RelationshipRef {
        rel_type: "belongsTo".into(),
        target: dept_koid,
        direction: Direction::Outbound,
    });

    // Both employees target same department → inbound cardinality violated intra-batch
    let err = k
        .transact(vec![
            TransactionOp::new(alice(), r_dept),
            TransactionOp::new(alice(), r1),
            TransactionOp::new(alice(), r2),
        ])
        .unwrap_err();
    assert!(matches!(err, KError::InvalidObject(_)));
}

/// PR 11: `N:1` is a reference. Many sources may share one target (unlike 1:1 and 1:N, which
/// keep a target to one source), and a source holds at most one edge of it, on both write paths.
#[test]
fn t06w_cardinality_n_to_1_is_a_reference() {
    use std::collections::BTreeMap;
    let (k, _c) = mk();
    let class = |n: &str| ClassDef {
        name: n.into(),
        ..Default::default()
    };
    let mut relationships = BTreeMap::new();
    relationships.insert(
        ("placedBy".into(), Some("Order".into())),
        RelDef {
            name: "placedBy".into(),
            domain: Some("Order".into()),
            range: Some("Customer".into()),
            cardinality: Some(Cardinality::ManyToOne),
            ..Default::default()
        },
    );
    k.register_ontology(
        OntologyRegistry::new(OntologyDef {
            namespace: "test".into(),
            version: "1".into(),
            classes: BTreeMap::from([
                ("Order".into(), class("Order")),
                ("Customer".into(), class("Customer")),
            ]),
            relationships,
            ..Default::default()
        })
        .expect("valid ontology"),
    );
    let ann = k
        .remember(RememberRequest::create(alice(), meta("Customer")))
        .unwrap()
        .koid;
    let bob = k
        .remember(RememberRequest::create(alice(), meta("Customer")))
        .unwrap()
        .koid;
    let order = |targets: &[KOID]| {
        let mut r = RememberRequest::create(alice(), meta("Order"));
        r.referential_policy = ReferentialPolicy::Enforced;
        for t in targets {
            r.relationships.push(RelationshipRef {
                rel_type: "placedBy".into(),
                target: *t,
                direction: Direction::Outbound,
            });
        }
        r
    };
    // two orders of one customer: allowed, on both paths
    assert!(k.remember(order(&[ann])).is_ok());
    assert!(k.remember(order(&[ann])).is_ok());
    assert!(k
        .transact(vec![
            TransactionOp::new(alice(), order(&[bob])),
            TransactionOp::new(alice(), order(&[bob])),
        ])
        .is_ok());
    // one order placed by two customers: refused, on both paths
    let err = k.remember(order(&[ann, bob])).unwrap_err();
    assert!(matches!(err, KError::InvalidObject(_)), "{err:?}");
    let err = k
        .transact(vec![TransactionOp::new(alice(), order(&[ann, bob]))])
        .unwrap_err();
    assert!(matches!(err, KError::InvalidObject(_)), "{err:?}");
}

#[test]
fn t06y_transact_range_check_within_batch() {
    use std::collections::BTreeMap;
    let (k, _c) = mk();

    let mut classes = BTreeMap::new();
    classes.insert(
        "Person".into(),
        ClassDef {
            name: "Person".into(),
            parent: None,
            description: None,
            properties: Vec::new(),
            ..Default::default()
        },
    );
    classes.insert(
        "Organization".into(),
        ClassDef {
            name: "Organization".into(),
            parent: None,
            description: None,
            properties: Vec::new(),
            ..Default::default()
        },
    );
    let mut relationships = BTreeMap::new();
    relationships.insert(
        ("worksAt".into(), Some("Person".into())),
        RelDef {
            name: "worksAt".into(),
            domain: Some("Person".into()),
            range: Some("Organization".into()),
            cardinality: None,
            max_count: None,
            ..Default::default()
        },
    );
    k.register_ontology(
        OntologyRegistry::new(OntologyDef {
            namespace: "test".into(),
            version: "1".into(),
            classes,
            relationships,
            property_defs: BTreeMap::new(),
            mappings: vec![],
            ..Default::default()
        })
        .expect("valid ontology"),
    );

    let org_koid = KOID::from_bytes([10u8; 16]);
    let person_koid = KOID::from_bytes([20u8; 16]);

    // Create both Organization and Person in one batch; Person targets Org
    let mut r_org = RememberRequest::create(alice(), meta("Organization"));
    r_org.koid = Some(org_koid);
    r_org.referential_policy = ReferentialPolicy::Enforced;

    let mut r_person = RememberRequest::create(alice(), meta("Person"));
    r_person.koid = Some(person_koid);
    r_person.referential_policy = ReferentialPolicy::Enforced;
    r_person.relationships.push(RelationshipRef {
        rel_type: "worksAt".into(),
        target: org_koid,
        direction: Direction::Outbound,
    });

    // Range check resolves target type from within-batch → should pass
    let results = k
        .transact(vec![
            TransactionOp::new(alice(), r_org),
            TransactionOp::new(alice(), r_person),
        ])
        .unwrap();
    assert_eq!(results.len(), 2);
}

// ---- MRFC-0060 Phase C5: transaction-aware constraints ----

#[test]
fn t06z_deferred_unique_intra_batch_conflict() {
    let (k, _c) = mk();
    k.register_schema(Schema::new("User", 1).unique_deferred(&["email"], UniquenessScope::Type))
        .unwrap();

    let mut r1 = RememberRequest::create(alice(), meta("User"));
    r1.properties
        .insert("email".into(), Value::Text("dup@b.com".into()));
    let mut r2 = RememberRequest::create(alice(), meta("User"));
    r2.properties
        .insert("email".into(), Value::Text("dup@b.com".into()));

    // Both in one batch → deferred uniqueness catches intra-batch conflict
    let err = k
        .transact(vec![
            TransactionOp::new(alice(), r1),
            TransactionOp::new(alice(), r2),
        ])
        .unwrap_err();
    assert!(matches!(err, KError::InvalidSchema(_)));
    let msg = format!("{}", err);
    assert!(msg.contains("deferred") && msg.contains("within batch"));
}

#[test]
fn t06za_deferred_unique_storage_conflict() {
    let (k, _c) = mk();
    k.register_schema(Schema::new("User", 1).unique_deferred(&["email"], UniquenessScope::Type))
        .unwrap();

    // Commit one first
    let mut r1 = RememberRequest::create(alice(), meta("User"));
    r1.properties
        .insert("email".into(), Value::Text("exists@b.com".into()));
    k.remember(r1).unwrap();

    // Then try another with same email in transact → deferred catches storage conflict
    let mut r2 = RememberRequest::create(alice(), meta("User"));
    r2.properties
        .insert("email".into(), Value::Text("exists@b.com".into()));
    let err = k
        .transact(vec![TransactionOp::new(alice(), r2)])
        .unwrap_err();
    assert!(matches!(err, KError::InvalidSchema(_)));
    assert!(format!("{}", err).contains("already exists"));
}

#[test]
fn t06zb_deferred_check_constraint_in_transact() {
    let (k, _c) = mk();
    k.register_schema(
        Schema::new("Event", 1)
            .property("start_date", "Text")
            .property("end_date", "Text")
            .check_deferred(
                "end_ge_start",
                CheckExpression::Compare {
                    op: CompareOp::Gte,
                    left: Box::new(CheckExpression::Property("end_date".into())),
                    right: Box::new(CheckExpression::Property("start_date".into())),
                },
            ),
    )
    .unwrap();

    let mut r1 = RememberRequest::create(alice(), meta("Event"));
    r1.properties
        .insert("start_date".into(), Value::Text("2024-06-01".into()));
    r1.properties
        .insert("end_date".into(), Value::Text("2024-01-01".into())); // end < start → violation

    let err = k
        .transact(vec![TransactionOp::new(alice(), r1)])
        .unwrap_err();
    assert!(matches!(err, KError::InvalidSchema(_)));
    assert!(format!("{}", err).contains("end_ge_start"));
}

#[test]
fn t06zc_deferred_unique_passes_when_no_conflict() {
    let (k, _c) = mk();
    k.register_schema(Schema::new("User", 1).unique_deferred(&["email"], UniquenessScope::Type))
        .unwrap();

    let mut r1 = RememberRequest::create(alice(), meta("User"));
    r1.properties
        .insert("email".into(), Value::Text("a@b.com".into()));
    let mut r2 = RememberRequest::create(alice(), meta("User"));
    r2.properties
        .insert("email".into(), Value::Text("b@c.com".into()));

    // Different emails → no conflict
    let results = k
        .transact(vec![
            TransactionOp::new(alice(), r1),
            TransactionOp::new(alice(), r2),
        ])
        .unwrap();
    assert_eq!(results.len(), 2);
}

#[test]
fn t06zd_immediate_unique_still_fails_fast_in_transact() {
    let (k, _c) = mk();
    k.register_schema(Schema::new("User", 1).unique(&["email"], UniquenessScope::Type))
        .unwrap();

    // Commit one first
    let mut r1 = RememberRequest::create(alice(), meta("User"));
    r1.properties
        .insert("email".into(), Value::Text("immediate@b.com".into()));
    k.remember(r1).unwrap();

    // transact with same email → immediate constraint fails fast (not deferred)
    let mut r2 = RememberRequest::create(alice(), meta("User"));
    r2.properties
        .insert("email".into(), Value::Text("immediate@b.com".into()));
    let err = k
        .transact(vec![TransactionOp::new(alice(), r2)])
        .unwrap_err();
    assert!(matches!(err, KError::InvalidSchema(_)));
    // Immediate violation message does NOT mention "deferred"
    assert!(!format!("{}", err).contains("deferred"));
}

// --- MRFC-0060 Phase C6: Constraint Dependency Graph ---

#[test]
fn t06ze_write_set_filters_unaffected_check_constraints() {
    // A check constraint on "end_date >= start_date" references only those two
    // properties. Updating an unrelated property ("title") should skip the
    // constraint evaluation entirely via write-set filtering.
    let (k, _c) = mk();
    k.register_schema(
        Schema::new("Event", 1)
            .property("title", "Text")
            .property("start_date", "Text")
            .property("end_date", "Text")
            .check(
                "end_ge_start",
                CheckExpression::Compare {
                    op: CompareOp::Gte,
                    left: Box::new(CheckExpression::Property("end_date".into())),
                    right: Box::new(CheckExpression::Property("start_date".into())),
                },
            ),
    )
    .unwrap();

    let mut r1 = RememberRequest::create(alice(), meta("Event"));
    r1.properties
        .insert("title".into(), Value::Text("Conf".into()));
    r1.properties
        .insert("start_date".into(), Value::Text("2024-06-01".into()));
    r1.properties
        .insert("end_date".into(), Value::Text("2024-06-30".into()));
    let rem = k.remember(r1).unwrap();

    // Update only "title" — include all properties but only change title.
    // write-set = {"title"}, which doesn't intersect {"end_date", "start_date"}.
    let mut r2 = RememberRequest::update(alice(), rem.koid, meta("Event"));
    r2.expected_version = Some(rem.version);
    r2.properties
        .insert("title".into(), Value::Text("NewTitle".into()));
    r2.properties
        .insert("start_date".into(), Value::Text("2024-06-01".into()));
    r2.properties
        .insert("end_date".into(), Value::Text("2024-06-30".into()));
    let rem2 = k.remember(r2).unwrap();
    assert_eq!(rem2.version, rem.version + 1);
}

#[test]
fn t06zf_update_no_property_change_skim_passes() {
    // Skim optimization: empty write-set on update → zero constraint overhead.
    let (k, _c) = mk();
    k.register_schema(Schema::new("Item", 1).property("name", "Text").check(
        "name_not_empty",
        CheckExpression::Compare {
            op: CompareOp::Neq,
            left: Box::new(CheckExpression::Property("name".into())),
            right: Box::new(CheckExpression::Literal(Value::Text("".into()))),
        },
    ))
    .unwrap();

    let mut r1 = RememberRequest::create(alice(), meta("Item"));
    r1.properties
        .insert("name".into(), Value::Text("ValidName".into()));
    let rem = k.remember(r1).unwrap();

    // Update with identical properties — write-set is empty → skim.
    let mut r2 = RememberRequest::update(alice(), rem.koid, meta("Item"));
    r2.expected_version = Some(rem.version);
    r2.properties
        .insert("name".into(), Value::Text("ValidName".into()));
    let rem2 = k.remember(r2).unwrap();
    assert_eq!(rem2.version, rem.version + 1);
}

// --- MRFC-0060 Phase C7: Connector Pushdown conformance --------------------

/// Wraps MemoryEngine to override constraint capabilities.
struct CapableEngine {
    inner: MemoryEngine,
    caps: ConstraintCapabilities,
}
impl CapableEngine {
    fn new(caps: ConstraintCapabilities) -> Self {
        CapableEngine {
            inner: MemoryEngine::new(),
            caps,
        }
    }
}
impl StorageEngine for CapableEngine {
    fn get(&self, key: &[u8]) -> KResult<Option<Vec<u8>>> {
        self.inner.get(key)
    }
    fn scan(&self, prefix: &[u8]) -> KResult<Vec<(Vec<u8>, Vec<u8>)>> {
        self.inner.scan(prefix)
    }
    fn write_batch(&self, batch: &WriteBatch) -> KResult<()> {
        self.inner.write_batch(batch)
    }
    fn constraint_capabilities(&self) -> ConstraintCapabilities {
        self.caps
    }
}

#[test]
fn t06zg_check_pushdown_skips_kernel_evaluation() {
    // Backend claims `check: true` — kernel skips check constraint evaluation.
    let caps = ConstraintCapabilities {
        check: true,
        unique: false,
        not_null: false,
    };
    let engine = Arc::new(CapableEngine::new(caps));
    let clock = Arc::new(ManualClock::new(1000));
    let k = Kernel::open(engine, clock.clone(), 42).unwrap();

    // Register a schema with a check constraint that would normally reject.
    k.register_schema(Schema::new("Item", 1).property("qty", "Int").check(
        "qty_positive",
        CheckExpression::Compare {
            op: CompareOp::Gt,
            left: Box::new(CheckExpression::Property("qty".into())),
            right: Box::new(CheckExpression::Literal(Value::Int(0))),
        },
    ))
    .unwrap();

    // qty=-5 violates qty > 0, but kernel trusts backend → write succeeds.
    let mut r = RememberRequest::create(alice(), meta("Item"));
    r.properties.insert("qty".into(), Value::Int(-5));
    let result = k.remember(r);
    assert!(
        result.is_ok(),
        "kernel should trust backend and skip check; got {:?}",
        result.err()
    );
}

#[test]
fn t06zh_default_capabilities_still_enforce() {
    // Default MemoryEngine (all-false) still enforces everything.
    let (k, _) = mk();
    k.register_schema(Schema::new("Item", 1).property("qty", "Int").check(
        "qty_positive",
        CheckExpression::Compare {
            op: CompareOp::Gt,
            left: Box::new(CheckExpression::Property("qty".into())),
            right: Box::new(CheckExpression::Literal(Value::Int(0))),
        },
    ))
    .unwrap();

    let mut r = RememberRequest::create(alice(), meta("Item"));
    r.properties.insert("qty".into(), Value::Int(-5));
    let result = k.remember(r);
    assert!(
        result.is_err(),
        "default engine should enforce check constraints"
    );
}

#[test]
fn t06zi_not_null_pushdown_skips_required_check() {
    // Backend claims `not_null: true` — kernel skips required property checks.
    let caps = ConstraintCapabilities {
        check: false,
        unique: false,
        not_null: true,
    };
    let engine = Arc::new(CapableEngine::new(caps));
    let clock = Arc::new(ManualClock::new(1000));
    let k = Kernel::open(engine, clock.clone(), 42).unwrap();

    k.register_schema(Schema::new("Item", 1).required_property("name", "Text"))
        .unwrap();

    // Missing required "name" — kernel trusts backend's NOT NULL enforcement.
    let r = RememberRequest::create(alice(), meta("Item"));
    let result = k.remember(r);
    assert!(
        result.is_ok(),
        "kernel should skip required check; got {:?}",
        result.err()
    );
}

#[test]
fn t06zj_unique_pushdown_skips_immediate_uniqueness_in_transact() {
    // Backend claims `unique: true` — kernel skips immediate uniqueness check in transact.
    let caps = ConstraintCapabilities {
        check: false,
        unique: true,
        not_null: false,
    };
    let engine = Arc::new(CapableEngine::new(caps));
    let clock = Arc::new(ManualClock::new(1000));
    let k = Kernel::open(engine, clock.clone(), 42).unwrap();

    k.register_schema(Schema::new("User", 1).unique(&["email"], UniquenessScope::Type))
        .unwrap();

    // First object with email X.
    let mut r1 = RememberRequest::create(alice(), meta("User"));
    r1.properties
        .insert("email".into(), Value::Text("dup@x.com".into()));
    let op1 = TransactionOp::new(alice(), r1);

    // Second object with same email X — would conflict but backend handles it.
    let mut r2 = RememberRequest::create(alice(), meta("User"));
    r2.properties
        .insert("email".into(), Value::Text("dup@x.com".into()));
    let op2 = TransactionOp::new(alice(), r2);

    let result = k.transact(vec![op1, op2]);
    assert!(
        result.is_ok(),
        "kernel should trust backend uniqueness; got {:?}",
        result.err()
    );
}

// --- C8: constraint inference ---

#[test]
fn t06zk_inference_discovers_uniqueness_candidate() {
    let (k, _clock) = mk();
    k.register_schema(Schema::new("User", 1).property("email", "Text"))
        .unwrap();

    // Create 3 users with distinct emails.
    let mut r1 = RememberRequest::create(alice(), meta("User"));
    r1.properties
        .insert("email".into(), Value::Text("a@b.com".into()));
    k.remember(r1).unwrap();

    let mut r2 = RememberRequest::create(alice(), meta("User"));
    r2.properties
        .insert("email".into(), Value::Text("c@d.com".into()));
    k.remember(r2).unwrap();

    let mut r3 = RememberRequest::create(alice(), meta("User"));
    r3.properties
        .insert("email".into(), Value::Text("e@f.com".into()));
    k.remember(r3).unwrap();

    let candidates = k.infer_constraints(&alice(), "User").unwrap();
    let unique = candidates
        .iter()
        .find(|c| c.constraint_desc.contains("UNIQUE"));
    assert!(unique.is_some(), "should infer UNIQUE(email)");
    let u = unique.unwrap();
    assert_eq!(u.type_name, "User");
    assert_eq!(u.confidence, 1.0);
    assert_eq!(u.violations, 0);
}

#[test]
fn t06zl_inference_never_auto_enforces() {
    // AC-18: inferred constraints must never auto-promote to ENFORCED.
    let (k, _clock) = mk();
    k.register_schema(Schema::new("Item", 1).property("value", "Int"))
        .unwrap();

    // Create items with duplicate values (would violate UNIQUE).
    let mut r1 = RememberRequest::create(alice(), meta("Item"));
    r1.properties.insert("value".into(), Value::Int(42));
    k.remember(r1).unwrap();

    let mut r2 = RememberRequest::create(alice(), meta("Item"));
    r2.properties.insert("value".into(), Value::Int(42));
    k.remember(r2).unwrap();

    // Inference shows duplicates...
    let candidates = k.infer_constraints(&alice(), "Item").unwrap();
    let unique = candidates
        .iter()
        .find(|c| c.constraint_desc.contains("UNIQUE"));
    assert!(unique.is_some());
    assert!(unique.unwrap().violations > 0);

    // ...but writes still succeed because nothing was auto-registered.
    let mut r3 = RememberRequest::create(alice(), meta("Item"));
    r3.properties.insert("value".into(), Value::Int(42));
    let result = k.remember(r3);
    assert!(
        result.is_ok(),
        "AC-18 violated: inference auto-enforced a constraint; got {:?}",
        result.err()
    );
}

// --- C9 Programmable Constraints ---

#[test]
fn t06zm_arithmetic_check_constraint_enforced() {
    // Register schema with arithmetic check: @total == @price * @quantity
    let (k, _clock) = mk();
    let schema = Schema::new("Order", 1)
        .property("total", "Int")
        .property("price", "Int")
        .property("quantity", "Int")
        .check(
            "total_eq_price_times_qty",
            CheckExpression::Compare {
                op: CompareOp::Eq,
                left: Box::new(CheckExpression::Property("total".into())),
                right: Box::new(CheckExpression::Arith(
                    Box::new(CheckExpression::Property("price".into())),
                    ArithOp::Mul,
                    Box::new(CheckExpression::Property("quantity".into())),
                )),
            },
        );
    k.register_schema(schema).unwrap();

    // Valid: total == price * quantity
    let mut r1 = RememberRequest::create(alice(), meta("Order"));
    r1.properties.insert("total".into(), Value::Int(100));
    r1.properties.insert("price".into(), Value::Int(20));
    r1.properties.insert("quantity".into(), Value::Int(5));
    assert!(k.remember(r1).is_ok());

    // Invalid: total != price * quantity → constraint violation
    let mut r2 = RememberRequest::create(alice(), meta("Order"));
    r2.properties.insert("total".into(), Value::Int(999));
    r2.properties.insert("price".into(), Value::Int(20));
    r2.properties.insert("quantity".into(), Value::Int(5));
    let result = k.remember(r2);
    assert!(result.is_err());
    let err = format!("{:?}", result.unwrap_err());
    assert!(err.contains("total_eq_price_times_qty"));
}

#[test]
fn t06zn_conditional_if_constraint() {
    // IF @status == "active" THEN @email != NULL ELSE true
    let (k, _clock) = mk();
    let schema = Schema::new("User", 1)
        .property("status", "Text")
        .nullable_property("email", "Text")
        .check(
            "active_requires_email",
            CheckExpression::If(
                Box::new(CheckExpression::Compare {
                    op: CompareOp::Eq,
                    left: Box::new(CheckExpression::Property("status".into())),
                    right: Box::new(CheckExpression::Literal(Value::Text("active".into()))),
                }),
                Box::new(CheckExpression::Compare {
                    op: CompareOp::Neq,
                    left: Box::new(CheckExpression::Property("email".into())),
                    right: Box::new(CheckExpression::Literal(Value::Null)),
                }),
                Box::new(CheckExpression::Literal(Value::Bool(true))),
            ),
        );
    k.register_schema(schema).unwrap();

    // Active with email → ok
    let mut r1 = RememberRequest::create(alice(), meta("User"));
    r1.properties
        .insert("status".into(), Value::Text("active".into()));
    r1.properties
        .insert("email".into(), Value::Text("u@x.com".into()));
    assert!(k.remember(r1).is_ok());

    // Active with null → violated
    let mut r2 = RememberRequest::create(alice(), meta("User"));
    r2.properties
        .insert("status".into(), Value::Text("active".into()));
    r2.properties.insert("email".into(), Value::Null);
    let result = k.remember(r2);
    assert!(result.is_err());

    // Inactive with null → ok (else branch)
    let mut r3 = RememberRequest::create(alice(), meta("User"));
    r3.properties
        .insert("status".into(), Value::Text("inactive".into()));
    r3.properties.insert("email".into(), Value::Null);
    assert!(k.remember(r3).is_ok());
}

// ── AC-05: UniquenessScope enforcement ──

fn meta_tenant(t: &str, tenant: &str) -> Metadata {
    Metadata {
        type_name: t.into(),
        tenant: Some(tenant.into()),
        schema_version: 1,
        tags: vec![],
    }
}

#[test]
fn t06zo_tenant_scoped_unique_allows_same_value_different_tenants() {
    let (k, _c) = mk();
    k.register_schema(Schema::new("User", 1).unique(&["email"], UniquenessScope::Tenant))
        .unwrap();

    // t1 owns email
    let mut r1 = RememberRequest::create(alice(), meta_tenant("User", "t1"));
    r1.properties
        .insert("email".into(), Value::Text("x@y.com".into()));
    assert!(k.remember(r1).is_ok());

    // t2 can use the same email — different tenant
    let mut r2 = RememberRequest::create(alice(), meta_tenant("User", "t2"));
    r2.properties
        .insert("email".into(), Value::Text("x@y.com".into()));
    assert!(k.remember(r2).is_ok());
}

#[test]
fn t06zp_tenant_scoped_unique_rejects_same_tenant() {
    let (k, _c) = mk();
    k.register_schema(Schema::new("User", 1).unique(&["email"], UniquenessScope::Tenant))
        .unwrap();

    let mut r1 = RememberRequest::create(alice(), meta_tenant("User", "t1"));
    r1.properties
        .insert("email".into(), Value::Text("x@y.com".into()));
    assert!(k.remember(r1).is_ok());

    // Same tenant + same email → rejected
    let mut r2 = RememberRequest::create(alice(), meta_tenant("User", "t1"));
    r2.properties
        .insert("email".into(), Value::Text("x@y.com".into()));
    let err = k.remember(r2).unwrap_err();
    assert!(matches!(err, KError::InvalidSchema(_)));
}

#[test]
fn t06zq_global_unique_rejects_across_types() {
    let (k, _c) = mk();
    k.register_schema(Schema::new("Alpha", 1).unique(&["code"], UniquenessScope::Global))
        .unwrap();
    k.register_schema(Schema::new("Beta", 1).unique(&["code"], UniquenessScope::Global))
        .unwrap();

    // Alpha owns code
    let mut r1 = RememberRequest::create(alice(), meta("Alpha"));
    r1.properties
        .insert("code".into(), Value::Text("GLOBAL-1".into()));
    assert!(k.remember(r1).is_ok());

    // Beta with same code → rejected (global scope crosses types)
    let mut r2 = RememberRequest::create(alice(), meta("Beta"));
    r2.properties
        .insert("code".into(), Value::Text("GLOBAL-1".into()));
    let err = k.remember(r2).unwrap_err();
    assert!(matches!(err, KError::InvalidSchema(_)));
}

// ── AC-22: schema migration validation ──

#[test]
fn t06zr_migration_detects_violations() {
    let (k, _c) = mk();
    // Register relaxed schema v1: no constraints on price
    k.register_schema(Schema::new("Item", 1).property("price", "Int"))
        .unwrap();
    let mut r1 = RememberRequest::create(alice(), meta("Item"));
    r1.properties.insert("price".into(), Value::Int(-5));
    assert!(k.remember(r1).is_ok());

    // Propose stricter schema v2: price >= 0 via check constraint
    let v2 = Schema::new("Item", 2).property("price", "Int").check(
        "price_non_negative",
        CheckExpression::Compare {
            op: CompareOp::Gte,
            left: Box::new(CheckExpression::Property("price".into())),
            right: Box::new(CheckExpression::Literal(Value::Int(0))),
        },
    );
    let violations = k.validate_schema_migration(&alice(), &v2).unwrap();
    assert!(!violations.is_empty());
    // Violation should carry the KOID
    assert!(violations.iter().any(|v| v.koid.is_some()));
}

#[test]
fn t06zs_migration_passes_clean_data() {
    let (k, _c) = mk();
    k.register_schema(Schema::new("Item", 1).property("price", "Int"))
        .unwrap();
    let mut r1 = RememberRequest::create(alice(), meta("Item"));
    r1.properties.insert("price".into(), Value::Int(42));
    assert!(k.remember(r1).is_ok());

    // v2 requires price >= 0 — existing data is fine
    let v2 = Schema::new("Item", 2).property("price", "Int").check(
        "price_non_negative",
        CheckExpression::Compare {
            op: CompareOp::Gte,
            left: Box::new(CheckExpression::Property("price".into())),
            right: Box::new(CheckExpression::Literal(Value::Int(0))),
        },
    );
    let violations = k.validate_schema_migration(&alice(), &v2).unwrap();
    assert!(violations.is_empty());
}

#[test]
fn t06zt_schema_bump_preserves_existing_knowledge_and_versions() {
    // EVO-003 slice: after a v1 -> v2 schema bump, existing knowledge stays
    // interpretable with its own version stamp, v2 writes coexist, and a
    // v1-stamped write is rejected deterministically (no silent coercion).
    let (k, _c) = mk();
    k.register_schema(Schema::new("Item", 1).property("price", "Int"))
        .unwrap();
    let mut r1 = RememberRequest::create(alice(), meta("Item"));
    r1.properties.insert("price".into(), Value::Int(42));
    let id1 = k.remember(r1).unwrap().koid;

    // migrate: v2 adds a check constraint; existing data is clean
    let v2 = Schema::new("Item", 2).property("price", "Int").check(
        "price_non_negative",
        CheckExpression::Compare {
            op: CompareOp::Gte,
            left: Box::new(CheckExpression::Property("price".into())),
            right: Box::new(CheckExpression::Literal(Value::Int(0))),
        },
    );
    assert!(k
        .validate_schema_migration(&alice(), &v2)
        .unwrap()
        .is_empty());
    k.register_schema(v2).unwrap();

    // semantics preserved: the v1 KO is still readable, still stamped v1
    let ko1 = k.get(alice(), &id1).unwrap();
    assert_eq!(ko1.metadata.schema_version, 1);
    assert_eq!(ko1.properties.get("price"), Some(&Value::Int(42)));

    // v2-stamped writes coexist alongside v1 data
    let mut r2 = RememberRequest::create(alice(), meta("Item"));
    r2.metadata.schema_version = 2;
    r2.properties.insert("price".into(), Value::Int(10));
    let id2 = k.remember(r2).unwrap().koid;
    assert_eq!(k.get(alice(), &id2).unwrap().metadata.schema_version, 2);
    assert_eq!(
        k.get(alice(), &id2).unwrap().properties.get("price"),
        Some(&Value::Int(10))
    );

    // a v1-stamped write against the active v2 schema fails deterministically
    let mut r3 = RememberRequest::create(alice(), meta("Item"));
    r3.properties.insert("price".into(), Value::Int(10));
    assert!(matches!(
        k.remember(r3).unwrap_err(),
        KError::InvalidSchema(_)
    ));
}

#[test]
fn t06zw_ontology_evolution_keeps_existing_knowledge_interpretable() {
    // ONT-004 slice: ontology enforcement is write-time only — replacing the
    // registry with a stricter version never breaks reads of existing KOs,
    // while new writes get the new rules.
    use std::collections::BTreeMap;
    let (k, _c) = mk();

    let classes = || {
        let mut c = BTreeMap::new();
        c.insert(
            "Person".into(),
            ClassDef {
                name: "Person".into(),
                parent: None,
                description: None,
                properties: Vec::new(),
                ..Default::default()
            },
        );
        c.insert(
            "Organization".into(),
            ClassDef {
                name: "Organization".into(),
                parent: None,
                description: None,
                properties: Vec::new(),
                ..Default::default()
            },
        );
        c
    };
    let works_at = |cardinality: Option<Cardinality>| {
        let mut r = BTreeMap::new();
        r.insert(
            ("worksAt".into(), Some("Person".into())),
            RelDef {
                name: "worksAt".into(),
                domain: Some("Person".into()),
                range: Some("Organization".into()),
                cardinality,
                max_count: None,
                ..Default::default()
            },
        );
        r
    };
    let ontology = |version: &str, rels: BTreeMap<RelKey, RelDef>| OntologyDef {
        namespace: "test".into(),
        version: version.into(),
        classes: classes(),
        relationships: rels,
        property_defs: BTreeMap::new(),
        mappings: vec![],
        ..Default::default()
    };

    // v1: worksAt unconstrained (many-to-one allowed)
    k.register_ontology(
        OntologyRegistry::new(ontology("1", works_at(None))).expect("valid ontology"),
    );
    let org = k
        .remember(RememberRequest::create(alice(), meta("Organization")))
        .unwrap();
    let mut p1 = RememberRequest::create(alice(), meta("Person"));
    p1.referential_policy = ReferentialPolicy::Enforced;
    p1.relationships.push(RelationshipRef {
        rel_type: "worksAt".into(),
        target: org.koid,
        direction: Direction::Outbound,
    });
    let pid = k.remember(p1).unwrap().koid;

    // evolve: v2 tightens worksAt to 1:1 (registry replaces v1)
    k.register_ontology(
        OntologyRegistry::new(ontology("2", works_at(Some(Cardinality::OneToOne))))
            .expect("valid ontology"),
    );

    // existing knowledge remains interpretable: still readable, unchanged
    let ko = k.get(alice(), &pid).unwrap();
    assert_eq!(ko.metadata.type_name, "Person");
    assert!(
        ko.relationships
            .iter()
            .any(|r| r.rel_type == "worksAt" && r.target == org.koid),
        "relationship written under v1 must survive the ontology bump"
    );

    // new writes are bound by the v2 rules: second Person -> worksAt -> Org
    // violates 1:1 cardinality
    let mut p2 = RememberRequest::create(alice(), meta("Person"));
    p2.referential_policy = ReferentialPolicy::Enforced;
    p2.relationships.push(RelationshipRef {
        rel_type: "worksAt".into(),
        target: org.koid,
        direction: Direction::Outbound,
    });
    assert!(
        k.remember(p2).is_err(),
        "v2 cardinality must bind new writes"
    );
}

// ── AC-17: provenance-required properties ──

#[test]
fn t06zu_provenance_required_rejects_missing_source() {
    let (k, _c) = mk();
    k.register_schema(Schema::new("Fact", 1).provenance_required_property("claim", "Text"))
        .unwrap();
    // No semantic source → rejected
    let mut r = RememberRequest::create(alice(), meta("Fact"));
    r.properties
        .insert("claim".into(), Value::Text("sky is blue".into()));
    let err = k.remember(r).unwrap_err();
    assert!(matches!(err, KError::InvalidSchema(_)));
}

#[test]
fn t06zv_provenance_required_accepts_sourced() {
    let (k, _c) = mk();
    k.register_schema(Schema::new("Fact", 1).provenance_required_property("claim", "Text"))
        .unwrap();
    let mut r = RememberRequest::create(alice(), meta("Fact"));
    r.properties
        .insert("claim".into(), Value::Text("sky is blue".into()));
    r.semantic = Some(SemanticBlock {
        embedding_model: None,
        embedding: None,
        confidence: None,
        source: Some("sec-filing".into()),
        summary: None,
    });
    assert!(k.remember(r).is_ok());
}

// ---------------------------------------------------------------------------
// Phase R8 — Security: authorisation hardening tests
// ---------------------------------------------------------------------------

#[test]
fn t27_non_owner_denied_without_acl_grant() {
    let k = mk().0;
    let alice = Subject::new("alice");
    let bob = Subject::new("bob");

    // Bob creates a document with no ACL — only the owner can access.
    let mut r = RememberRequest::create(bob, meta("Document"));
    r.properties
        .insert("title".into(), Value::Text("bob-private".into()));
    let created = k.remember(r).unwrap();

    // Alice (non-owner, no ACL grant) cannot read.
    assert!(
        k.get(&alice, &created.koid).is_err(),
        "non-owner without ACL grant must be denied"
    );
}

#[test]
fn t28_acl_read_allowed_delete_denied() {
    let k = mk().0;
    let alice = Subject::new("alice");
    let bob = Subject::new("bob");

    // Bob creates a document with an ACL granting Alice read-only.
    let mut r = RememberRequest::create(bob, meta("Document"));
    r.properties
        .insert("title".into(), Value::Text("bob-shared".into()));
    r.security = Some(SecurityDescriptor {
        owner: "bob".into(),
        acl: vec![AclEntry {
            principal: "alice".into(),
            action: Action::Read,
            effect: Effect::Allow,
        }],
        classification: None,
    });
    let created = k.remember(r).unwrap();

    // Alice can read (ACL allows).
    assert!(
        k.get(&alice, &created.koid).is_ok(),
        "ACL-granted read must work"
    );
    // But Alice cannot delete (no write/delete ACL entry).
    assert!(
        k.forget(&alice, &created.koid, ForgetMode::Tombstone, None, None)
            .is_err(),
        "delete without ACL grant must be denied"
    );
}

#[test]
fn t29_anonymous_and_unauthorised_access_denied() {
    let k = mk().0;
    let alice = Subject::new("alice");
    let mut r = RememberRequest::create(alice, meta("Document"));
    r.properties
        .insert("title".into(), Value::Text("needs-session".into()));
    let created = k.remember(r).unwrap();

    // Empty-name subject (unauthenticated) cannot read.
    assert!(
        k.get(Subject::new(""), &created.koid).is_err(),
        "anonymous read must be denied"
    );

    // Different user with no grant cannot read.
    assert!(
        k.get(Subject::new("eve"), &created.koid).is_err(),
        "unauthorised read must be denied"
    );
}

// ---------------------------------------------------------------------------
// Phase R9 — tenant isolation (scope-aware authorization)
// ---------------------------------------------------------------------------

fn acme() -> Subject {
    alice().in_tenant("acme")
}

#[test]
fn t30_tenant_scan_confines_to_tenant() {
    let k = mk().0;

    // Same type, two tenants.
    let mut r1 = RememberRequest::create(alice(), meta_tenant("fact", "acme"));
    r1.properties
        .insert("who".into(), Value::Text("acme".into()));
    k.remember(r1).unwrap();
    let mut r2 = RememberRequest::create(Subject::new("bob"), meta_tenant("fact", "beta"));
    r2.properties
        .insert("who".into(), Value::Text("beta".into()));
    k.remember(r2).unwrap();

    let acme_objs = k.scan_by_type(&acme(), "fact").unwrap();
    assert_eq!(acme_objs.len(), 1);
    assert_eq!(
        acme_objs[0].properties.get("who"),
        Some(&Value::Text("acme".into()))
    );

    let beta_objs = k
        .scan_by_type(&Subject::new("bob").in_tenant("beta"), "fact")
        .unwrap();
    assert_eq!(beta_objs.len(), 1);
    assert_eq!(
        beta_objs[0].properties.get("who"),
        Some(&Value::Text("beta".into()))
    );

    // Unscoped admin (pre-R9 behavior) sees both tenants.
    assert_eq!(
        k.scan_by_type(&Subject::with_roles("root", &["admin"]), "fact")
            .unwrap()
            .len(),
        2
    );
}

#[test]
fn t31_scoped_owner_still_confined_cross_tenant() {
    let k = mk().0;

    // alice creates an object inside beta's tenant.
    let mut r = RememberRequest::create(alice().in_tenant("beta"), meta_tenant("note", "beta"));
    r.properties
        .insert("t".into(), Value::Text("secret".into()));
    let ko = k.remember(r).unwrap();

    // alice scoped to acme is still the owner — but tenant confinement
    // is checked first, so the read and trace are denied.
    // out of scope it reads like an id never stored: no existence oracle
    let err = k.get(acme(), &ko.koid).unwrap_err();
    assert!(matches!(err, KError::NotFound(_)));
    assert!(k.trace(acme(), &ko.koid).is_err());

    // Same subject scoped to the matching tenant reads fine.
    assert!(k.get(alice().in_tenant("beta"), &ko.koid).is_ok());
}

#[test]
fn t32_scoped_subjects_cannot_read_untenanted_rows() {
    let k = mk().0;
    let ko = k
        .remember(RememberRequest::create(alice(), meta("fact")))
        .unwrap()
        .koid;
    // T-66 (POC-3 post-fix re-run Issue 2): strict isolation — a scoped
    // subject reads ONLY its own tenant's rows. An untenanted row is not
    // confined to that tenant, so it is not visible to scoped reads; the
    // pre-R9 admin global read is the only channel to shared rows.
    assert!(matches!(k.get(acme(), &ko), Err(KError::NotFound(_))));
    assert_eq!(k.scan_by_type(&acme(), "fact").unwrap().len(), 0);
}

// Admin is a role, never a name: a viewer whose name is "admin" (the bootstrap account, demoted)
// reads neither another tenant's rows nor rows its ACL does not grant it.
#[test]
fn a_subject_named_admin_without_the_role_is_not_an_admin() {
    let k = mk().0;
    let mut r = RememberRequest::create(alice(), meta_tenant("fact", "acme"));
    r.properties
        .insert("who".into(), Value::Text("scoped".into()));
    let scoped = k.remember(r).unwrap().koid;
    let shared = k
        .remember(RememberRequest::create(alice(), meta("fact")))
        .unwrap()
        .koid;
    let named = || KnowledgeContext::from(Subject::with_roles("admin", &["viewer"]));
    assert!(k.get(named(), &scoped).is_err(), "another tenant's row");
    assert!(k.get(named(), &shared).is_err(), "a row it was not granted");
    assert_eq!(
        k.scan_by_type(&Subject::with_roles("admin", &["viewer"]), "fact")
            .unwrap()
            .len(),
        0
    );
    // the role, under any name, still is
    let root = || KnowledgeContext::from(Subject::with_roles("ops", &["admin"]));
    assert!(k.get(root(), &scoped).is_ok() && k.get(root(), &shared).is_ok());
}

// T-55 (POC-3 P3-009 MEDIUM): a tenant-less subject's READ fails open —
// the R9 check only fired when BOTH sides carry a tenant, so an unscoped
// subject read every tenant's rows. Tenant-less reads are confined to
// shared (untenanted) rows; only an admin role reads unscoped across
// tenants. Ownership alone does not bypass.
#[test]
fn t33_unscoped_subject_sees_only_shared_rows() {
    let k = mk().0;

    // alice (unscoped) owns a tenant-scoped row and a shared row.
    let mut r = RememberRequest::create(alice(), meta_tenant("fact", "acme"));
    r.properties
        .insert("who".into(), Value::Text("scoped".into()));
    let scoped = k.remember(r).unwrap().koid;
    let shared = k
        .remember(RememberRequest::create(alice(), meta("fact")))
        .unwrap()
        .koid;

    // Unscoped READ sees only the shared row — even though alice owns both.
    let seen = k.scan_by_type(&alice(), "fact").unwrap();
    assert_eq!(
        seen.len(),
        1,
        "unscoped read must be confined to shared rows"
    );
    assert_eq!(seen[0].koid, shared);

    // Point read on the tenant-scoped row is denied outright.
    assert!(matches!(k.get(alice(), &scoped), Err(KError::NotFound(_))));

    // The scoped subject still reads its own row — the tenant pin is the
    // door; T-66: the shared row is NOT visible to the scoped read.
    assert!(k.get(acme(), &scoped).is_ok());
    assert_eq!(k.scan_by_type(&acme(), "fact").unwrap().len(), 1);

    // An unscoped admin keeps the pre-R9 global read (t30's shape).
    assert_eq!(
        k.scan_by_type(&Subject::with_roles("root", &["admin"]), "fact")
            .unwrap()
            .len(),
        2
    );
}

// §30/31 — multi-agent scenario: two agents share organization knowledge
// (untenanted + ACL grant) while agent-private memory stays confined.
#[test]
fn t34_agents_share_org_knowledge_keep_private_memory() {
    let k = mk().0;
    let support = alice().in_tenant("support");
    let sales = Subject::new("bob").in_tenant("sales");

    // Org knowledge: no tenant, owner alice, bob granted read.
    let mut org = RememberRequest::create(alice(), meta("org_policy"));
    org.security = Some(SecurityDescriptor {
        owner: "alice".into(),
        acl: vec![AclEntry {
            principal: "bob".into(),
            action: Action::Read,
            effect: Effect::Allow,
        }],
        classification: None,
    });
    org.properties
        .insert("policy".into(), Value::Text("SLA 4h".into()));
    let org_id = k.remember(org).unwrap().koid;

    // Agent-private memory, one KO per agent tenant.
    let mut a_priv = RememberRequest::create(alice(), meta_tenant("support_note", "support"));
    a_priv
        .properties
        .insert("t".into(), Value::Text("A secret".into()));
    let a_id = k.remember(a_priv).unwrap().koid;
    let mut b_priv =
        RememberRequest::create(Subject::new("bob"), meta_tenant("sales_note", "sales"));
    b_priv
        .properties
        .insert("t".into(), Value::Text("B secret".into()));
    let b_id = k.remember(b_priv).unwrap().koid;

    // T-66 (POC-3 post-fix re-run Issue 2, strict isolation): scoped
    // subjects read ONLY their own tenant's rows — the untenanted org KO
    // is invisible to both scoped agents regardless of ownership or grant.
    // Sharing remains for unscoped agents: alice reads it as owner, bob
    // reads it through the ACL grant.
    assert!(matches!(k.get(&support, &org_id), Err(KError::NotFound(_))));
    assert!(matches!(k.get(&sales, &org_id), Err(KError::NotFound(_))));
    assert_eq!(
        k.get(alice(), &org_id).unwrap().properties.get("policy"),
        Some(&Value::Text("SLA 4h".into()))
    );
    assert!(k.get(Subject::new("bob"), &org_id).is_ok());

    // Private memory stays confined: each agent sees only their own.
    assert!(k.get(&support, &a_id).is_ok());
    assert!(k.get(&sales, &b_id).is_ok());
    assert!(matches!(k.get(&sales, &a_id), Err(KError::NotFound(_))));
    assert!(matches!(k.get(&support, &b_id), Err(KError::NotFound(_))));
    assert!(matches!(
        k.remember(RememberRequest::update(
            sales.clone(),
            a_id,
            meta_tenant("support_note", "support")
        )),
        Err(KError::NotFound(_))
    ));

    // Scans: each agent's view = own tenant only; the untenanted org KO is
    // not in any scoped scan (T-66), and the unscoped owner still scans it.
    assert_eq!(k.scan_by_type(&support, "support_note").unwrap().len(), 1);
    assert_eq!(k.scan_by_type(&sales, "support_note").unwrap().len(), 0);
    assert_eq!(k.scan_by_type(&support, "sales_note").unwrap().len(), 0);
    assert_eq!(k.scan_by_type(&sales, "sales_note").unwrap().len(), 1);
    assert_eq!(k.scan_by_type(&support, "org_policy").unwrap().len(), 0);
    assert_eq!(k.scan_by_type(&sales, "org_policy").unwrap().len(), 0);
    assert_eq!(k.scan_by_type(&alice(), "org_policy").unwrap().len(), 1);
}

#[test]
fn t33_deleted_objects_absent_from_scan_by_type() {
    let k = mk().0;
    let ko = create_fact(&k, &alice(), "fact");
    assert_eq!(k.scan_by_type(&alice(), "fact").unwrap().len(), 1);
    drive_to(&k, &alice(), &ko, LifecycleState::Deleted);
    assert!(k.scan_by_type(&alice(), "fact").unwrap().is_empty());
}

#[test]
fn t34_type_index_backfill_on_open() {
    let (k1, store, clock) = mk_with_store();
    create_fact(&k1, &alice(), "fact");
    create_fact(&k1, &alice(), "note");
    drop(k1);

    // Simulate a pre-R9 database: wipe the type index and its marker.
    let mut batch = WriteBatch::new();
    for (key, _v) in store.scan(b"type/").unwrap() {
        batch.del(key);
    }
    batch.del(b"meta/type_index".to_vec());
    store.write_batch(&batch).unwrap();

    let k2 = Kernel::open(store, clock, 0xC0FFEE).unwrap();
    // Backfill rebuilt the index from heads — both types scannable again.
    assert_eq!(k2.scan_by_type(&alice(), "fact").unwrap().len(), 1);
    assert_eq!(k2.scan_by_type(&alice(), "note").unwrap().len(), 1);
}

#[test]
fn t35_find_similar_respects_tenant_scope() {
    let k = mk().0;

    let acme_ko = {
        let mut req = RememberRequest::create(alice(), meta_tenant("note", "acme"));
        req.properties
            .insert("body".into(), Value::Text("acme-secret".into()));
        req.semantic = Some(SemanticBlock {
            embedding_model: Some("test-model".into()),
            embedding: Some(vec![1.0, 0.0]),
            confidence: None,
            source: None,
            summary: None,
        });
        k.remember(req).unwrap().koid
    };
    {
        let mut req = RememberRequest::create(Subject::new("bob"), meta_tenant("note", "beta"));
        req.properties
            .insert("body".into(), Value::Text("beta-secret".into()));
        req.semantic = Some(SemanticBlock {
            embedding_model: Some("test-model".into()),
            embedding: Some(vec![1.0, 0.0]),
            confidence: None,
            source: None,
            summary: None,
        });
        k.remember(req).unwrap();
    }

    let res = k
        .find_similar(SimilarityQuery {
            context: acme().into(),
            filter: None,
            text: None,
            vector: Some(vec![1.0, 0.0]),
            embedding_model: None,
            k: 10,
            fusion: Fusion::VectorOnly,
        })
        .unwrap();
    assert_eq!(
        res.len(),
        1,
        "beta's object must not leak into acme's recall"
    );
    assert_eq!(res[0].ko.koid, acme_ko);
}

// ── EVO-003: apply/migrate op + wire format versioning ──

#[test]
fn t06zx_apply_migration_renames_property_and_bumps_version() {
    let (k, _c) = mk();
    k.register_schema(Schema::new("Item", 1).required_property("name", "Text"))
        .unwrap();
    let mut r1 = RememberRequest::create(alice(), meta("Item"));
    r1.properties
        .insert("name".into(), Value::Text("sword".into()));
    let id1 = k.remember(r1).unwrap().koid;

    let mig = SchemaMigration {
        schema: Schema::new("Item", 2).required_property("label", "Text"),
        transforms: vec![PropertyTransform::Rename {
            from: "name".into(),
            to: "label".into(),
        }],
    };
    let report = k.apply_schema_migration(&alice(), &mig).unwrap();
    assert_eq!(report.scanned, 1);
    assert_eq!(report.migrated, 1);
    assert_eq!(report.already_at_target, 0);

    let ko = k.get(alice(), &id1).unwrap();
    assert_eq!(ko.metadata.schema_version, 2);
    assert_eq!(
        ko.properties.get("label"),
        Some(&Value::Text("sword".into()))
    );
    assert!(!ko.properties.contains_key("name"));
}

#[test]
fn t06zy_apply_migration_set_default_fills_existing() {
    let (k, _c) = mk();
    k.register_schema(Schema::new("Item", 1).required_property("name", "Text"))
        .unwrap();
    let mut r1 = RememberRequest::create(alice(), meta("Item"));
    r1.properties.insert("name".into(), Value::Text("a".into()));
    let id1 = k.remember(r1).unwrap().koid;
    let mut r2 = RememberRequest::create(alice(), meta("Item"));
    r2.properties.insert("name".into(), Value::Text("b".into()));
    r2.properties
        .insert("grade".into(), Value::Text("premium".into()));
    let id2 = k.remember(r2).unwrap().koid;

    let mig = SchemaMigration {
        schema: Schema::new("Item", 2)
            .required_property("name", "Text")
            .required_property("grade", "Text"),
        transforms: vec![PropertyTransform::SetDefault {
            property: "grade".into(),
            value: Value::Text("standard".into()),
        }],
    };
    let report = k.apply_schema_migration(&alice(), &mig).unwrap();
    assert_eq!(report.migrated, 2);

    let ko1 = k.get(alice(), &id1).unwrap();
    assert_eq!(ko1.metadata.schema_version, 2);
    assert_eq!(
        ko1.properties.get("grade"),
        Some(&Value::Text("standard".into()))
    );
    // existing value untouched
    let ko2 = k.get(alice(), &id2).unwrap();
    assert_eq!(
        ko2.properties.get("grade"),
        Some(&Value::Text("premium".into()))
    );
}

#[test]
fn t06zz_apply_migration_is_idempotent() {
    let (k, _c) = mk();
    k.register_schema(Schema::new("Item", 1).required_property("name", "Text"))
        .unwrap();
    let mut r1 = RememberRequest::create(alice(), meta("Item"));
    r1.properties
        .insert("name".into(), Value::Text("sword".into()));
    let id1 = k.remember(r1).unwrap().koid;

    let mig = SchemaMigration {
        schema: Schema::new("Item", 2).required_property("label", "Text"),
        transforms: vec![PropertyTransform::Rename {
            from: "name".into(),
            to: "label".into(),
        }],
    };
    assert_eq!(
        k.apply_schema_migration(&alice(), &mig).unwrap().migrated,
        1
    );
    let v_after_first = k.get(alice(), &id1).unwrap().version;

    // re-apply the identical migration: pure no-op, no version churn
    let report = k.apply_schema_migration(&alice(), &mig).unwrap();
    assert_eq!(report.scanned, 1);
    assert_eq!(report.migrated, 0);
    assert_eq!(report.already_at_target, 1);
    let ko = k.get(alice(), &id1).unwrap();
    assert_eq!(ko.version, v_after_first);
    assert_eq!(
        ko.properties.get("label"),
        Some(&Value::Text("sword".into()))
    );
}

#[test]
fn t06zza_apply_migration_rejects_unauthorized_targets() {
    let (k, _c) = mk();
    k.register_schema(Schema::new("Item", 1).required_property("name", "Text"))
        .unwrap();
    let mut r1 = RememberRequest::create(alice(), meta("Item"));
    r1.properties
        .insert("name".into(), Value::Text("alices".into()));
    k.remember(r1).unwrap();
    let mut r2 = RememberRequest::create(Subject::new("bob"), meta("Item"));
    r2.properties
        .insert("name".into(), Value::Text("bobs".into()));
    k.remember(r2).unwrap();

    let mig = SchemaMigration {
        schema: Schema::new("Item", 2)
            .required_property("name", "Text")
            .property("grade", "Text"),
        transforms: vec![],
    };
    // fail-closed: alice cannot migrate bob's KO -> whole op denied
    assert!(matches!(
        k.apply_schema_migration(&alice(), &mig).unwrap_err(),
        KError::AccessDenied { .. }
    ));
    // schema rolled back: a v1-stamped write still validates
    let mut r3 = RememberRequest::create(alice(), meta("Item"));
    r3.properties.insert("name".into(), Value::Text("c".into()));
    assert!(k.remember(r3).is_ok());
}

#[test]
fn t06zzb_apply_migration_fails_clean_on_violation() {
    let (k, _c) = mk();
    k.register_schema(Schema::new("Item", 1).property("price", "Int"))
        .unwrap();
    let mut r1 = RememberRequest::create(alice(), meta("Item"));
    r1.properties.insert("price".into(), Value::Int(-5));
    let id1 = k.remember(r1).unwrap().koid;

    // v2 adds a check the existing data violates
    let mig = SchemaMigration {
        schema: Schema::new("Item", 2).property("price", "Int").check(
            "price_non_negative",
            CheckExpression::Compare {
                op: CompareOp::Gte,
                left: Box::new(CheckExpression::Property("price".into())),
                right: Box::new(CheckExpression::Literal(Value::Int(0))),
            },
        ),
        transforms: vec![],
    };
    assert!(k.apply_schema_migration(&alice(), &mig).is_err());
    // nothing changed: KO still v1-stamped at its original version
    let ko = k.get(alice(), &id1).unwrap();
    assert_eq!(ko.metadata.schema_version, 1);
    assert_eq!(ko.version, 1);
    // schema NOT registered: v1-stamped writes still validate
    let mut r2 = RememberRequest::create(alice(), meta("Item"));
    r2.properties.insert("price".into(), Value::Int(7));
    assert!(k.remember(r2).is_ok());
}

#[test]
fn t06zzc_apply_migration_rename_source_missing_fails() {
    let (k, _c) = mk();
    k.register_schema(Schema::new("Item", 1).required_property("name", "Text"))
        .unwrap();
    let mut r1 = RememberRequest::create(alice(), meta("Item"));
    r1.properties
        .insert("name".into(), Value::Text("sword".into()));
    let id1 = k.remember(r1).unwrap().koid;

    let mig = SchemaMigration {
        schema: Schema::new("Item", 2).required_property("label", "Text"),
        transforms: vec![PropertyTransform::Rename {
            from: "nickname".into(), // does not exist on the KO
            to: "label".into(),
        }],
    };
    assert!(matches!(
        k.apply_schema_migration(&alice(), &mig).unwrap_err(),
        KError::InvalidObject(_)
    ));
    let ko = k.get(alice(), &id1).unwrap();
    assert_eq!(ko.metadata.schema_version, 1);
}

#[test]
fn t06zzd_apply_migration_enforces_version_gate() {
    // non-sequential version jump is rejected
    let (k, _c) = mk();
    k.register_schema(Schema::new("Item", 1)).unwrap();
    let mig = SchemaMigration {
        schema: Schema::new("Item", 3),
        transforms: vec![],
    };
    assert!(matches!(
        k.apply_schema_migration(&alice(), &mig).unwrap_err(),
        KError::InvalidSchema(_)
    ));

    // no registered schema at all is rejected
    let (k2, _c2) = mk();
    let mig2 = SchemaMigration {
        schema: Schema::new("Fresh", 2),
        transforms: vec![],
    };
    assert!(matches!(
        k2.apply_schema_migration(&alice(), &mig2).unwrap_err(),
        KError::InvalidSchema(_)
    ));
}

#[test]
fn t06zze_legacy_object_bytes_remain_readable() {
    // EVO-003 wire slice: stores written before the wire envelope existed
    // (legacy unversioned bytes) must stay readable forever.
    let (k, store, clock) = mk_with_store();
    let mut r1 = RememberRequest::create(alice(), meta("Item"));
    r1.properties
        .insert("name".into(), Value::Text("old".into()));
    let id1 = k.remember(r1).unwrap().koid;
    let ko1 = k.get(alice(), &id1).unwrap();

    // rewrite the stored object version with LEGACY (unversioned) bytes
    let legacy = codec::encode_ko(&ko1);
    let mut batch = WriteBatch::new();
    batch.put(obj_store_key(&id1, ko1.commit_ts), legacy);
    store.write_batch(&batch).unwrap();

    // a fresh kernel over the same store still decodes the legacy bytes
    drop(k);
    let k2 = Kernel::open(store, clock, 0xC0FFEE).unwrap();
    let ko2 = k2.get(alice(), &id1).unwrap();
    assert_eq!(ko2.koid, id1);
    assert_eq!(ko2.properties.get("name"), Some(&Value::Text("old".into())));
}

#[test]
fn t06zzf_stored_object_bytes_use_wire_envelope() {
    let (k, store, _c) = mk_with_store();
    let mut r1 = RememberRequest::create(alice(), meta("Item"));
    r1.properties
        .insert("name".into(), Value::Text("new".into()));
    let id1 = k.remember(r1).unwrap().koid;
    let ko1 = k.get(alice(), &id1).unwrap();

    let raw = store
        .get(&obj_store_key(&id1, ko1.commit_ts))
        .unwrap()
        .unwrap();
    assert_eq!(&raw[..8], codec::WIRE_HEADER_V1);
    assert!(codec::decode_ko_wire(&raw).is_ok());
}

// ---------------------------------------------------------------------------
// G13 / RET-CHAT-001: declarative retention — automatic expiry by policy
// ---------------------------------------------------------------------------

fn match_object_koids(k: &Kernel, query: &str) -> Vec<KOID> {
    let plan = aikoql_compiler::parser::compile_with_subject(query, "alice").unwrap();
    match aikoql_runtime::Interpreter::execute(k, &plan).unwrap() {
        aikoql_runtime::RowSet::Objects(kos) => kos.into_iter().map(|ko| ko.koid).collect(),
        other => panic!("expected object rowset, got {other:?}"),
    }
}

#[test]
fn t_ret1_retention_stamps_horizon_and_expires_retrieval() {
    let (k, clock) = mk();
    let mut req = RememberRequest::create(alice(), meta("temp_note"));
    req.properties
        .insert("v".into(), Value::Text("ephemeral".into()));
    let r = k.remember_retained(req, 5_000).unwrap();

    // kernel-stamped horizon: now (10_000) + retention_ms
    let head = k.get(alice(), &r.koid).unwrap();
    assert_eq!(
        head.extensions.get(KnowledgeObject::EXT_VALID_TO),
        Some(&Value::Int(15_000))
    );

    // live at default time: relational scan and similarity recall
    assert_eq!(
        match_object_koids(&k, "MATCH temp_note RETURN *"),
        vec![r.koid]
    );
    assert_eq!(
        k.find_similar(SimilarityQuery {
            context: alice().into(),
            filter: None,
            text: Some("ephemeral".into()),
            vector: None,
            embedding_model: None,
            k: 5,
            fusion: Fusion::TextOnly,
        })
        .unwrap()
        .len(),
        1
    );

    // past the horizon: default-time retrieval drops it everywhere
    clock.tick(5_001);
    assert!(match_object_koids(&k, "MATCH temp_note RETURN *").is_empty());
    assert!(k
        .find_similar(SimilarityQuery {
            context: alice().into(),
            filter: None,
            text: Some("ephemeral".into()),
            vector: None,
            embedding_model: None,
            k: 5,
            fusion: Fusion::TextOnly,
        })
        .unwrap()
        .is_empty());

    // historical evidence survives (RET-CHAT-003): get + AS_OF
    assert!(k.get(alice(), &r.koid).is_ok());
    assert_eq!(
        match_object_koids(&k, "MATCH temp_note AS_OF 12000 RETURN *"),
        vec![r.koid]
    );
}

#[test]
fn t_ret2_retention_overflow_is_rejected() {
    let (k, _c) = mk();
    let req = RememberRequest::create(alice(), meta("temp_note"));
    assert!(matches!(
        k.remember_retained(req, u64::MAX).unwrap_err(),
        KError::InvalidObject(_)
    ));
}

#[test]
fn t_ret3_retention_update_refreshes_horizon() {
    let (k, clock) = mk();
    let mut req = RememberRequest::create(alice(), meta("temp_note"));
    req.properties.insert("v".into(), Value::Text("one".into()));
    let r = k.remember_retained(req, 5_000).unwrap();
    clock.tick(4_000);

    let mut up = RememberRequest::update(alice(), r.koid, meta("temp_note"));
    up.properties.insert("v".into(), Value::Text("two".into()));
    let r2 = k.remember_retained(up, 5_000).unwrap();

    // horizon re-stamped from the new now (14_000), not carried forward
    let head = k.get(alice(), &r.koid).unwrap();
    assert_eq!(
        head.extensions.get(KnowledgeObject::EXT_VALID_TO),
        Some(&Value::Int(19_000))
    );
    assert_eq!(r2.version, 2);

    // still live inside the refreshed horizon, gone beyond it
    assert_eq!(
        match_object_koids(&k, "MATCH temp_note RETURN *"),
        vec![r.koid]
    );
    clock.tick(6_000);
    assert!(match_object_koids(&k, "MATCH temp_note RETURN *").is_empty());
}

#[test]
fn t_ret4_retention_never_inverts_valid_interval() {
    let (k, _c) = mk();
    let mut req = RememberRequest::create(alice(), meta("temp_note"));
    req.extensions
        .insert(KnowledgeObject::EXT_VALID_FROM.into(), Value::Int(16_000));
    assert!(matches!(
        k.remember_retained(req, 5_000).unwrap_err(),
        KError::InvalidObject(_)
    ));
}

#[test]
fn t_ret5_zero_retention_expires_immediately_but_stays_in_lineage() {
    let (k, _c) = mk();
    let mut req = RememberRequest::create(alice(), meta("temp_note"));
    req.properties
        .insert("v".into(), Value::Text("gone".into()));
    let r = k.remember_retained(req, 0).unwrap();

    // zero-duration interval: valid nowhere at default time
    assert!(match_object_koids(&k, "MATCH temp_note RETURN *").is_empty());

    // but the knowledge is not erased — lineage and audit keep it
    assert_eq!(k.get(alice(), &r.koid).unwrap().koid, r.koid);
    assert_eq!(k.trace(alice(), &r.koid).unwrap().versions.len(), 1);
}

// ---------------------------------------------------------------------------
// QL-006: provenance filter (SOURCE clause) — end to end
// ---------------------------------------------------------------------------

#[test]
fn t_ql6_source_filters_by_evidence_artifact() {
    let (k, _c) = mk();
    // Evidence minted through derive(): remember() rejects EXT_EVIDENCE as
    // kernel-managed (P0-1 — callers cannot forge a provenance trail).
    let mut d1 = DeriveRequest::new(alice(), "fact");
    d1.properties.insert("v".into(), Value::Int(1));
    d1.evidence = vec![Evidence::new(
        "sec-filing.pdf",
        EvidenceMethod::DocExtraction,
    )];
    let koid1 = k.derive(d1).unwrap().koid;

    let mut d2 = DeriveRequest::new(alice(), "fact");
    d2.properties.insert("v".into(), Value::Int(2));
    d2.evidence = vec![Evidence::new(
        "meeting-notes.md",
        EvidenceMethod::DocExtraction,
    )];
    let koid2 = k.derive(d2).unwrap().koid;

    // SOURCE retains exactly the KOs whose evidence trail names the artifact.
    assert_eq!(
        match_object_koids(&k, r#"MATCH fact SOURCE "sec-filing.pdf" RETURN *"#),
        vec![koid1]
    );
    assert_eq!(
        match_object_koids(&k, r#"MATCH fact SOURCE "meeting-notes.md" RETURN *"#),
        vec![koid2]
    );
    // Exact match only — a prefix is not a hit.
    assert!(match_object_koids(&k, r#"MATCH fact SOURCE "sec-filing" RETURN *"#).is_empty());
    // No matching artifact → empty, not an error.
    assert!(match_object_koids(&k, r#"MATCH fact SOURCE "nope.md" RETURN *"#).is_empty());
    // Unfiltered matches see both.
    assert_eq!(match_object_koids(&k, "MATCH fact RETURN *").len(), 2);
}

// ---------------------------------------------------------------------------
// EXE-006: LIMIT/OFFSET pagination — end to end
// ---------------------------------------------------------------------------

#[test]
fn t_exe6_limit_offset_paginates_without_duplicates_or_skips() {
    let (k, _c) = mk();
    for v in 0..5 {
        let mut req = RememberRequest::create(alice(), meta("fact"));
        req.properties.insert("v".into(), Value::Int(v));
        k.remember(req).unwrap();
    }

    let vals = |query: &str| -> Vec<i64> {
        let plan = aikoql_compiler::parser::compile_with_subject(query, "alice").unwrap();
        match aikoql_runtime::Interpreter::execute(&k, &plan).unwrap() {
            aikoql_runtime::RowSet::Objects(kos) => kos
                .into_iter()
                .map(|ko| match ko.properties.get("v") {
                    Some(Value::Int(v)) => *v,
                    other => panic!("unexpected row: {:?}", other),
                })
                .collect(),
            other => panic!("expected object rowset, got {other:?}"),
        }
    };

    let full = vals("MATCH fact RETURN *");
    assert_eq!(full.len(), 5, "unpaged sees all five facts");

    // Same order as unpaged, no duplicates, no skips: pages of 2.
    let p1 = vals("MATCH fact LIMIT 2 RETURN *");
    let p2 = vals("MATCH fact LIMIT 2 OFFSET 2 RETURN *");
    let p3 = vals("MATCH fact LIMIT 2 OFFSET 4 RETURN *");
    assert_eq!(p1, full[..2], "page 1 is the unpaged prefix");
    assert_eq!(p2, full[2..4], "page 2 continues without overlap");
    assert_eq!(p3, full[4..], "last page is the partial tail");
    let mut union = p1.clone();
    union.extend(p2.iter().chain(p3.iter()));
    assert_eq!(union, full, "pages union == full result, same order");

    // Boundary behavior.
    assert!(vals("MATCH fact LIMIT 0 RETURN *").is_empty());
    assert!(vals("MATCH fact LIMIT 5 OFFSET 5 RETURN *").is_empty());
    assert_eq!(
        vals("MATCH fact LIMIT 5 OFFSET 3 RETURN *"),
        full[3..],
        "offset into the middle"
    );
}

// ---------------------------------------------------------------------------
// §11 Class-B async jobs (P3-M7, MRFC-0011 §6.10-6.13, §7, §8, §10.2)
// ---------------------------------------------------------------------------

/// §10.2: admission emits an Audit KE in the hash-chained journal; the job
/// completes without touching the journal again (Class B stays out of the
/// committed stream until approval — §7).
#[test]
fn t11_class_b_admission_is_audited_and_out_of_the_class_a_stream() {
    let (k, _c) = mk();
    let mut req = RememberRequest::create(alice(), meta("sensor"));
    req.properties
        .insert("zone".into(), Value::Text("a".into()));
    k.remember(req).unwrap();
    let seq_before = k.journal_head().unwrap().0;

    let job = k
        .reason(
            &alice(),
            "sensor",
            [("zone".into(), Value::Text("a".into()))]
                .into_iter()
                .collect(),
        )
        .unwrap();
    let (seq_after_admit, _) = k.journal_head().unwrap();
    assert_eq!(
        seq_after_admit,
        seq_before + 1,
        "admission is exactly one audit KE"
    );

    // Wait for completion (bounded poll — the wait itself never journals).
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        if k.job_status(job.job_id).unwrap() == JobStatus::Completed {
            break;
        }
        assert!(std::time::Instant::now() < deadline, "job never completed");
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    assert_eq!(
        k.journal_head().unwrap().0,
        seq_after_admit,
        "job completion must not touch the Class-A journal"
    );
    assert_eq!(k.job_result(job.job_id).unwrap().len(), 1);

    // Approval is the §7 bridge: one committed claim, provable chain. The
    // claim commits under the kernel's admin context, so it is read back as
    // an admin (alice, a role-less subject, cannot read it — expected).
    let approved = k.approve_job(job.job_id).unwrap();
    assert_eq!(approved.len(), 1);
    assert!(
        k.prove(Subject::with_roles("root", &["admin"]), &approved[0].koid)
            .unwrap()
            .chain_valid,
        "the approved claim links into the hash-chained stream"
    );
}

/// §6.10 + the epistemic transition: claims commit as origin=Reason,
/// epistemic=Inferred — the kernel-stamped status for that origin, never
/// caller-supplied (KERNEL_MANAGED_EXTENSIONS).
#[test]
fn t11_approval_commits_reason_claims_as_inferred() {
    let (k, _c) = mk();
    let mut req = RememberRequest::create(alice(), meta("sensor"));
    req.properties
        .insert("zone".into(), Value::Text("a".into()));
    k.remember(req).unwrap();

    let job = k
        .reason(
            &alice(),
            "sensor",
            [("zone".into(), Value::Text("a".into()))]
                .into_iter()
                .collect(),
        )
        .unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        if k.job_status(job.job_id).unwrap() == JobStatus::Completed {
            break;
        }
        assert!(std::time::Instant::now() < deadline);
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    k.approve_job(job.job_id).unwrap();

    // The claim commits under the kernel's admin context — read as an admin.
    let claims = k
        .scan_by_type(&Subject::with_roles("root", &["admin"]), "sensor-claim")
        .unwrap();
    assert_eq!(claims.len(), 1);
    let c = &claims[0];
    assert_eq!(c.lifecycle.origin, Origin::Reason);
    assert_eq!(c.epistemic_status(), EpistemicStatus::Inferred);
    assert!(
        c.properties.contains_key("reasoned_from"),
        "provenance back to the premise"
    );
}

/// AK-7: an erase removes the record from every type index it was ever in: a record re-typed
/// before the erase keeps no entry under its old type (the writers keep old-type entries, and a
/// rebuild keeps one for every type a kept version had).
#[test]
fn t10l_an_erase_removes_every_type_index_entry_of_a_retyped_record() {
    let (k, _c) = mk();
    let x = create_fact(&k, &alice(), "fact");
    k.remember(RememberRequest::update(alice(), x, meta("note")))
        .unwrap();
    assert!(k.type_koids("fact").unwrap().contains(&x));
    erase(&k, &x);
    for ty in ["fact", "note"] {
        assert!(
            !k.type_koids(ty).unwrap().contains(&x),
            "the erased record is still in the {ty} index"
        );
    }
}
