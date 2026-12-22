//! Continuous learning proposal miner (addresses competitive gap #7).
//!
//! Turns repeated query patterns, unresolved business terms, and explicit human
//! / agent corrections into deterministic, content-addressed, reviewable
//! proposal candidates backed by AIKOQL's [`ProposalKind`], [`Basis`], and
//! [`super::proposal::content_koid`] primitives.
//!
//! Safety invariants:
//! - Proposals are **never** auto-published; every output carries
//!   `status = "proposed"` (matching `ProposalStatus::Proposed`).
//! - Content-addressed IDs hash every field as a **separate length-prefixed slice**,
//!   preventing delimiter-injection collisions.
//! - Honest provenance: `CorrectionSource::Human` maps to `Basis::HumanAssertion`;
//!   `CorrectionSource::Agent` maps to `Basis::ModelAssisted`.
//! - Bounded CPU/memory: event count, unique key counts, and string lengths are
//!   capped deterministically. `sample_evidence` keeps the lexicographically
//!   smallest 5 distinct entries (independent of input arrival order).

use super::proposal::{content_koid, tenant_bytes, Basis, ProposalKind, ProposalStatus};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

pub const MAX_EVENTS: usize = 10_000;
pub const MAX_KEYS_PER_BUCKET: usize = 2_000;
pub const MAX_STR_BYTES: usize = 512;
const MAX_SAMPLES: usize = 5;

/// Who authored a correction event — keeps agent suggestions separate from human assertions.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CorrectionSource {
    Human,
    Agent,
}

/// One sanitized signal emitted by query execution or agent feedback.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum LearningEvent {
    /// A query referenced a business term missing from the active ontology.
    UnresolvedTerm {
        tenant: Option<String>,
        term: String,
        query_pattern: String,
    },
    /// A human or agent corrected a term/alias to a canonical target.
    AgentCorrection {
        tenant: Option<String>,
        original_term: String,
        corrected_target: String,
        reason: String,
        asserted_by: CorrectionSource,
    },
    /// Queries repeatedly joined two classes on the same key.
    RepeatedJoin {
        tenant: Option<String>,
        source_class: String,
        target_class: String,
        join_key: String,
    },
}

/// Tuning thresholds for deterministic proposal mining.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct MinerConfig {
    /// Minimum observations required before proposing an unresolved term.
    pub min_term_support: usize,
    /// Minimum observations required before proposing a relationship join.
    pub min_join_support: usize,
    /// Minimum explicit corrections required before proposing an alias fix.
    pub min_correction_support: usize,
}

impl Default for MinerConfig {
    fn default() -> Self {
        Self {
            min_term_support: 2,
            min_join_support: 2,
            min_correction_support: 1,
        }
    }
}

/// A reviewable ontology proposal candidate mined from learning events.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LearningProposal {
    /// Deterministic content-addressed KOID hex.
    pub proposal_id: String,
    pub tenant: Option<String>,
    pub target_namespace: String,
    pub kind: String,
    pub basis: String,
    pub candidate: String,
    pub support_count: usize,
    pub score: f64,
    pub status: String,
    pub rationale: String,
    pub sample_evidence: Vec<String>,
}

fn clamp_utf8(s: &str, max_bytes: usize) -> String {
    let trimmed = s.trim();
    if trimmed.len() <= max_bytes {
        return trimmed.to_string();
    }
    let mut end = max_bytes;
    while end > 0 && !trimmed.is_char_boundary(end) {
        end -= 1;
    }
    trimmed[..end].to_string()
}

fn norm(s: &str) -> String {
    clamp_utf8(s, MAX_STR_BYTES).to_lowercase()
}

fn norm_tenant(t: &Option<String>) -> Option<String> {
    t.as_deref()
        .map(|s| clamp_utf8(s, MAX_STR_BYTES))
        .filter(|s| !s.is_empty())
}

fn insert_sample_order_independent(samples: &mut BTreeSet<String>, raw: &str) {
    let clean = clamp_utf8(raw, MAX_STR_BYTES);
    if clean.is_empty() {
        return;
    }
    samples.insert(clean);
    while samples.len() > MAX_SAMPLES {
        samples.pop_last();
    }
}

fn bounded_score(count: usize, threshold: usize) -> f64 {
    let t = threshold.max(1) as f64;
    ((count as f64) / (t * 3.0)).min(1.0)
}

