#![allow(dead_code)] // P1-7b durable file-backed reconciliation store; wired into imports.rs when pruning enables.
//! P1-7B integration (LLD §4B) — durable, crash-safe, **source-scoped** fenced reconciliation store.
//!
//! Addresses PR #121 review findings **P0-10** and **P0-11**:
//! - **P0-10:** Persists state to disk via write-temp + `sync_all()` + atomic rename
//!   (`FileReconcileStore`), surviving process restart and reopening (`T13`).
//! - **P0-11:** Maintains an authoritative **source-scoped** fencing epoch keyed by
//!   `(tenant, source)`, so two distinct `run_id`s targeting the same source cannot
//!   both mutate/prune it (**T14**, **T15**).

use super::reconcile::{ReconcileRun, ResumeContext};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// Canonical source scope key `(tenant, source)` sharing one authoritative fence.
pub fn source_scope_key(tenant: Option<&str>, source: &str) -> String {
    match tenant {
        None => format!("0:{source}"),
        Some(t) => format!("1:{}:{t}:{source}", t.len()),
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct PersistedState {
    /// Authoritative monotonic epoch per `(tenant, source)` scope (P0-11).
    source_epochs: BTreeMap<String, u64>,
    /// Active run ID currently holding each `(tenant, source)` lease.
    source_owners: BTreeMap<String, String>,
    /// Persisted reconciliation runs keyed by `run_id`.
    runs: BTreeMap<String, ReconcileRun>,
}

/// Durable, crash-safe file-backed store using temp-write + `sync_all()` + atomic rename.
pub(crate) struct FileReconcileStore {
    path: PathBuf,
    lock: Mutex<()>,
}

impl FileReconcileStore {
    pub fn open(path: impl Into<PathBuf>) -> Result<Self, String> {
        let path = path.into();
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)
                    .map_err(|e| format!("create reconcile store dir failed: {e}"))?;
            }
        }
        Ok(Self {
            path,
            lock: Mutex::new(()),
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    fn load_state(&self) -> Result<PersistedState, String> {
        if !self.path.exists() {
            return Ok(PersistedState::default());
        }
        let raw = fs::read(&self.path)
            .map_err(|e| format!("read reconcile store '{}' failed: {e}", self.path.display()))?;
        serde_json::from_slice(&raw).map_err(|e| format!("corrupt persisted reconcile store: {e}"))
    }

    fn save_state(&self, state: &PersistedState) -> Result<(), String> {
        let bytes = serde_json::to_vec(state)
            .map_err(|e| format!("serialize reconcile store failed: {e}"))?;
        let tmp = self.path.with_extension("tmp");
        let mut f =
            File::create(&tmp).map_err(|e| format!("create reconcile temp file failed: {e}"))?;
        f.write_all(&bytes)
            .map_err(|e| format!("write reconcile temp file failed: {e}"))?;
        f.sync_all()
            .map_err(|e| format!("sync reconcile temp file failed: {e}"))?;
        drop(f);
        fs::rename(&tmp, &self.path)
            .map_err(|e| format!("atomic rename reconcile store failed: {e}"))?;
        Ok(())
    }

    /// Acquire a strictly newer authoritative epoch for `(tenant, source)` and register `run`.
    pub fn begin_run(
        &self,
        tenant: Option<&str>,
        source: &str,
        run_id: impl Into<String>,
    ) -> Result<ReconcileRun, String> {
        let _g = self.lock.lock().unwrap();
        let mut state = self.load_state()?;
        let run_id = run_id.into();
        if state.runs.contains_key(&run_id) {
            return Err(format!("reconcile run '{run_id}' already exists"));
        }
        let scope = source_scope_key(tenant, source);
        let next_epoch = state
            .source_epochs
            .get(&scope)
            .copied()
            .unwrap_or(0)
            .checked_add(1)
            .ok_or_else(|| "reconciliation epoch overflow".to_string())?;
        state.source_epochs.insert(scope.clone(), next_epoch);
        state.source_owners.insert(scope, run_id.clone());
        let run = ReconcileRun::new(run_id.clone(), next_epoch);
        state.runs.insert(run_id, run.clone());
        self.save_state(&state)?;
        Ok(run)
    }

    /// Validate `(tenant, source)` authoritative epoch AND run ownership atomically before
    /// applying a transition or destructive mutation guard (P0-11 / T14 / T15).
    pub fn update_fenced<F>(
        &self,
        tenant: Option<&str>,
        source: &str,
        run_id: &str,
        caller_epoch: u64,
        f: F,
    ) -> Result<ReconcileRun, String>
    where
        F: FnOnce(&mut ReconcileRun) -> Result<(), String>,
    {
        let _g = self.lock.lock().unwrap();
        let mut state = self.load_state()?;
        let scope = source_scope_key(tenant, source);
        let auth_epoch = state.source_epochs.get(&scope).copied().unwrap_or(0);
        let auth_owner = state.source_owners.get(&scope).map(String::as_str);
        if auth_epoch != caller_epoch || auth_owner != Some(run_id) {
            return Err("stale authoritative source reconciliation fence".into());
        }
        let run = state
            .runs
            .get_mut(run_id)
            .ok_or_else(|| format!("reconcile run '{run_id}' not found"))?;
        f(run)?;
        let out = run.clone();
        self.save_state(&state)?;
        Ok(out)
    }

    /// Resume a paused run with a strictly newer authoritative source epoch and full proof match.
    pub fn resume_fenced(&self, run_id: &str, ctx: &ResumeContext) -> Result<ReconcileRun, String> {
        let _g = self.lock.lock().unwrap();
        let mut state = self.load_state()?;
        let scope = source_scope_key(ctx.tenant.as_deref(), &ctx.source);
        let cur_epoch = state.source_epochs.get(&scope).copied().unwrap_or(0);
        if ctx.authoritative_epoch <= cur_epoch {
            return Err("stale authoritative source epoch on resume".into());
        }
        let run = state
            .runs
            .get_mut(run_id)
            .ok_or_else(|| format!("reconcile run '{run_id}' not found"))?;
        run.resume(ctx)?;
        let out = run.clone();
        state
            .source_epochs
            .insert(scope.clone(), ctx.authoritative_epoch);
        state.source_owners.insert(scope, run_id.to_string());
        self.save_state(&state)?;
        Ok(out)
    }

    pub fn load(&self, run_id: &str) -> Result<Option<ReconcileRun>, String> {
        let _g = self.lock.lock().unwrap();
        Ok(self.load_state()?.runs.get(run_id).cloned())
    }
}

#[cfg(test)]
mod tests {
    use super::super::reconcile::{CollectSummary, CompletionProof, ReconcilePhase};
    use super::*;

    fn clean_summary() -> CollectSummary {
        CollectSummary {
            truncated: false,
            partial_failures: 0,
            held_rows: 0,
            complete_key_mapping: true,
            stable_snapshot: true,
            proof: CompletionProof {
                source: "northwind".into(),
                tenant: Some("acme".into()),
                container: "orders".into(),
                snapshot_token: "snap-1".into(),
                mapping_rev: "map-1".into(),
                config_rev: "cfg-1".into(),
                dest_start_watermark: 10,
            },
        }
    }

    fn temp_store_path(name: &str) -> PathBuf {
        let mut p = std::env::temp_dir();
        p.push(format!(
            "aikoql-reconcile-{name}-{}.json",
            std::process::id()
        ));
        let _ = fs::remove_file(&p);
        p
    }

    #[test]
    fn t13_state_survives_drop_and_reopen_from_disk() {
        let path = temp_store_path("restart");
        {
            let store = FileReconcileStore::open(&path).unwrap();
            let r1 = store.begin_run(Some("acme"), "northwind", "run-1").unwrap();
            assert_eq!(r1.fencing_epoch, 1);
            store
                .update_fenced(Some("acme"), "northwind", "run-1", 1, |r| {
                    r.seal(1, &clean_summary())
                })
                .unwrap();
        }
        // Reopen a brand-new store instance from disk (simulating process restart).
        let reopened = FileReconcileStore::open(&path).unwrap();
        let loaded = reopened.load("run-1").unwrap().unwrap();
        assert_eq!(loaded.phase, ReconcilePhase::Sealed);
        assert_eq!(loaded.fencing_epoch, 1);
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn t14_t15_two_distinct_runs_share_source_fence_and_stale_worker_is_rejected() {
        let path = temp_store_path("two-runs");
        let store = FileReconcileStore::open(&path).unwrap();
        let r1 = store.begin_run(Some("acme"), "northwind", "run-A").unwrap();
        assert_eq!(r1.fencing_epoch, 1);
        store
            .update_fenced(Some("acme"), "northwind", "run-A", 1, |r| {
                r.seal(1, &clean_summary())
            })
            .unwrap();

        // A second distinct run_id for the SAME (tenant, source) supersedes run-A.
        let r2 = store.begin_run(Some("acme"), "northwind", "run-B").unwrap();
        assert_eq!(r2.fencing_epoch, 2);

        // Stale run-A attempting any mutation/pruning guard MUST fail loudly.
        assert!(store
            .update_fenced(Some("acme"), "northwind", "run-A", 1, |r| {
                r.start_reconcile(1)
            })
            .is_err());

        // run-B holds the authoritative fence and succeeds.
        let r2_sealed = store
            .update_fenced(Some("acme"), "northwind", "run-B", 2, |r| {
                r.seal(2, &clean_summary())
            })
            .unwrap();
        assert_eq!(r2_sealed.phase, ReconcilePhase::Sealed);
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn red_team_corrupt_file_fails_loudly() {
        let path = temp_store_path("corrupt");
        fs::write(&path, b"{not-valid-json").unwrap();
        let store = FileReconcileStore::open(&path).unwrap();
        assert!(store.load("x").is_err());
        assert!(store.begin_run(Some("acme"), "northwind", "x").is_err());
        let _ = fs::remove_file(&path);
    }
}
