//! Property rules at a real size and under concurrent policy change.
//! Structural metrics only (objects served masked, rows returned): no
//! timing is asserted; the timing ratio is printed as a baseline.

use aikoql_kernel::*;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Instant;

const N: usize = 20_000;
const SECRET: &str = "SECRET-9b1e";
/// rows in the concurrent test
const ROWS: usize = 1_000;

fn mk() -> Arc<Kernel> {
    Arc::new(
        Kernel::open(
            Arc::new(MemoryEngine::new()),
            Arc::new(ManualClock::new(10_000)),
            0xC0FFEE,
        )
        .unwrap(),
    )
}

fn admin() -> Subject {
    Subject::with_roles("root", &["admin"])
}

fn text(s: &str) -> Value {
    Value::Text(s.into())
}

fn meta(t: &str) -> Metadata {
    Metadata {
        type_name: t.into(),
        tenant: None,
        schema_version: 1,
        tags: vec![],
    }
}

/// `n` people bob and eve may read.
fn people(k: &Kernel, n: usize) {
    for i in 0..n {
        let mut req = RememberRequest::create(admin(), meta("person"));
        req.properties.insert("name".into(), text(&format!("p{i}")));
        req.properties.insert("ssn".into(), text(SECRET));
        req.security = Some(SecurityDescriptor {
            owner: "root".into(),
            acl: ["bob", "eve"]
                .iter()
                .map(|p| AclEntry {
                    principal: (*p).into(),
                    action: Action::Read,
                    effect: Effect::Allow,
                })
                .collect(),
            classification: None,
        });
        k.remember(req).unwrap();
    }
}

/// Hide `ssn` of person from bob; returns the policy's id.
fn hide_ssn(k: &Kernel) -> KOID {
    let mut req = RememberRequest::create(admin(), meta("aikoql:policy"));
    for (key, v) in [
        ("name", "hide-ssn"),
        ("effect", "deny"),
        ("principal", "bob"),
        ("action", "read"),
        ("resource_type", "person"),
    ] {
        req.properties.insert(key.into(), text(v));
    }
    req.properties
        .insert("properties".into(), Value::List(vec![text("ssn")]));
    k.remember(req).unwrap().koid
}

fn bob() -> Subject {
    Subject::new("bob")
}

fn eve() -> Subject {
    Subject::new("eve")
}

fn best_of(samples: usize, f: impl Fn()) -> f64 {
    (0..samples)
        .map(|_| {
            let t = Instant::now();
            f();
            t.elapsed().as_secs_f64()
        })
        .fold(f64::INFINITY, f64::min)
}

#[test]
fn a_large_masked_scan_masks_every_row_once_and_spares_the_unbound() {
    let k = mk();
    people(&k, N);

    // no rule: the fast path changes and counts nothing
    let rows = k.scan_by_type(&bob(), "person").unwrap();
    assert_eq!(rows.len(), N);
    assert!(rows.iter().all(|ko| ko.properties.contains_key("ssn")));
    assert_eq!(k.masked_objects_served(), 0);
    let unmasked = best_of(3, || {
        k.scan_by_type(&bob(), "person").unwrap();
    });

    hide_ssn(&k);
    let rows = k.scan_by_type(&bob(), "person").unwrap();
    assert_eq!(rows.len(), N, "masking never drops a row");
    assert!(rows
        .iter()
        .all(|ko| !ko.properties.contains_key("ssn") && ko.properties.contains_key("name")));
    assert_eq!(k.masked_objects_served(), N as u64, "each row masked once");

    // eve, whom no rule names, reads every value and adds nothing to the count
    let rows = k.scan_by_type(&eve(), "person").unwrap();
    assert!(rows.iter().all(|ko| ko.properties.contains_key("ssn")));
    assert_eq!(k.masked_objects_served(), N as u64);

    let masked = best_of(3, || {
        k.scan_by_type(&bob(), "person").unwrap();
    });
    eprintln!(
        "SCALE rows={N} unmasked_best={unmasked:.4}s masked_best={masked:.4}s ratio={:.2} machine={} {}",
        masked / unmasked,
        std::env::consts::ARCH,
        std::env::consts::OS
    );
}

#[test]
fn a_scan_during_policy_changes_is_wholly_masked_or_wholly_not() {
    let k = mk();
    people(&k, ROWS);
    let stop = Arc::new(AtomicBool::new(false));
    let toggler = {
        let (k, stop) = (Arc::clone(&k), Arc::clone(&stop));
        std::thread::spawn(move || {
            let mut toggles = 0u32;
            // each change reloads the rules from the store: a bounded number keeps the run short
            while toggles < 200 {
                let id = hide_ssn(&k);
                k.forget(admin(), &id, ForgetMode::Tombstone, None, None)
                    .unwrap();
                toggles += 1;
            }
            // the readers scan for as long as the policy keeps changing
            stop.store(true, Ordering::Relaxed);
            toggles
        })
    };
    let readers: Vec<_> = (0..4)
        .map(|_| {
            let (k, stop) = (Arc::clone(&k), Arc::clone(&stop));
            std::thread::spawn(move || {
                let (mut whole_masked, mut whole_clear) = (0u32, 0u32);
                while !stop.load(Ordering::Relaxed) {
                    let rows = k.scan_by_type(&bob(), "person").unwrap();
                    assert_eq!(rows.len(), ROWS);
                    let hidden = rows
                        .iter()
                        .filter(|ko| !ko.properties.contains_key("ssn"))
                        .count();
                    match hidden {
                        0 => whole_clear += 1,
                        ROWS => whole_masked += 1,
                        h => panic!("a scan masked {h} of {ROWS} rows: half a policy"),
                    }
                }
                (whole_masked, whole_clear)
            })
        })
        .collect();
    let mut seen = (0, 0);
    for r in readers {
        let (m, c) = r.join().unwrap();
        seen = (seen.0 + m, seen.1 + c);
    }
    let toggles = toggler.join().unwrap();
    eprintln!(
        "CONCURRENT scans masked={} clear={} policy_toggles={toggles}",
        seen.0, seen.1
    );
    assert_eq!(toggles, 200);
    assert!(seen.0 + seen.1 > 0, "scans ran while the policy changed");
    // the rule is gone at the end: bob sees every value again
    let rows = k.scan_by_type(&bob(), "person").unwrap();
    assert!(rows.iter().all(|ko| ko.properties.contains_key("ssn")));
}
