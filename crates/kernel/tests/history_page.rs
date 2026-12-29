//! P1-7A (LLD §4A) — opaque, snapshot-bound, principal-scoped general history pagination tests.

use aikoql_kernel::knowledge::kom::{Metadata, Value};
use aikoql_kernel::storage::store::MemoryEngine;
use aikoql_kernel::transaction::kernel::{
    HistoryPageRequest, Kernel, KnowledgeContext, ManualClock, RememberRequest, Subject,
};
use aikoql_kernel::*;
use std::sync::Arc;

fn meta() -> Metadata {
    Metadata {
        type_name: "case:record".into(),
        tenant: None,
        schema_version: 1,
        tags: vec![],
    }
}

fn write_ver(k: &Kernel, subj: &Subject, koid: Option<KOID>, expected: u64, v: i64) -> KOID {
    let mut req = match koid {
        None => RememberRequest::create(KnowledgeContext::new(subj.clone()), meta()),
        Some(id) => {
            let mut r = RememberRequest::create(KnowledgeContext::new(subj.clone()), meta());
            r.koid = Some(id);
            r.expected_version = Some(expected);
            r
        }
    };
    req.properties.insert("rev".into(), Value::Int(v));
    k.remember(req).unwrap().koid
}

#[test]
fn history_page_matches_full_history_and_enforces_snapshot_isolation() {
    let clock = Arc::new(ManualClock::new(10_000));
    let k = Kernel::open(Arc::new(MemoryEngine::new()), clock.clone(), 0x7A01).unwrap();
    let alice = Subject::new("alice");
    let bob = Subject::new("bob");

    let id = write_ver(&k, &alice, None, 0, 1);
    for v in 2..=5 {
        clock.set(10_000 + v as u64 * 10);
        write_ver(&k, &alice, Some(id), (v - 1) as u64, v);
    }
    let full = k.history(alice.clone(), &id).unwrap();
    assert_eq!(full.len(), 5);

    // Page 1 (limit = 2) -> revisions 1, 2
    let p1 = k
        .history_page(
            alice.clone(),
            HistoryPageRequest {
                koid: id,
                limit: Some(2),
                cursor: None,
            },
        )
        .unwrap();
    assert_eq!(p1.versions.len(), 2);
    let c1 = p1.next_cursor.clone().expect("must have next_cursor");
    assert_eq!(c1.len(), 64, "256-bit hex handle expected");

    // Concurrent write (rev 6) must NOT appear in the pinned snapshot continuation.
    clock.set(10_500);
    write_ver(&k, &alice, Some(id), 5, 6);

    // Wrong principal reusing alice's cursor must receive the generic error.
    let err_user = k
        .history_page(
            bob.clone(),
            HistoryPageRequest {
                koid: id,
                limit: Some(2),
                cursor: Some(c1.clone()),
            },
        )
        .expect_err("foreign principal must be rejected");
    assert!(
        matches!(err_user, KError::InvalidQuery(ref m) if m == "invalid or expired history cursor")
    );

    // Wrong KOID reusing alice's cursor must receive the same generic error.
    let other_id = write_ver(&k, &alice, None, 0, 99);
    let err_koid = k
        .history_page(
            alice.clone(),
            HistoryPageRequest {
                koid: other_id,
                limit: Some(2),
                cursor: Some(c1.clone()),
            },
        )
        .expect_err("substituted koid must be rejected");
    assert!(
        matches!(err_koid, KError::InvalidQuery(ref m) if m == "invalid or expired history cursor")
    );

    // Page 2 -> revisions 3, 4; retry must be idempotent.
    let p2 = k
        .history_page(
            alice.clone(),
            HistoryPageRequest {
                koid: id,
                limit: Some(2),
                cursor: Some(c1.clone()),
            },
        )
        .unwrap();
    let p2_retry = k
        .history_page(
            alice.clone(),
            HistoryPageRequest {
                koid: id,
                limit: Some(2),
                cursor: Some(c1.clone()),
            },
        )
        .unwrap();
    assert_eq!(p2.versions.len(), 2);
    assert_eq!(p2.versions[0].0, p2_retry.versions[0].0);
    assert_eq!(p2.versions[1].0, p2_retry.versions[1].0);
    let c2 = p2.next_cursor.expect("must have next_cursor for rev 5");

    // Page 3 -> revision 5 only (rev 6 excluded by snapshot), next_cursor = None.
    let p3 = k
        .history_page(
            alice.clone(),
            HistoryPageRequest {
                koid: id,
                limit: Some(2),
                cursor: Some(c2.clone()),
            },
        )
        .unwrap();
    assert_eq!(p3.versions.len(), 1);
    assert!(
        p3.next_cursor.is_none(),
        "no more visible revisions in snapshot"
    );

    let mut combined = Vec::new();
    combined.extend(p1.versions.iter().map(|(ts, ko)| (*ts, ko.version)));
    combined.extend(p2.versions.iter().map(|(ts, ko)| (*ts, ko.version)));
    combined.extend(p3.versions.iter().map(|(ts, ko)| (*ts, ko.version)));
    let expected: Vec<(u64, u64)> = full.iter().map(|(ts, ko)| (*ts, ko.version)).collect();
    assert_eq!(combined, expected);

    // Expired cursor (> 5 min TTL) must fail with the same generic error.
    clock.set(10_500 + 5 * 60 * 1_000 + 1);
    let err_exp = k
        .history_page(
            alice.clone(),
            HistoryPageRequest {
                koid: id,
                limit: Some(2),
                cursor: Some(c2),
            },
        )
        .expect_err("expired cursor must be rejected");
    assert!(
        matches!(err_exp, KError::InvalidQuery(ref m) if m == "invalid or expired history cursor")
    );

    // Limit validation.
    assert!(k
        .history_page(
            alice.clone(),
            HistoryPageRequest {
                koid: id,
                limit: Some(0),
                cursor: None,
            },
        )
        .is_err());
    assert!(k
        .history_page(
            alice,
            HistoryPageRequest {
                koid: id,
                limit: Some(101),
                cursor: None,
            },
        )
        .is_err());
}

