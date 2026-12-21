//! Continuous learning proposal miner (addresses competitive gap #7).
//!
//! Turns repeated query patterns, unresolved business terms, and explicit human
//! / agent corrections into deterministic, content-addressed, reviewable
//! proposal candidates backed by AIKOQL's [`ProposalKind`], [`Basis`], and
//! [`super::proposal::content_koid`] primitives.
//!
//! Safety invariants:
//! - Proposals are **never** auto-published; every output carries
//!   `status = "pending_review"`.
//! - Content-addressed IDs make mining idempotent (re-mining the same events
//!   always yields the exact same `proposal_id`).
//! - Honest provenance: explicit human corrections use `Basis::HumanAssertion`,
//!   while repeated query patterns use `Basis::ObservedFact`.

use super::proposal::{content_koid, tenant_bytes, Basis, ProposalKind};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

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
    /// A human or verified agent corrected a term/alias to a canonical target.
    AgentCorrection {
        tenant: Option<String>,
        original_term: String,
        corrected_target: String,
        reason: String,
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

fn norm(s: &str) -> String {
    s.trim().to_lowercase()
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
    let mut terms: BTreeMap<(Option<String>, String), (usize, BTreeSet<String>)> = BTreeMap::new();
    let mut corrections: BTreeMap<(Option<String>, String, String), (usize, BTreeSet<String>)> =
        BTreeMap::new();
    let mut joins: BTreeMap<(Option<String>, String, String, String), usize> = BTreeMap::new();

    for ev in events {
        match ev {
            LearningEvent::UnresolvedTerm {
                tenant,
                term,
                query_pattern,
            } => {
                let key = (tenant.clone(), norm(term));
                if key.1.is_empty() {
                    continue;
                }
                let entry = terms.entry(key).or_insert_with(|| (0, BTreeSet::new()));
                entry.0 += 1;
                if entry.1.len() < 5 && !query_pattern.trim().is_empty() {
                    entry.1.insert(query_pattern.trim().to_string());
                }
            }
            LearningEvent::AgentCorrection {
                tenant,
                original_term,
                corrected_target,
                reason,
            } => {
                let orig = norm(original_term);
                let target = corrected_target.trim().to_string();
                if orig.is_empty() || target.is_empty() {
                    continue;
                }
                let entry = corrections
                    .entry((tenant.clone(), orig, target))
                    .or_insert_with(|| (0, BTreeSet::new()));
                entry.0 += 1;
                if entry.1.len() < 5 && !reason.trim().is_empty() {
                    entry.1.insert(reason.trim().to_string());
                }
            }
            LearningEvent::RepeatedJoin {
                tenant,
                source_class,
                target_class,
                join_key,
            } => {
                let s = source_class.trim().to_string();
                let t = target_class.trim().to_string();
                let j = norm(join_key);
                if s.is_empty() || t.is_empty() || j.is_empty() {
                    continue;
                }
                *joins.entry((tenant.clone(), s, t, j)).or_insert(0) += 1;
            }
        }
    }

    let mut out = Vec::new();

    for ((tenant, term), (count, samples)) in terms {
        if count < cfg.min_term_support {
            continue;
        }
        let pid = content_koid(
            "aikoql:learning-proposal/1",
            &[
                &tenant_bytes(tenant.as_deref()),
                target_namespace.as_bytes(),
                ProposalKind::Term.as_str().as_bytes(),
                term.as_bytes(),
            ],
        );
        out.push(LearningProposal {
            proposal_id: pid.to_hex(),
            tenant,
            target_namespace: target_namespace.to_string(),
            kind: ProposalKind::Term.as_str().to_string(),
            basis: Basis::ObservedFact.as_str().to_string(),
            candidate: term.clone(),
            support_count: count,
            score: bounded_score(count, cfg.min_term_support),
            status: "pending_review".to_string(),
            rationale: format!(
                "Unresolved term '{term}' appeared in {count} query event(s) (threshold {}).",
                cfg.min_term_support
            ),
            sample_evidence: samples.into_iter().collect(),
        });
    }

    for ((tenant, orig, target), (count, reasons)) in corrections {
        if count < cfg.min_correction_support {
            continue;
        }
        let candidate = format!("{orig} -> {target}");
        let pid = content_koid(
            "aikoql:learning-proposal/1",
            &[
                &tenant_bytes(tenant.as_deref()),
                target_namespace.as_bytes(),
                ProposalKind::Mapping.as_str().as_bytes(),
                candidate.as_bytes(),
            ],
        );
        out.push(LearningProposal {
            proposal_id: pid.to_hex(),
            tenant,
            target_namespace: target_namespace.to_string(),
            kind: ProposalKind::Mapping.as_str().to_string(),
            basis: Basis::HumanAssertion.as_str().to_string(),
            candidate,
            support_count: count,
            score: bounded_score(count, cfg.min_correction_support),
            status: "pending_review".to_string(),
            rationale: format!(
                "Explicit correction '{orig}' -> '{target}' recorded {count} time(s)."
            ),
            sample_evidence: reasons.into_iter().collect(),
        });
    }

    for ((tenant, src_cls, tgt_cls, join_key), count) in joins {
        if count < cfg.min_join_support {
            continue;
        }
        let candidate = format!("{src_cls} -> {tgt_cls} ON {join_key}");
        let pid = content_koid(
            "aikoql:learning-proposal/1",
            &[
                &tenant_bytes(tenant.as_deref()),
                target_namespace.as_bytes(),
                ProposalKind::Relationship.as_str().as_bytes(),
                candidate.as_bytes(),
            ],
        );
        out.push(LearningProposal {
            proposal_id: pid.to_hex(),
            tenant,
            target_namespace: target_namespace.to_string(),
            kind: ProposalKind::Relationship.as_str().to_string(),
            basis: Basis::ObservedFact.as_str().to_string(),
            candidate,
            support_count: count,
            score: bounded_score(count, cfg.min_join_support),
            status: "pending_review".to_string(),
            rationale: format!(
                "Repeated join between '{src_cls}' and '{tgt_cls}' on '{join_key}' observed {count} time(s)."
            ),
            sample_evidence: vec![format!("join:{src_cls}.{join_key}={tgt_cls}.{join_key}")],
        });
    }

    out.sort_by(|a, b| a.proposal_id.cmp(&b.proposal_id));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mines_idempotent_proposals_respecting_thresholds_and_never_auto_publishes() {
        let events = vec![
            LearningEvent::UnresolvedTerm {
                tenant: Some("acme".into()),
                term: "ARR".into(),
                query_pattern: "SHOW arr BY region".into(),
            },
            LearningEvent::UnresolvedTerm {
                tenant: Some("acme".into()),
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

        let p1 = mine_learning_proposals("finance", &events, MinerConfig::default());
        let p2 = mine_learning_proposals("finance", &events, MinerConfig::default());
        assert_eq!(p1, p2, "proposal mining must be deterministic & idempotent");
        assert_eq!(p1.len(), 3, "one_off_typo must stay below threshold");
        assert!(p1.iter().all(|p| p.status == "pending_review"));
        assert!(p1
            .iter()
            .any(|p| p.kind == "term" && p.candidate == "arr" && p.basis == "observed_fact"));
        assert!(p1
            .iter()
            .any(|p| p.kind == "mapping" && p.basis == "human_assertion"));
        assert!(p1
            .iter()
            .any(|p| p.kind == "relationship" && p.support_count == 2));
    }
}
