#![allow(dead_code)] // P1-7B phase-a state machine foundation; wired into imports.rs in next phase.
//! P1-7B (LLD §4B) — durable resumable source reconciliation state machine foundation.
//!
//! Enforces strict lifecycle transitions (`Collect` → `Sealed` → `Reconcile` → `Done`,
//! `Aborted` before sealing, `Paused` after sealing), fencing-epoch validation, and
//! conservative prune-skip reasons so partial, truncated, held, or unstable source
//! scans can never trigger object deletion.

use serde::{Deserialize, Serialize};

/// Lifecycle phase of one container reconciliation run.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ReconcilePhase {
    Collect,
    Sealed,
    Reconcile,
    Done,
    Aborted,
    Paused,
}

/// Explicit reason pruning was disabled for a reconciliation run (LLD §4B).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum PruneSkippedReason {
    Truncated,
    PartialFailure,
    HeldRows,
    IncompleteKeyMapping,
    UnstableSnapshot,
    StaleFence,
    ProofMismatch,
}

/// Immutable scope and version proof captured during `Collect` and pinned on `Seal`.
///
/// Prevents a resumed or retried worker from pruning a container under a different
/// source, tenant, snapshot, mapping revision, config revision, or destination watermark.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct CompletionProof {
    pub source: String,
    pub tenant: Option<String>,
    pub container: String,
    pub snapshot_token: String,
    pub mapping_rev: String,
    pub config_rev: String,
    pub dest_start_watermark: u64,
}

/// Complete context supplied when resuming a `Paused` reconciliation run (119-R2-01).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ResumeContext {
    pub authoritative_epoch: u64,
    pub source: String,
    pub tenant: Option<String>,
    pub container: String,
    pub snapshot_token: String,
    pub mapping_rev: String,
    pub config_rev: String,
    pub dest_start_watermark: u64,
}

/// Summary of the completed source scan evaluated before sealing.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct CollectSummary {
    pub truncated: bool,
    pub partial_failures: usize,
    pub held_rows: usize,
    pub complete_key_mapping: bool,
    pub stable_snapshot: bool,
    pub proof: CompletionProof,
}

impl CollectSummary {
    /// Conservative LLD §4B eligibility rule: ANY incomplete or unstable signal
    /// disables pruning with an explicit structured reason.
    pub fn prune_eligibility(&self) -> Result<(), PruneSkippedReason> {
        if self.truncated {
            return Err(PruneSkippedReason::Truncated);
        }
        if self.partial_failures > 0 {
            return Err(PruneSkippedReason::PartialFailure);
        }
        if self.held_rows > 0 {
            return Err(PruneSkippedReason::HeldRows);
        }
        if !self.complete_key_mapping {
            return Err(PruneSkippedReason::IncompleteKeyMapping);
        }
        if !self.stable_snapshot {
            return Err(PruneSkippedReason::UnstableSnapshot);
        }
        if self.proof.source.is_empty()
            || self.proof.container.is_empty()
            || self.proof.snapshot_token.is_empty()
            || self.proof.mapping_rev.is_empty()
            || self.proof.config_rev.is_empty()
        {
            return Err(PruneSkippedReason::ProofMismatch);
        }
        Ok(())
    }
}

/// Fenced reconciliation run record.
///
/// **Fencing contract:** Comparing `epoch == self.fencing_epoch` on this struct enforces
/// local state-machine consistency only; it does **not** provide distributed fencing on its own.
/// Before wiring pruning into `imports.rs`, every live mutation must validate the authoritative
/// persisted fencing epoch under the kernel commit lock (single atomic boundary).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ReconcileRun {
    pub run_id: String,
    pub fencing_epoch: u64,
    pub phase: ReconcilePhase,
    pub prune_skipped: Option<PruneSkippedReason>,
    pub proof: Option<CompletionProof>,
    pub seen_count: u64,
    pub pruned_count: u64,
    pub conflict_count: u64,
}

impl ReconcileRun {
    pub fn new(run_id: impl Into<String>, fencing_epoch: u64) -> Self {
        Self {
            run_id: run_id.into(),
            fencing_epoch,
            phase: ReconcilePhase::Collect,
            prune_skipped: None,
            proof: None,
            seen_count: 0,
            pruned_count: 0,
            conflict_count: 0,
        }
    }