#[test]
fn history_page_ttl_is_absolute_and_never_renewed_by_intermediate_pages() {
    let clock = Arc::new(ManualClock::new(10_000));
    let k = Kernel::open(Arc::new(MemoryEngine::new()), clock.clone(), 0x7A02).unwrap();
    let alice = Subject::new("alice");
    let id = write_ver(&k, &alice, None, 0, 1);
    for v in 2..=6 {
        clock.set(10_000 + v as u64);
        write_ver(&k, &alice, Some(id), (v - 1) as u64, v);
    }

    clock.set(20_000); // original expiry = 20_000 + 300_000 = 320_000
    let p1 = k
        .history_page(
            alice.clone(),
            HistoryPageRequest {
                koid: id,
                limit: Some(2),
                cursor: None,
            },
        )
        .unwrap();
    let c1 = p1.next_cursor.unwrap();

    // Advance 4 minutes (still valid) and request page 2; must NOT extend TTL to 560_000.
    clock.set(260_000);
    let p2 = k
        .history_page(
            alice.clone(),
            HistoryPageRequest {
                koid: id,
                limit: Some(2),
                cursor: Some(c1),
            },
        )
        .unwrap();
    let c2 = p2.next_cursor.unwrap();

    // Advance past ORIGINAL deadline (320_001) — only 1 minute after page 2.
    clock.set(320_001);
    let err = k
        .history_page(
            alice,
            HistoryPageRequest {
                koid: id,
                limit: Some(2),
                cursor: Some(c2),
            },
        )
        .expect_err("cursor chain must expire at original TTL");
    assert!(matches!(err, KError::InvalidQuery(ref m) if m == "invalid or expired history cursor"));
}

#[test]
fn history_page_reauthorizes_current_head_after_acl_revocation() {
    let clock = Arc::new(ManualClock::new(10_000));
    let k = Kernel::open(Arc::new(MemoryEngine::new()), clock.clone(), 0x7A03).unwrap();
    let alice = Subject::new("alice");
    let bob = Subject::new("bob");

    let mut req = RememberRequest::create(KnowledgeContext::new(alice.clone()), meta());
    req.security = Some(SecurityDescriptor {
        owner: "alice".into(),
        acl: vec![AclEntry {
            principal: "bob".into(),
            action: Action::Read,
            effect: Effect::Allow,
        }],
        classification: None,
    });
    let id = k.remember(req).unwrap().koid;
    clock.set(10_010);
    let mut u2 = RememberRequest::create(KnowledgeContext::new(alice.clone()), meta());
    u2.koid = Some(id);
    u2.expected_version = Some(1);
    u2.security = Some(SecurityDescriptor {
        owner: "alice".into(),
        acl: vec![AclEntry {
            principal: "bob".into(),
            action: Action::Read,
            effect: Effect::Allow,
        }],
        classification: None,
    });
    k.remember(u2).unwrap();

    // Bob starts pagination while granted Read.
    let p1 = k
        .history_page(
            bob.clone(),
            HistoryPageRequest {
                koid: id,
                limit: Some(1),
                cursor: None,
            },
        )
        .unwrap();
    let c1 = p1.next_cursor.unwrap();

    // Alice revokes Bob's Read ACL on the CURRENT head.
    clock.set(10_020);
    let mut revoke = RememberRequest::create(KnowledgeContext::new(alice), meta());
    revoke.koid = Some(id);
    revoke.expected_version = Some(2);
    revoke.security = Some(SecurityDescriptor {
        owner: "alice".into(),
        acl: vec![AclEntry {
            principal: "bob".into(),
            action: Action::Read,
            effect: Effect::Deny,
        }],
        classification: None,
    });
    k.remember(revoke).unwrap();

    let err = k
        .history_page(
            bob,
            HistoryPageRequest {
                koid: id,
                limit: Some(1),
                cursor: Some(c1),
            },
        )
        .expect_err("revoked reader must not continue history page");
    assert!(matches!(err, KError::AccessDenied { .. }), "{err:?}");
}
