//! AG-13 — memory consolidation: merge near-duplicate KOs so the kernel
//! surface stays small without losing provenance. A service around the
//! kernel, never on the commit path: the job runs on a cadence and every
//! merge is an ordinary kernel transaction (derive with `derived_from`
//! edges to every source — lineage kept, AG-13a).
//!
//! The gate is conservative: two KOs of the same type and tenant are
//! near-duplicates when their property similarity (token Jaccard for text
//! values, equality otherwise) reaches the threshold and neither is
//! already a `derived_from` source. Consolidation NEVER deletes — sources
//! stay readable and only `forget` deletes (AG-13c).

use aikoql_kernel::knowledge::governance::is_governed_type;
use aikoql_kernel::knowledge::kom::*;
use aikoql_kernel::transaction::kernel::{Kernel, KnowledgeContext, Subject};
use aikoql_kernel::{MergeRequest, MergeStrategy};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// Default property-similarity gate.
/// shortcut: no config knob — add a flag when ops tune it against the
/// AG-61 eval measurements (recall@10 vs. surface size).
pub const DEFAULT_THRESHOLD: f64 = 0.8;

/// Default cadence. shortcut: no config knob — same tuning story.
pub const DEFAULT_INTERVAL: Duration = Duration::from_secs(30);

/// AG-13 decay: session-scoped memories past this age are demoted when
/// their salience is below [`DEMOTE_BELOW`]. shortcut: only the session
/// scope has a TTL — a per-scope map arrives with more scopes.
pub const SESSION_TTL_MS: u64 = 86_400_000; // 24 h

/// Salience below this demotes a TTL-expired session memory.
pub const DEMOTE_BELOW: f64 = 0.5;

fn is_source_schema_type(ty: &str) -> bool {
    ty == "aikoql:source" || ty.starts_with("aikoql:source-") || ty == "aikoql:schema-run"
}

/// AG-13: merge near-duplicate KOs type by type. Returns the KOIDs of the
/// derived (merged) KOs. Idempotent across runs: merged sources carry
/// `derived_from` edges and are skipped thereafter. Never deletes.
pub fn consolidate(k: &Kernel, subject: &Subject, threshold: f64) -> KResult<Vec<KOID>> {
    let mut merged = Vec::new();
    for type_name in k.list_types()? {
        // discovery's records: alike is not the same, and only discovery writes them
        if aikoql_kernel::knowledge::proposal::is_record_type(&type_name) {
            continue;
        }
        // nor governed records: only publication writes them, and the kernel refuses the merge
        if is_governed_type(&type_name) || is_source_schema_type(&type_name) {
            continue;
        }
        let kos = k.scan_by_type(subject, &type_name)?;
        let mut used: HashSet<KOID> = HashSet::new();
        'pairs: for i in 0..kos.len() {
            for j in (i + 1)..kos.len() {
                let (a, b) = (&kos[i], &kos[j]);
                if !is_mergeable(k, a, b, &used, threshold)? {
                    continue;
                }
                let mut req = MergeRequest::new(
                    KnowledgeContext::new(subject.clone()),
                    type_name.clone(),
                    vec![a.koid, b.koid],
                );
                req.strategy = MergeStrategy::NewestWins;
                req.reason = Some("ag-13 consolidation: near-duplicate merge".into());
                let r = k.merge(req)?;
                merged.push(r.koid);
                used.insert(a.koid);
                used.insert(b.koid);
                // shortcut: one merge per outer KO per run — a wider
                // duplicate cluster consolidates over successive runs
                break 'pairs;
            }
        }
    }
    Ok(merged)
}