    /// Seal a completed `Collect` phase if the caller holds the active fence.
    /// When pruning is ineligible, stores the reason and skips straight to `Done`.
    pub fn seal(&mut self, epoch: u64, summary: &CollectSummary) -> Result<(), String> {
        if epoch != self.fencing_epoch {
            return Err("stale reconciliation fence".into());
        }
        if self.phase != ReconcilePhase::Collect {
            return Err(format!("cannot seal from phase {:?}", self.phase));
        }
        match summary.prune_eligibility() {
            Ok(()) => {
                self.proof = Some(summary.proof.clone());
                self.phase = ReconcilePhase::Sealed;
            }
            Err(reason) => {
                self.prune_skipped = Some(reason);
                self.phase = ReconcilePhase::Done;
            }
        }
        Ok(())
    }

    pub fn start_reconcile(&mut self, epoch: u64) -> Result<(), String> {
        if epoch != self.fencing_epoch {
            return Err("stale reconciliation fence".into());
        }
        if self.phase != ReconcilePhase::Sealed {
            return Err(format!(
                "cannot start reconcile from phase {:?}",
                self.phase
            ));
        }
        self.phase = ReconcilePhase::Reconcile;
        Ok(())
    }

    pub fn abort(&mut self, epoch: u64) -> Result<(), String> {
        if epoch != self.fencing_epoch {
            return Err("stale reconciliation fence".into());
        }
        if self.phase != ReconcilePhase::Collect {
            return Err("can only abort before sealing".into());
        }
        self.phase = ReconcilePhase::Aborted;
        Ok(())
    }

    pub fn pause(&mut self, epoch: u64) -> Result<(), String> {
        if epoch != self.fencing_epoch {
            return Err("stale reconciliation fence".into());
        }
        if !matches!(
            self.phase,
            ReconcilePhase::Sealed | ReconcilePhase::Reconcile
        ) {
            return Err("can only pause after sealing".into());
        }
        self.phase = ReconcilePhase::Paused;
        Ok(())
    }

    /// Typed resume context validated against the sealed `CompletionProof`.
    ///
    /// Prevents a resumed worker from proceeding if source, tenant, container,
    /// snapshot, mapping revision, config revision, or destination watermark drifted.
    pub fn resume(&mut self, ctx: &ResumeContext) -> Result<(), String> {
        if ctx.authoritative_epoch <= self.fencing_epoch {
            return Err("stale reconciliation fence on resume".into());
        }
        if self.phase != ReconcilePhase::Paused {
            return Err(format!("cannot resume from phase {:?}", self.phase));
        }
        let proof = self
            .proof
            .as_ref()
            .ok_or_else(|| "cannot resume without sealed completion proof".to_string())?;
        if proof.source != ctx.source
            || proof.tenant != ctx.tenant
            || proof.container != ctx.container
            || proof.snapshot_token != ctx.snapshot_token
            || proof.mapping_rev != ctx.mapping_rev
            || proof.config_rev != ctx.config_rev
            || proof.dest_start_watermark != ctx.dest_start_watermark
        {
            return Err("completion proof mismatch on resume".into());
        }
        self.fencing_epoch = ctx.authoritative_epoch;
        self.phase = ReconcilePhase::Reconcile;
        Ok(())
    }

