#![allow(dead_code)] // P1-7b durable per-run/per-fence reconciliation store; live imports.rs wiring pending.
//! P1-7B integration (LLD §4B) — durable, crash-safe, **source-scoped** fenced reconciliation store
//! with **per-run and per-fence files** (no whole-store rewrite amplification — **R2-12**).
//!
//! Addresses PR #121 review findings **P0-10**, **P0-11**, **R2-10**, and **R2-12**:
//! - **P0-10 / R2-10:** Persists via temp-file + `sync_all()` + atomic rename + abandoned `.tmp`
//!   ignored on load; corrupt files fail loudly (**T13**).
//! - **P0-11:** Maintains an authoritative `(tenant, source)` fencing lease shared across distinct
//!   `run_id`s (**T14**, **T15**).
//! - **R2-12:** Stores each run under `runs/<sha256(run_id)>.json` and each source fence under
//!   `fences/<sha256(scope)>.json`, so updating one run never reads or rewrites other runs.
//!
//! **Honest scope note (R2-09 / R2-11):** Full cross-process kernel-transaction fencing inside
//! `Kernel::forget` / `imports.rs` conditional tombstones remains OPEN for the next integration PR.

use super::reconcile::{ReconcileRun, ResumeContext};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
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

fn hash_name(input: &str) -> String {
    let mut h = Sha256::new();
    h.update(input.as_bytes());
    let digest = h.finalize();
    let mut out = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write;
        let _ = write!(out, "{b:02x}");
    }
    out
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct SourceFenceRecord {
    epoch: u64,
    owner_run_id: String,
}

/// Durable per-run / per-fence file store (zero whole-store rewrite amplification — R2-12).
pub(crate) struct FileReconcileStore {
    root: PathBuf,
    lock: Mutex<()>,
}

impl FileReconcileStore {
    pub fn open(root: impl Into<PathBuf>) -> Result<Self, String> {
        let root = root.into();
        fs::create_dir_all(root.join("runs"))
            .map_err(|e| format!("create reconcile runs dir failed: {e}"))?;
        fs::create_dir_all(root.join("fences"))
            .map_err(|e| format!("create reconcile fences dir failed: {e}"))?;
        Ok(Self {
            root,
            lock: Mutex::new(()),
        })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    fn run_path(&self, run_id: &str) -> PathBuf {
        self.root
            .join("runs")
            .join(format!("{}.json", hash_name(run_id)))
    }

    fn fence_path(&self, tenant: Option<&str>, source: &str) -> PathBuf {
        let scope = source_scope_key(tenant, source);
        self.root
            .join("fences")
            .join(format!("{}.json", hash_name(&scope)))
    }

    fn write_atomic<T: Serialize>(path: &Path, val: &T) -> Result<(), String> {
        let bytes = serde_json::to_vec(val)
            .map_err(|e| format!("serialize reconcile record failed: {e}"))?;
        let tmp = path.with_extension("json.tmp");
        let mut f =
            File::create(&tmp).map_err(|e| format!("create reconcile temp file failed: {e}"))?;
        f.write_all(&bytes)
            .map_err(|e| format!("write reconcile temp file failed: {e}"))?;
        f.sync_all()
            .map_err(|e| format!("sync reconcile temp file failed: {e}"))?;
        drop(f);
        fs::rename(&tmp, path)
            .map_err(|e| format!("atomic rename reconcile record failed: {e}"))?;
        Ok(())
    }

    fn read_opt<T: for<'de> Deserialize<'de>>(path: &Path) -> Result<Option<T>, String> {
        if !path.exists() {
            return Ok(None);
        }
        let raw = fs::read(path)
            .map_err(|e| format!("read reconcile record '{}' failed: {e}", path.display()))?;
        serde_json::from_slice(&raw).map(Some).map_err(|e| {
            format!(
                "corrupt persisted reconcile record '{}': {e}",
                path.display()
            )
        })
    }

    /// Acquire a strictly newer authoritative epoch for `(tenant, source)` and persist only
    /// that source's fence record plus the new run record (R2-12).
    pub fn begin_run(
        &self,
        tenant: Option<&str>,
        source: &str,
        run_id: impl Into<String>,
    ) -> Result<ReconcileRun, String> {
        let _g = self.lock.lock().unwrap();
        let run_id = run_id.into();
        let r_path = self.run_path(&run_id);
        if r_path.exists() {
            return Err(format!("reconcile run '{run_id}' already exists"));
        }
        let f_path = self.fence_path(tenant, source);
        let cur_fence: SourceFenceRecord = Self::read_opt(&f_path)?.unwrap_or_default();
        let next_epoch = cur_fence
            .epoch
            .checked_add(1)
            .ok_or_else(|| "reconciliation epoch overflow".to_string())?;
        let run = ReconcileRun::new(run_id.clone(), next_epoch);
        let next_fence = SourceFenceRecord {
            epoch: next_epoch,
            owner_run_id: run_id,
        };
        Self::write_atomic(&r_path, &run)?;
        Self::write_atomic(&f_path, &next_fence)?;
        Ok(run)
    }

    /// Validate `(tenant, source)` authoritative epoch AND owner run atomically before updating
    /// only this single run file (zero reads/writes to unrelated runs — R2-12).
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
        let f_path = self.fence_path(tenant, source);
        let Some(fence) = Self::read_opt::<SourceFenceRecord>(&f_path)? else {
            return Err("missing authoritative source reconciliation fence".into());
        };
        if fence.epoch != caller_epoch || fence.owner_run_id != run_id {
            return Err("stale authoritative source reconciliation fence".into());
        }
        let r_path = self.run_path(run_id);
        let mut run = Self::read_opt::<ReconcileRun>(&r_path)?
            .ok_or_else(|| format!("reconcile run '{run_id}' not found"))?;
        f(&mut run)?;
        Self::write_atomic(&r_path, &run)?;
        Ok(run)
    }