/// AG-13 decay leg: flush the pending access counts into salience, then
/// demote session-scoped Memory KOs that are past the TTL and low-salience
/// (recency × accesses × authority × links below the threshold). Demotion
/// is an epistemic Superseded transition — the memory stays readable and
/// only `forget` deletes (AG-13c).
pub fn decay(
    k: &Kernel,
    subject: &Subject,
    session_ttl_ms: u64,
    demote_below: f64,
) -> KResult<Decayed> {
    let counts: HashMap<KOID, u64> = k.take_access_counts().into_iter().collect();
    let mut skipped = 0;
    // a count outlives its record's deletion or an access change made since the recall: that
    // record is not the job's to touch any more, and the rest of the pass goes on
    let gone = |e: &KError| matches!(e, KError::NotFound(_) | KError::AccessDenied { .. });
    for (koid, n) in &counts {
        // the type is all decay reads: an authorized head read that decrypts no field, so a field
        // that does not decrypt cannot end the pass
        match k.get_at(
            KnowledgeContext::new(subject.clone()),
            koid,
            k.snapshot_now(),
        ) {
            // the kernel refuses to version a governed record outside publication, so it carries
            // no salience
            Ok(ko)
                if is_governed_type(&ko.metadata.type_name)
                    || is_source_schema_type(&ko.metadata.type_name) =>
            {
                continue
            }
            Ok(_) => {}
            Err(e) if gone(&e) => {
                skipped += 1;
                continue;
            }
            Err(e) => return Err(e),
        }
        match k.refresh_salience(
            KnowledgeContext::new(subject.clone()),
            koid,
            *n,
            session_ttl_ms,
        ) {
            Ok(_) => {}
            Err(e) if gone(&e) => skipped += 1,
            Err(e) => return Err(e),
        }
    }
    let now = k.clock_now();
    let mut demoted = 0;
    for ko in k.scan_by_type(subject, "Memory")? {
        if ko.properties.get("scope") != Some(&Value::Text("session".into())) {
            continue;
        }
        if !is_current(&ko) {
            continue;
        }
        // HLC packs epoch_ms << 16 | counter — the raw clock compares in
        // plain millis, so the age must decode the packed timestamp.
        let age = now.saturating_sub(ko.commit_ts >> 16);
        if age <= session_ttl_ms {
            continue;
        }
        let recency = 0.5f64.powf(age as f64 / session_ttl_ms.max(1) as f64);
        let accesses = counts.get(&ko.koid).copied().unwrap_or(0);
        let links = 1.0
            + (k.outbound_edges(&ko.koid, None)?.len() + k.inbound_edges(&ko.koid, None)?.len())
                as f64;
        let salience = recency * (1.0 + accesses as f64) * authority_factor(&ko.extensions) * links;
        if salience < demote_below {
            k.admin_transition_epistemic(
                KnowledgeContext::new(subject.clone()),
                &ko.koid,
                EpistemicStatus::Superseded,
                Origin::System,
                None,
                None,
                Some("ag-13 decay: low-salience session memory past TTL".into()),
            )?;
            demoted += 1;
        }
    }
    Ok(Decayed { demoted, skipped })
}

/// One decay pass: session memories demoted, and access counts skipped because their record was
/// gone or no longer readable and writable by the job.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Decayed {
    pub demoted: usize,
    pub skipped: usize,
}

/// Both sides must be current claims, same tenant, not already merge
/// sources (this run or any earlier one), and near-duplicate by property
/// similarity.
fn is_mergeable(
    k: &Kernel,
    a: &KnowledgeObject,
    b: &KnowledgeObject,
    used: &HashSet<KOID>,
    threshold: f64,
) -> KResult<bool> {
    if used.contains(&a.koid) || used.contains(&b.koid) {
        return Ok(false);
    }
    if a.metadata.tenant != b.metadata.tenant {
        return Ok(false);
    }
    if !is_current(a) || !is_current(b) {
        return Ok(false);
    }
    // A source of an earlier merge is never a merge source again — this is
    // what makes consolidate idempotent across runs.
    if !k.outbound_edges(&a.koid, Some(DERIVED_FROM))?.is_empty()
        || !k.outbound_edges(&b.koid, Some(DERIVED_FROM))?.is_empty()
    {
        return Ok(false);
    }
    Ok(similarity(&a.properties, &b.properties) >= threshold)
}

fn is_current(ko: &KnowledgeObject) -> bool {
    // Draft is the default state of a remembered KO — the bulk of the
    // store. Skip only what is gone or replaced.
    !matches!(
        ko.lifecycle.state,
        LifecycleState::Archived | LifecycleState::Deleted | LifecycleState::Superseded
    ) && !matches!(
        ko.epistemic_status(),
        EpistemicStatus::Contradicted | EpistemicStatus::Superseded
    )
}