    pub fn finish(&mut self, epoch: u64) -> Result<(), String> {
        if epoch != self.fencing_epoch {
            return Err("stale reconciliation fence".into());
        }
        if self.phase != ReconcilePhase::Reconcile {
            return Err(format!("cannot finish from phase {:?}", self.phase));
        }
        self.phase = ReconcilePhase::Done;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn clean_proof() -> CompletionProof {
        CompletionProof {
            source: "northwind".into(),
            tenant: Some("acme".into()),
            container: "orders".into(),
            snapshot_token: "snap-100".into(),
            mapping_rev: "map-v2".into(),
            config_rev: "cfg-7".into(),
            dest_start_watermark: 42,
        }
    }

    fn clean_summary() -> CollectSummary {
        CollectSummary {
            truncated: false,
            partial_failures: 0,
            held_rows: 0,
            complete_key_mapping: true,
            stable_snapshot: true,
            proof: clean_proof(),
        }
    }

    #[test]
    fn happy_path_collect_sealed_reconcile_done() {
        let mut run = ReconcileRun::new("run-1", 10);
        assert_eq!(run.phase, ReconcilePhase::Collect);
        run.seal(10, &clean_summary()).unwrap();
        assert_eq!(run.phase, ReconcilePhase::Sealed);
        assert_eq!(run.prune_skipped, None);
        assert_eq!(run.proof, Some(clean_proof()));
        run.start_reconcile(10).unwrap();
        assert_eq!(run.phase, ReconcilePhase::Reconcile);
        run.finish(10).unwrap();
        assert_eq!(run.phase, ReconcilePhase::Done);
    }

    #[test]
    fn any_incomplete_or_unstable_signal_disables_pruning() {
        let cases = [
            (
                CollectSummary {
                    truncated: true,
                    ..clean_summary()
                },
                PruneSkippedReason::Truncated,
            ),
            (
                CollectSummary {
                    partial_failures: 1,
                    ..clean_summary()
                },
                PruneSkippedReason::PartialFailure,
            ),
            (
                CollectSummary {
                    held_rows: 2,
                    ..clean_summary()
                },
                PruneSkippedReason::HeldRows,
            ),
            (
                CollectSummary {
                    complete_key_mapping: false,
                    ..clean_summary()
                },
                PruneSkippedReason::IncompleteKeyMapping,
            ),
            (
                CollectSummary {
                    stable_snapshot: false,
                    ..clean_summary()
                },
                PruneSkippedReason::UnstableSnapshot,
            ),
            (
                CollectSummary {
                    proof: CompletionProof {
                        snapshot_token: String::new(),
                        ..clean_proof()
                    },
                    ..clean_summary()
                },
                PruneSkippedReason::ProofMismatch,
            ),
        ];
        for (summary, expected) in cases {
            let mut run = ReconcileRun::new("run-skip", 1);
            run.seal(1, &summary).unwrap();
            assert_eq!(run.phase, ReconcilePhase::Done);
            assert_eq!(run.prune_skipped, Some(expected));
        }
    }

    #[test]
    fn stale_fence_and_illegal_transitions_are_rejected() {
        let mut run = ReconcileRun::new("run-fence", 5);
        assert!(run.seal(4, &clean_summary()).is_err());
        assert!(run.start_reconcile(5).is_err());
        assert!(run.pause(5).is_err());
        run.seal(5, &clean_summary()).unwrap();
        assert!(run.abort(5).is_err(), "cannot abort after sealing");
        run.pause(5).unwrap();
        assert_eq!(run.phase, ReconcilePhase::Paused);
    }

    #[test]
    fn resume_requires_newer_epoch_and_matching_completion_proof() {
        let mut run = ReconcileRun::new("run-resume", 5);
        run.seal(5, &clean_summary()).unwrap();
        run.pause(5).unwrap();

        let base = ResumeContext {
            authoritative_epoch: 6,
            source: "northwind".into(),
            tenant: Some("acme".into()),
            container: "orders".into(),
            snapshot_token: "snap-100".into(),
            mapping_rev: "map-v2".into(),
            config_rev: "cfg-7".into(),
            dest_start_watermark: 42,
        };

        // Same or older epoch must fail.
        assert!(run
            .resume(&ResumeContext {
                authoritative_epoch: 5,
                ..base.clone()
            })
            .is_err());
        assert!(run
            .resume(&ResumeContext {
                authoritative_epoch: 4,
                ..base.clone()
            })
            .is_err());
        // Drift in ANY proof field must fail (119-R2-01).
        for bad in [
            ResumeContext {
                source: "other".into(),
                ..base.clone()
            },
            ResumeContext {
                tenant: Some("other-tenant".into()),
                ..base.clone()
            },
            ResumeContext {
                container: "other-table".into(),
                ..base.clone()
            },
            ResumeContext {
                snapshot_token: "snap-999".into(),
                ..base.clone()
            },
            ResumeContext {
                mapping_rev: "map-v3".into(),
                ..base.clone()
            },
            ResumeContext {
                config_rev: "cfg-8".into(),
                ..base.clone()
            },
            ResumeContext {
                dest_start_watermark: 99,
                ..base.clone()
            },
        ] {
            assert!(run.resume(&bad).is_err(), "expected mismatch for {bad:?}");
        }
        assert_eq!(run.phase, ReconcilePhase::Paused);
        assert_eq!(run.fencing_epoch, 5);

        // Strictly newer epoch + exact matching proof transitions to Reconcile.
        run.resume(&base).unwrap();
        assert_eq!(run.phase, ReconcilePhase::Reconcile);
        assert_eq!(run.fencing_epoch, 6);
        // Old epoch can no longer finish.
        assert!(run.finish(5).is_err());
        run.finish(6).unwrap();
        assert_eq!(run.phase, ReconcilePhase::Done);
    }
}