    /// Resume a paused run with a strictly newer authoritative source epoch and full proof match.
    pub fn resume_fenced(&self, run_id: &str, ctx: &ResumeContext) -> Result<ReconcileRun, String> {
        let _g = self.lock.lock().unwrap();
        let f_path = self.fence_path(ctx.tenant.as_deref(), &ctx.source);
        let cur_fence: SourceFenceRecord = Self::read_opt(&f_path)?.unwrap_or_default();
        if ctx.authoritative_epoch <= cur_fence.epoch {
            return Err("stale authoritative source epoch on resume".into());
        }
        let r_path = self.run_path(run_id);
        let mut run = Self::read_opt::<ReconcileRun>(&r_path)?
            .ok_or_else(|| format!("reconcile run '{run_id}' not found"))?;
        run.resume(ctx)?;
        let next_fence = SourceFenceRecord {
            epoch: ctx.authoritative_epoch,
            owner_run_id: run_id.to_string(),
        };
        Self::write_atomic(&r_path, &run)?;
        Self::write_atomic(&f_path, &next_fence)?;
        Ok(run)
    }

    pub fn load(&self, run_id: &str) -> Result<Option<ReconcileRun>, String> {
        let _g = self.lock.lock().unwrap();
        Self::read_opt(&self.run_path(run_id))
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

    fn temp_store_dir(name: &str) -> PathBuf {
        let mut p = std::env::temp_dir();
        p.push(format!("aikoql-reconcile-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&p);
        p
    }

    #[test]
    fn t13_state_survives_drop_reopen_and_ignores_abandoned_tmp_file() {
        let dir = temp_store_dir("restart");
        let run_tmp_path;
        {
            let store = FileReconcileStore::open(&dir).unwrap();
            let r1 = store.begin_run(Some("acme"), "northwind", "run-1").unwrap();
            assert_eq!(r1.fencing_epoch, 1);
            store
                .update_fenced(Some("acme"), "northwind", "run-1", 1, |r| {
                    r.seal(1, &clean_summary())
                })
                .unwrap();
            // Simulate a crash leaving behind an abandoned .json.tmp file.
            run_tmp_path = store.run_path("run-1").with_extension("json.tmp");
            fs::write(&run_tmp_path, b"{truncated-crash-bytes").unwrap();
        }
        let reopened = FileReconcileStore::open(&dir).unwrap();
        let loaded = reopened.load("run-1").unwrap().unwrap();
        assert_eq!(loaded.phase, ReconcilePhase::Sealed);
        assert_eq!(loaded.fencing_epoch, 1);
        assert!(run_tmp_path.exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn t14_t15_r2_12_per_run_files_share_source_fence_and_reject_stale_worker() {
        let dir = temp_store_dir("two-runs");
        let store = FileReconcileStore::open(&dir).unwrap();
        let r1 = store.begin_run(Some("acme"), "northwind", "run-A").unwrap();
        assert_eq!(r1.fencing_epoch, 1);
        store
            .update_fenced(Some("acme"), "northwind", "run-A", 1, |r| {
                r.seal(1, &clean_summary())
            })
            .unwrap();

        // Corrupt an UNRELATED historical run file; run-B must NOT read or fail on it (R2-12).
        let other = store.run_path("unrelated-old-run");
        fs::write(&other, b"{corrupt-unrelated").unwrap();

        let r2 = store.begin_run(Some("acme"), "northwind", "run-B").unwrap();
        assert_eq!(r2.fencing_epoch, 2);

        // Stale run-A attempting any mutation/pruning guard MUST fail loudly.
        assert!(store
            .update_fenced(Some("acme"), "northwind", "run-A", 1, |r| {
                r.start_reconcile(1)
            })
            .is_err());

        // run-B succeeds cleanly despite the corrupt unrelated run file.
        let r2_sealed = store
            .update_fenced(Some("acme"), "northwind", "run-B", 2, |r| {
                r.seal(2, &clean_summary())
            })
            .unwrap();
        assert_eq!(r2_sealed.phase, ReconcilePhase::Sealed);

        // Loading the corrupt unrelated file itself still fails loudly.
        assert!(store.load("unrelated-old-run").is_err());
        let _ = fs::remove_dir_all(&dir);
    }
}
