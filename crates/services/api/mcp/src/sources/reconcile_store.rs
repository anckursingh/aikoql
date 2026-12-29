#![allow(dead_code)] // P1-7b durable fenced store foundation; wired into imports.rs once pruning is enabled.
//! P1-7B integration (LLD §4B) — authoritative persisted fencing and atomic CAS transitions
//! for `ReconcileRun`.
//!
//! Closes 119-01 / 119-R2-02 by validating the caller's epoch against the **persisted**
//! authoritative record inside a single mutex/commit lock, failing loudly on stale epochs,
//! corrupted persisted JSON, or any `ResumeContext` drift.

use super::reconcile::{ReconcileRun, ResumeContext};
use std::collections::HashMap;
use std::sync::Mutex;

/// Atomic, authoritative store for persisted reconciliation run records.
pub(crate) trait ReconcileRunStore {
    fn load(&self, run_id: &str) -> Result<Option<ReconcileRun>, String>;
    fn save_new(&self, run: ReconcileRun) -> Result<(), String>;
    fn update_fenced<F>(
        &self,
        run_id: &str,
        expected_epoch: u64,
        f: F,
    ) -> Result<ReconcileRun, String>
    where
        F: FnOnce(&mut ReconcileRun) -> Result<(), String>;
    fn resume_fenced(&self, run_id: &str, ctx: &ResumeContext) -> Result<ReconcileRun, String>;
}

/// Thread-safe JSON-persisted reference store simulating atomic kernel commit-lock fencing.
/// Stores serialized JSON bytes (not live structs) so corruption and restart deserialization
/// are exercised on every transition.
#[derive(Default)]
pub(crate) struct SerializedReconcileStore {
    inner: Mutex<HashMap<String, Vec<u8>>>,
}

impl SerializedReconcileStore {
    pub fn new() -> Self {
        Self::default()
    }

    #[cfg(test)]
    pub fn inject_corrupt_bytes(&self, run_id: &str, bytes: Vec<u8>) {
        self.inner.lock().unwrap().insert(run_id.to_string(), bytes);
    }

    fn decode(raw: &[u8]) -> Result<ReconcileRun, String> {
        serde_json::from_slice(raw)
            .map_err(|e| format!("corrupt persisted reconcile run record: {e}"))
    }

    fn encode(run: &ReconcileRun) -> Result<Vec<u8>, String> {
        serde_json::to_vec(run).map_err(|e| format!("failed to serialize reconcile run: {e}"))
    }
}

impl ReconcileRunStore for SerializedReconcileStore {
    fn load(&self, run_id: &str) -> Result<Option<ReconcileRun>, String> {
        let map = self.inner.lock().unwrap();
        match map.get(run_id) {
            None => Ok(None),
            Some(raw) => Ok(Some(Self::decode(raw)?)),
        }
    }

    fn save_new(&self, run: ReconcileRun) -> Result<(), String> {
        let mut map = self.inner.lock().unwrap();
        if map.contains_key(&run.run_id) {
            return Err(format!("reconcile run '{}' already exists", run.run_id));
        }
        let raw = Self::encode(&run)?;
        map.insert(run.run_id, raw);
        Ok(())
    }

    fn update_fenced<F>(
        &self,
        run_id: &str,
        expected_epoch: u64,
        f: F,
    ) -> Result<ReconcileRun, String>
    where
        F: FnOnce(&mut ReconcileRun) -> Result<(), String>,
    {
        let mut map = self.inner.lock().unwrap();
        let raw = map
            .get(run_id)
            .ok_or_else(|| format!("reconcile run '{run_id}' not found"))?;
        let mut run = Self::decode(raw)?;
        if run.fencing_epoch != expected_epoch {
            return Err("stale authoritative reconciliation fence".into());
        }
        f(&mut run)?;
        map.insert(run_id.to_string(), Self::encode(&run)?);
        Ok(run)
    }

    fn resume_fenced(&self, run_id: &str, ctx: &ResumeContext) -> Result<ReconcileRun, String> {
        let mut map = self.inner.lock().unwrap();
        let raw = map
            .get(run_id)
            .ok_or_else(|| format!("reconcile run '{run_id}' not found"))?;
        let mut run = Self::decode(raw)?;
        run.resume(ctx)?;
        map.insert(run_id.to_string(), Self::encode(&run)?);
        Ok(run)
    }
}

#[cfg(test)]
mod tests {
    use super::super::reconcile::{CollectSummary, CompletionProof, ReconcilePhase};
    use super::*;

    fn proof() -> CompletionProof {
        CompletionProof {
            source: "northwind".into(),
            tenant: Some("acme".into()),
            container: "orders".into(),
            snapshot_token: "snap-1".into(),
            mapping_rev: "map-1".into(),
            config_rev: "cfg-1".into(),
            dest_start_watermark: 10,
        }
    }

    fn clean_summary() -> CollectSummary {
        CollectSummary {
            truncated: false,
            partial_failures: 0,
            held_rows: 0,
            complete_key_mapping: true,
            stable_snapshot: true,
            proof: proof(),
        }
    }

    #[test]
    fn red_team_stale_worker_after_resume_is_rejected_atomically() {
        let store = SerializedReconcileStore::new();
        store.save_new(ReconcileRun::new("r1", 1)).unwrap();

        // Duplicate create must fail loudly.
        assert!(store.save_new(ReconcileRun::new("r1", 1)).is_err());

        // Worker A seals and pauses at epoch 1.
        store
            .update_fenced("r1", 1, |r| r.seal(1, &clean_summary()))
            .unwrap();
        store.update_fenced("r1", 1, |r| r.pause(1)).unwrap();

        // Worker B resumes with newer authoritative epoch 2 and exact proof.
        let ctx = ResumeContext {
            authoritative_epoch: 2,
            source: "northwind".into(),
            tenant: Some("acme".into()),
            container: "orders".into(),
            snapshot_token: "snap-1".into(),
            mapping_rev: "map-1".into(),
            config_rev: "cfg-1".into(),
            dest_start_watermark: 10,
        };
        let resumed = store.resume_fenced("r1", &ctx).unwrap();
        assert_eq!(resumed.phase, ReconcilePhase::Reconcile);
        assert_eq!(resumed.fencing_epoch, 2);

        // Red-team: stale Worker A (epoch 1) tries to finish -> MUST be rejected.
        assert!(store.update_fenced("r1", 1, |r| r.finish(1)).is_err());
        assert_eq!(
            store.load("r1").unwrap().unwrap().phase,
            ReconcilePhase::Reconcile
        );

        // Worker B (epoch 2) finishes cleanly.
        let done = store.update_fenced("r1", 2, |r| r.finish(2)).unwrap();
        assert_eq!(done.phase, ReconcilePhase::Done);
    }

    #[test]
    fn red_team_corrupt_persisted_bytes_fail_loudly() {
        let store = SerializedReconcileStore::new();
        store.inject_corrupt_bytes("bad", b"{not-valid-json".to_vec());
        assert!(store.load("bad").is_err());
        assert!(store.update_fenced("bad", 1, |r| r.finish(1)).is_err());
    }
}