/// Mean per-key similarity over the union of keys: token Jaccard for text
/// values (case-insensitive), equality for the rest.
fn similarity(a: &PropertyMap, b: &PropertyMap) -> f64 {
    let keys: BTreeSet<_> = a.keys().chain(b.keys()).collect();
    if keys.is_empty() {
        return 0.0;
    }
    let sum: f64 = keys
        .iter()
        .map(|key| match (a.get(*key), b.get(*key)) {
            (Some(Value::Text(x)), Some(Value::Text(y))) => token_jaccard(x, y),
            (Some(x), Some(y)) => i64::from(x == y) as f64,
            _ => 0.0,
        })
        .sum();
    sum / keys.len() as f64
}

fn token_jaccard(x: &str, y: &str) -> f64 {
    // shortcut: whitespace tokens, lowercased — the text index tokenizer is
    // fancier; upgrade when consolidation proves too strict in the eval run
    let tx: BTreeSet<_> = x.split_whitespace().map(str::to_lowercase).collect();
    let ty: BTreeSet<_> = y.split_whitespace().map(str::to_lowercase).collect();
    if tx.is_empty() && ty.is_empty() {
        return 1.0;
    }
    let inter = tx.intersection(&ty).count();
    let union = tx.union(&ty).count();
    inter as f64 / union as f64
}

/// AG-13: the cadence job — consolidates once `interval` has elapsed since
/// the last run and the journal has advanced past the last consolidated
/// water. A quiet journal costs nothing.
pub struct ConsolidationJob {
    stop: Arc<AtomicBool>,
    water: Arc<AtomicU64>,
    handle: Mutex<Option<std::thread::JoinHandle<()>>>,
}

impl ConsolidationJob {
    /// Start the background thread (like `IndexMaintainer::start`). The job
    /// subject is an unscoped admin — the only principal the kernel lets
    /// read across tenants (auth T-55).
    pub fn start(kernel: &Kernel, interval: Duration) -> KResult<Arc<Self>> {
        let subject = Subject::with_roles("consolidation", &["admin"]);
        let k = kernel.clone_handle();
        let stop = Arc::new(AtomicBool::new(false));
        let (head, _) = kernel.journal_head()?;
        let water = Arc::new(AtomicU64::new(head));
        let (stop_w, water_w) = (stop.clone(), water.clone());
        let handle = std::thread::spawn(move || {
            let mut last = std::time::Instant::now();
            while !stop_w.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(200));
                if last.elapsed() < interval {
                    continue;
                }
                let Ok((head, _)) = k.journal_head() else {
                    continue;
                };
                if head <= water_w.load(Ordering::Relaxed) {
                    continue;
                }
                last = std::time::Instant::now();
                match consolidate(&k, &subject, DEFAULT_THRESHOLD).and_then(|merged| {
                    Ok((merged, decay(&k, &subject, SESSION_TTL_MS, DEMOTE_BELOW)?))
                }) {
                    Ok((merged, decayed)) => {
                        water_w.store(head, Ordering::Relaxed);
                        if !merged.is_empty() || decayed.demoted > 0 || decayed.skipped > 0 {
                            eprintln!(
                                "ag-13: consolidated {} near-duplicate(s), demoted {} stale session memor(y/ies), skipped {} access count(s) for records gone or denied",
                                merged.len(),
                                decayed.demoted,
                                decayed.skipped
                            );
                        }
                    }
                    Err(e) => eprintln!("ag-13: consolidation failed: {e}"),
                }
            }
        });
        Ok(Arc::new(Self {
            stop,
            water,
            handle: Mutex::new(Some(handle)),
        }))
    }

    /// Stop the background thread and join it.
    pub fn shutdown(&self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.lock().unwrap().take() {
            let _ = h.join();
        }
    }

    /// Last consolidated journal water.
    pub fn water(&self) -> u64 {
        self.water.load(Ordering::Relaxed)
    }
}