/// Mine deterministic, reviewable [`LearningProposal`] items from a batch of
/// [`LearningEvent`] records.
pub fn mine_learning_proposals(
    target_namespace: &str,
    events: &[LearningEvent],
    cfg: MinerConfig,
) -> Vec<LearningProposal> {
    let ns = clamp_utf8(target_namespace, MAX_STR_BYTES);
    if ns.is_empty() {
        return Vec::new();
    }

    let mut terms: BTreeMap<(Option<String>, String), (usize, BTreeSet<String>)> = BTreeMap::new();
    let mut corrections: BTreeMap<
        (Option<String>, String, String, CorrectionSource),
        (usize, BTreeSet<String>),
    > = BTreeMap::new();
    let mut joins: BTreeMap<(Option<String>, String, String, String), usize> = BTreeMap::new();

    for ev in events.iter().take(MAX_EVENTS) {
        match ev {
            LearningEvent::UnresolvedTerm {
                tenant,
                term,
                query_pattern,
            } => {
                let key = (norm_tenant(tenant), norm(term));
                if key.1.is_empty() {
                    continue;
                }
                if !terms.contains_key(&key) && terms.len() >= MAX_KEYS_PER_BUCKET {
                    continue;
                }
                let entry = terms.entry(key).or_insert_with(|| (0, BTreeSet::new()));
                entry.0 = entry.0.saturating_add(1);
                insert_sample_order_independent(&mut entry.1, query_pattern);
            }
            LearningEvent::AgentCorrection {
                tenant,
                original_term,
                corrected_target,
                reason,
                asserted_by,
            } => {
                let orig = norm(original_term);
                let target = clamp_utf8(corrected_target, MAX_STR_BYTES);
                if orig.is_empty() || target.is_empty() {
                    continue;
                }
                let key = (norm_tenant(tenant), orig, target, *asserted_by);
                if !corrections.contains_key(&key) && corrections.len() >= MAX_KEYS_PER_BUCKET {
                    continue;
                }
                let entry = corrections
                    .entry(key)
                    .or_insert_with(|| (0, BTreeSet::new()));
                entry.0 = entry.0.saturating_add(1);
                insert_sample_order_independent(&mut entry.1, reason);
            }
            LearningEvent::RepeatedJoin {
                tenant,
                source_class,
                target_class,
                join_key,
            } => {
                let s = clamp_utf8(source_class, MAX_STR_BYTES);
                let t = clamp_utf8(target_class, MAX_STR_BYTES);
                let j = norm(join_key);
                if s.is_empty() || t.is_empty() || j.is_empty() {
                    continue;
                }
                let key = (norm_tenant(tenant), s, t, j);
                if !joins.contains_key(&key) && joins.len() >= MAX_KEYS_PER_BUCKET {
                    continue;
                }
                let c = joins.entry(key).or_insert(0);
                *c = c.saturating_add(1);
            }
        }
    }

    let mut out = Vec::new();
    let status = ProposalStatus::Proposed.as_str().to_string();

    for ((tenant, term), (count, samples)) in terms {
        if count < cfg.min_term_support {
            continue;
        }
        let pid = content_koid(
            "aikoql:learning-proposal/1",
            &[
                &tenant_bytes(tenant.as_deref()),
                ns.as_bytes(),
                ProposalKind::Term.as_str().as_bytes(),
                term.as_bytes(),
            ],
        );
        out.push(LearningProposal {
            proposal_id: pid.to_hex(),
            tenant,
            target_namespace: ns.clone(),
            kind: ProposalKind::Term.as_str().to_string(),
            basis: Basis::ObservedFact.as_str().to_string(),
            candidate: term.clone(),
            support_count: count,
            score: bounded_score(count, cfg.min_term_support),
            status: status.clone(),
            rationale: format!(
                "Unresolved term '{term}' appeared in {count} query event(s) (threshold {}).",
                cfg.min_term_support
            ),
            sample_evidence: samples.into_iter().collect(),
        });
    }

    for ((tenant, orig, target, asserted_by), (count, reasons)) in corrections {
        if count < cfg.min_correction_support {
            continue;
        }
        let basis = match asserted_by {
            CorrectionSource::Human => Basis::HumanAssertion,
            CorrectionSource::Agent => Basis::ModelAssisted,
        };
        let source_tag = match asserted_by {
            CorrectionSource::Human => b"human".as_slice(),
            CorrectionSource::Agent => b"agent".as_slice(),
        };
        // Separate length-prefixed slices prevent delimiter-injection collisions.
        let pid = content_koid(
            "aikoql:learning-proposal/1",
            &[
                &tenant_bytes(tenant.as_deref()),
                ns.as_bytes(),
                ProposalKind::Mapping.as_str().as_bytes(),
                orig.as_bytes(),
                target.as_bytes(),
                source_tag,
            ],
        );
        out.push(LearningProposal {
            proposal_id: pid.to_hex(),
            tenant,
            target_namespace: ns.clone(),
            kind: ProposalKind::Mapping.as_str().to_string(),
            basis: basis.as_str().to_string(),
            candidate: format!("{orig} -> {target}"),
            support_count: count,
            score: bounded_score(count, cfg.min_correction_support),
            status: status.clone(),
            rationale: format!(
                "Correction '{orig}' -> '{target}' recorded {count} time(s) by {asserted_by:?}."
            ),
            sample_evidence: reasons.into_iter().collect(),
        });
    }

    for ((tenant, src_cls, tgt_cls, join_key), count) in joins {
        if count < cfg.min_join_support {
            continue;
        }
        // Separate length-prefixed slices prevent delimiter-injection collisions.
        let pid = content_koid(
            "aikoql:learning-proposal/1",
            &[
                &tenant_bytes(tenant.as_deref()),
                ns.as_bytes(),
                ProposalKind::Relationship.as_str().as_bytes(),
                src_cls.as_bytes(),
                tgt_cls.as_bytes(),
                join_key.as_bytes(),
            ],
        );
        out.push(LearningProposal {
            proposal_id: pid.to_hex(),
            tenant,
            target_namespace: ns.clone(),
            kind: ProposalKind::Relationship.as_str().to_string(),
            basis: Basis::ObservedFact.as_str().to_string(),
            candidate: format!("{src_cls} -> {tgt_cls} ON {join_key}"),
            support_count: count,
            score: bounded_score(count, cfg.min_join_support),
            status: status.clone(),
            rationale: format!(
                "Repeated join between '{src_cls}' and '{tgt_cls}' on '{join_key}' observed {count} time(s)."
            ),
            sample_evidence: vec![format!("join:{src_cls}.{join_key}={tgt_cls}.{join_key}")],
        });
    }

    out.sort_by(|a, b| {
        (&a.proposal_id, &a.kind, &a.candidate, &a.tenant).cmp(&(
            &b.proposal_id,
            &b.kind,
            &b.candidate,
            &b.tenant,
        ))
    });
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mines_idempotent_order_independent_proposals_with_honest_provenance() {
        let events = vec![
            LearningEvent::UnresolvedTerm {
                tenant: Some("acme".into()),
                term: "ARR".into(),
                query_pattern: "SHOW arr BY region".into(),
            },
            LearningEvent::UnresolvedTerm {
                tenant: Some(" acme ".into()),
                term: " arr ".into(),
                query_pattern: "SUM arr last quarter".into(),
            },
            LearningEvent::UnresolvedTerm {
                tenant: Some("acme".into()),
                term: "one_off_typo".into(),
                query_pattern: "SELECT one_off_typo".into(),
            },
            LearningEvent::AgentCorrection {
                tenant: Some("acme".into()),
                original_term: "rev".into(),
                corrected_target: "net_revenue".into(),
                reason: "Finance excludes refunds".into(),
                asserted_by: CorrectionSource::Human,
            },
            LearningEvent::AgentCorrection {
                tenant: Some("acme".into()),
                original_term: "gm".into(),
                corrected_target: "gross_margin".into(),
                reason: "Agent suggestion".into(),
                asserted_by: CorrectionSource::Agent,
            },
            LearningEvent::RepeatedJoin {
                tenant: Some("acme".into()),
                source_class: "Order".into(),
                target_class: "Customer".into(),
                join_key: "customer_id".into(),
            },
            LearningEvent::RepeatedJoin {
                tenant: Some("acme".into()),
                source_class: "Order".into(),
                target_class: "Customer".into(),
                join_key: "customer_id".into(),
            },
        ];

        let mut reversed = events.clone();
        reversed.reverse();
        let p1 = mine_learning_proposals("finance", &events, MinerConfig::default());
        let p2 = mine_learning_proposals("finance", &reversed, MinerConfig::default());
        assert_eq!(p1, p2, "mining must be order-independent & deterministic");
        assert_eq!(p1.len(), 4, "one_off_typo must stay below threshold");
        assert!(p1.iter().all(|p| p.status == "proposed"));
        assert!(p1
            .iter()
            .any(|p| p.candidate == "rev -> net_revenue" && p.basis == "human_assertion"));
        assert!(p1
            .iter()
            .any(|p| p.candidate == "gm -> gross_margin" && p.basis == "model_assisted"));
    }

    #[test]
    fn delimiter_injection_cannot_collide_proposal_ids() {
        let events = vec![
            LearningEvent::AgentCorrection {
                tenant: Some("t".into()),
                original_term: "a".into(),
                corrected_target: "b -> c".into(),
                reason: "r1".into(),
                asserted_by: CorrectionSource::Human,
            },
            LearningEvent::AgentCorrection {
                tenant: Some("t".into()),
                original_term: "a -> b".into(),
                corrected_target: "c".into(),
                reason: "r2".into(),
                asserted_by: CorrectionSource::Human,
            },
        ];
        let out = mine_learning_proposals("ns", &events, MinerConfig::default());
        assert_eq!(out.len(), 2);
        assert_ne!(out[0].proposal_id, out[1].proposal_id);
    }
}
