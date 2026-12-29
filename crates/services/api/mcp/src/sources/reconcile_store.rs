#![allow(dead_code)] // P1-7b file-backed prototype; NOT authoritative or crash-safe until moved into kernel WriteBatch.
//! P1-7B (LLD §4B) — **non-authoritative file-backed prototype** for per-run / per-fence
//! reconciliation state (preserves **R2-12** reduction in whole-store write amplification).
//!
//! **Honest scope warning (R2-09, R2-10, R2-11, R3-04):**
//! This file-backed prototype performs separate file replacements for run and fence records.
//! It MUST NOT be described as crash-safe, cross-process fenced, or authoritative in production.
//! Production activation requires persisting reconciliation metadata and fencing epochs inside
//! the kernel's single-`WriteBatch` transactional commit boundary alongside `imports.rs` tombstones.
//!
//! Addressed in this prototype:
//! - **R2-12:** Per-run (`runs/<sha256(run_id)>.json`) and per-fence (`fences/<sha256(scope)>.json`)
//!   files so updating one run never reads or rewrites unrelated historical runs.
//! - **R3-04 (partial):** Best-effort rollback when fence persistence fails after writing a run
//!   file in `begin_run` / `resume_fenced`, verified by injected-failure test (does NOT replace
//!   true multi-record kernel transaction atomicity).
//! - **R3-05:** Validates loaded `run.run_id` and `run.fencing_epoch` against the authoritative
//!   fence **before** invoking mutation callbacks, and rejects callbacks that mutate immutable
//!   `run_id`, `fencing_epoch`, or sealed proof scope before persisting.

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

/// Non-authoritative per-run / per-fence file prototype (no whole-store rewrite — R2-12).
pub(crate) struct FileReconcileStore {
    root: PathBuf,
    lock: Mutex<()>,
    #[cfg(test)]
    fail_next_fence_write: std::sync::atomic::AtomicBool,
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
            #[cfg(test)]
            fail_next_fence_write: std::sync::atomic::AtomicBool::new(false),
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

    fn maybe_write_fence(&self, path: &Path, val: &SourceFenceRecord) -> Result<(), String> {
        #[cfg(test)]
        if self
            .fail_next_fence_write
            .swap(false, std::sync::atomic::Ordering::SeqCst)
        {
            return Err("injected fence write failure (R3-04)".into());
        }
        Self::write_atomic(path, val)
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

    /// Acquire a strictly newer epoch for `(tenant, source)` and persist that source's fence
    /// record plus the new run record (R2-12). Rolls back the run file if fence write fails (R3-04).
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
        if let Err(e) = self.maybe_write_fence(&f_path, &next_fence) {
            // Best-effort rollback of unreferenced run file (R3-04).
            let _ = fs::remove_file(&r_path);
            return Err(e);
        }
        Ok(run)
    }

    /// Validate `(tenant, source)` fence AND loaded run's immutable identity/epoch before
    /// invoking `f`, and reject any callback attempting to mutate immutable fields (R3-05).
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
        // R3-05: validate loaded run identity and epoch BEFORE invoking mutation callback.
        if run.run_id != run_id || run.fencing_epoch != caller_epoch {
            return Err("loaded reconcile run identity or epoch mismatches fence (R3-05)".into());
        }
        let orig_run_id = run.run_id.clone();
        let orig_epoch = run.fencing_epoch;
        let orig_proof_scope = run
            .proof
            .as_ref()
            .map(|p| (p.source.clone(), p.tenant.clone(), p.container.clone()));
        f(&mut run)?;
        // R3-05: reject any callback attempt to mutate immutable identity/fencing metadata.
        if run.run_id != orig_run_id || run.fencing_epoch != orig_epoch {
            return Err(
                "mutation callback attempted to alter immutable run_id or fencing_epoch (R3-05)"
                    .into(),
            );
        }
        if let Some(expected_scope) = orig_proof_scope {
            let new_scope = run
                .proof
                .as_ref()
                .map(|p| (p.source.clone(), p.tenant.clone(), p.container.clone()));
            if new_scope != Some(expected_scope) {
                return Err(
                    "mutation callback attempted to alter immutable sealed proof scope (R3-05)"
                        .into(),
                );
            }
        }
        Self::write_atomic(&r_path, &run)?;
        Ok(run)
    }

    /// Resume a paused run with a strictly newer source epoch and full proof match.
    /// Restores previous run file contents if fence write fails (R3-04 best-effort rollback).
    pub fn resume_fenced(&self, run_id: &str, ctx: &ResumeContext) -> Result<ReconcileRun, String> {
        let _g = self.lock.lock().unwrap();
        let f_path = self.fence_path(ctx.tenant.as_deref(), &ctx.source);
        let cur_fence: SourceFenceRecord = Self::read_opt(&f_path)?.unwrap_or_default();
        if ctx.authoritative_epoch <= cur_fence.epoch {
            return Err("stale authoritative source epoch on resume".into());
        }
        let r_path = self.run_path(run_id);
        let prev_run: ReconcileRun = Self::read_opt(&r_path)?
            .ok_or_else(|| format!("reconcile run '{run_id}' not found"))?;
        if prev_run.run_id != run_id {
            return Err("loaded reconcile run_id mismatch on resume (R3-05)".into());
        }
        let mut run = prev_run.clone();
        run.resume(ctx)?;
        let next_fence = SourceFenceRecord {
            epoch: ctx.authoritative_epoch,
            owner_run_id: run_id.to_string(),
        };
        Self::write_atomic(&r_path, &run)?;
        if let Err(e) = self.maybe_write_fence(&f_path, &next_fence) {
            // Best-effort restore of previous run file on fence persistence failure (R3-04).
            let _ = Self::write_atomic(&r_path, &prev_run);
            return Err(e);
        }
        Ok(run)
    }

    pub fn load(&self, run_id: &str) -> Result<Option<ReconcileRun>, String> {
        let _g = self.lock.lock().unwrap();
        Self::read_opt(&self.run_path(run_id))
    }
}

/// Immutable scope bound to a reconciliation run at creation (R4-05).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct RunScope {
    pub tenant: Option<String>,
    pub source: String,
    pub container: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct BoundRunRecord {
    scope: RunScope,
    run: ReconcileRun,
}

/// Typed reconciliation tombstone command validating KOID, expected canonical version,
/// run ID, immutable scope, and authoritative epoch in one commit boundary (R4-06).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ReconcileTombstoneCmd {
    pub run_id: String,
    pub tenant: Option<String>,
    pub source: String,
    pub container: String,
    pub epoch: u64,
    pub target_koid: aikoql_kernel::KOID,
    pub expected_version: u64,
}

/// Authoritative, single-`WriteBatch` transactional reconciliation store
/// (R2-09, R2-11, R2-12, R3-04, R4-04, R4-05, R4-06).
pub(crate) struct TransactionalReconcileStore {
    engine: std::sync::Arc<dyn aikoql_kernel::StorageEngine>,
    commit_lock: std::sync::Arc<Mutex<()>>,
}

impl TransactionalReconcileStore {
    pub fn new(
        engine: std::sync::Arc<dyn aikoql_kernel::StorageEngine>,
        commit_lock: std::sync::Arc<Mutex<()>>,
    ) -> Self {
        Self {
            engine,
            commit_lock,
        }
    }

    fn run_key(run_id: &str) -> Vec<u8> {
        format!("rr/{}", hash_name(run_id)).into_bytes()
    }

    fn fence_key(tenant: Option<&str>, source: &str) -> Vec<u8> {
        format!("rf/{}", hash_name(&source_scope_key(tenant, source))).into_bytes()
    }

    fn read_json<T: for<'de> Deserialize<'de>>(&self, key: &[u8]) -> Result<Option<T>, String> {
        let Some(raw) = self
            .engine
            .get(key)
            .map_err(|e| format!("storage read failed: {e}"))?
        else {
            return Ok(None);
        };
        serde_json::from_slice(&raw)
            .map(Some)
            .map_err(|e| format!("corrupt transactional reconcile record: {e}"))
    }

    fn verify_proof_matches_scope(run: &ReconcileRun, scope: &RunScope) -> Result<(), String> {
        if let Some(ref proof) = run.proof {
            if proof.tenant != scope.tenant
                || proof.source != scope.source
                || proof.container != scope.container
            {
                return Err(
                    "completion proof scope does not match immutable run scope (R4-05)".into(),
                );
            }
        }
        Ok(())
    }

    fn verify_active_reconcile_gate(
        &self,
        tenant: Option<&str>,
        source: &str,
        container: &str,
        run_id: &str,
        caller_epoch: u64,
    ) -> Result<(Vec<u8>, BoundRunRecord), String> {
        let f_key = Self::fence_key(tenant, source);
        let Some(fence) = self.read_json::<SourceFenceRecord>(&f_key)? else {
            return Err("missing authoritative source reconciliation fence".into());
        };
        if fence.epoch != caller_epoch || fence.owner_run_id != run_id {
            return Err("stale worker blocked from conditional deletion (R2-11)".into());
        }
        let r_key = Self::run_key(run_id);
        let rec = self
            .read_json::<BoundRunRecord>(&r_key)?
            .ok_or_else(|| format!("reconcile run '{run_id}' not found"))?;
        if rec.scope.tenant.as_deref() != tenant
            || rec.scope.source != source
            || rec.scope.container != container
        {
            return Err(
                "reconciliation delete scope mismatches immutable run scope (R4-05)".into(),
            );
        }
        if rec.run.run_id != run_id || rec.run.fencing_epoch != caller_epoch {
            return Err("loaded reconcile run identity or epoch mismatches fence (R3-05)".into());
        }
        if rec.run.phase != super::reconcile::ReconcilePhase::Reconcile {
            return Err(format!(
                "destructive pruning rejected in phase {:?} (R4-04: requires Reconcile)",
                rec.run.phase
            ));
        }
        if rec.run.proof.is_none() || rec.run.prune_skipped.is_some() {
            return Err(
                "destructive pruning rejected without valid sealed completion proof (R4-04)".into(),
            );
        }
        Self::verify_proof_matches_scope(&rec.run, &rec.scope)?;
        Ok((r_key, rec))
    }

    /// Atomically acquire a strictly newer epoch and commit bound `(scope, run)` + fence in one
    /// `WriteBatch` (R3-04, R4-05).
    pub fn begin_run_scoped(
        &self,
        tenant: Option<&str>,
        source: &str,
        container: &str,
        run_id: impl Into<String>,
    ) -> Result<ReconcileRun, String> {
        let _g = self.commit_lock.lock().unwrap();
        let run_id = run_id.into();
        let r_key = Self::run_key(&run_id);
        if self
            .engine
            .get(&r_key)
            .map_err(|e| e.to_string())?
            .is_some()
        {
            return Err(format!("reconcile run '{run_id}' already exists"));
        }
        let f_key = Self::fence_key(tenant, source);
        let cur_fence: SourceFenceRecord = self.read_json(&f_key)?.unwrap_or_default();
        let next_epoch = cur_fence
            .epoch
            .checked_add(1)
            .ok_or_else(|| "reconciliation epoch overflow".to_string())?;
        let run = ReconcileRun::new(run_id.clone(), next_epoch);
        let rec = BoundRunRecord {
            scope: RunScope {
                tenant: tenant.map(str::to_string),
                source: source.to_string(),
                container: container.to_string(),
            },
            run: run.clone(),
        };
        let next_fence = SourceFenceRecord {
            epoch: next_epoch,
            owner_run_id: run_id,
        };
        let mut batch = aikoql_kernel::WriteBatch::default();
        batch
            .puts
            .push((r_key, serde_json::to_vec(&rec).map_err(|e| e.to_string())?));
        batch.puts.push((
            f_key,
            serde_json::to_vec(&next_fence).map_err(|e| e.to_string())?,
        ));
        self.engine
            .write_batch(&batch)
            .map_err(|e| format!("atomic begin_run WriteBatch failed: {e}"))?;
        Ok(run)
    }

    /// Typed state-transition command: seal a completed `Collect` phase (R6-06).
    pub fn seal_fenced(
        &self,
        tenant: Option<&str>,
        source: &str,
        run_id: &str,
        caller_epoch: u64,
        summary: &super::reconcile::CollectSummary,
    ) -> Result<ReconcileRun, String> {
        self.update_fenced(tenant, source, run_id, caller_epoch, |run| {
            run.seal(caller_epoch, summary)
        })
    }

    /// Typed state-transition command: advance `Sealed` → `Reconcile` (R6-06).
    pub fn start_reconcile_fenced(
        &self,
        tenant: Option<&str>,
        source: &str,
        run_id: &str,
        caller_epoch: u64,
    ) -> Result<ReconcileRun, String> {
        self.update_fenced(tenant, source, run_id, caller_epoch, |run| {
            run.start_reconcile(caller_epoch)
        })
    }

    /// Typed state-transition command: pause an active run (R6-06).
    pub fn pause_fenced(
        &self,
        tenant: Option<&str>,
        source: &str,
        run_id: &str,
        caller_epoch: u64,
    ) -> Result<ReconcileRun, String> {
        self.update_fenced(tenant, source, run_id, caller_epoch, |run| {
            run.pause(caller_epoch)
        })
    }

    /// Typed state-transition command: complete an active run (R6-06).
    pub fn finish_fenced(
        &self,
        tenant: Option<&str>,
        source: &str,
        run_id: &str,
        caller_epoch: u64,
    ) -> Result<ReconcileRun, String> {
        self.update_fenced(tenant, source, run_id, caller_epoch, |run| {
            run.finish(caller_epoch)
        })
    }

    /// Typed state-transition command: abort an unsealed run (R6-06).
    pub fn abort_fenced(
        &self,
        tenant: Option<&str>,
        source: &str,
        run_id: &str,
        caller_epoch: u64,
    ) -> Result<ReconcileRun, String> {
        self.update_fenced(tenant, source, run_id, caller_epoch, |run| {
            run.abort(caller_epoch)
        })
    }

    /// Private generic transition engine — callers outside this module must use the typed
    /// commands above so direct phase/proof/counter mutation is impossible (R6-06).
    fn update_fenced<F>(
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
        let _g = self.commit_lock.lock().unwrap();
        let f_key = Self::fence_key(tenant, source);
        let Some(fence) = self.read_json::<SourceFenceRecord>(&f_key)? else {
            return Err("missing authoritative source reconciliation fence".into());
        };
        if fence.epoch != caller_epoch || fence.owner_run_id != run_id {
            return Err("stale authoritative source reconciliation fence".into());
        }
        let r_key = Self::run_key(run_id);
        let mut rec = self
            .read_json::<BoundRunRecord>(&r_key)?
            .ok_or_else(|| format!("reconcile run '{run_id}' not found"))?;
        if rec.scope.tenant.as_deref() != tenant || rec.scope.source != source {
            return Err("reconcile update scope mismatches immutable run scope (R4-05)".into());
        }
        if rec.run.run_id != run_id || rec.run.fencing_epoch != caller_epoch {
            return Err("loaded reconcile run identity or epoch mismatches fence (R3-05)".into());
        }
        let orig_run_id = rec.run.run_id.clone();
        let orig_epoch = rec.run.fencing_epoch;
        let orig_proof = rec.run.proof.clone();
        f(&mut rec.run)?;
        if rec.run.run_id != orig_run_id || rec.run.fencing_epoch != orig_epoch {
            return Err(
                "mutation callback attempted to alter immutable run_id or fencing_epoch (R3-05)"
                    .into(),
            );
        }
        if orig_proof.is_some() && rec.run.proof != orig_proof {
            return Err(
                "mutation callback attempted to alter sealed completion proof (R4-05)".into(),
            );
        }
        Self::verify_proof_matches_scope(&rec.run, &rec.scope)?;
        let mut batch = aikoql_kernel::WriteBatch::default();
        batch
            .puts
            .push((r_key, serde_json::to_vec(&rec).map_err(|e| e.to_string())?));
        self.engine
            .write_batch(&batch)
            .map_err(|e| format!("atomic update_fenced WriteBatch failed: {e}"))?;
        Ok(rec.run)
    }

    /// Ordinary resume for the **current persisted fence owner only** (R5-07):
    /// - Rejects any paused run that has been superseded by a newer owner (even if caller supplies
    ///   a higher epoch).
    /// - Allocates the next authoritative epoch strictly inside the transaction instead of
    ///   trusting a caller-supplied epoch.
    pub fn resume_fenced(&self, run_id: &str, ctx: &ResumeContext) -> Result<ReconcileRun, String> {
        let _g = self.commit_lock.lock().unwrap();
        let r_key = Self::run_key(run_id);
        let mut rec = self
            .read_json::<BoundRunRecord>(&r_key)?
            .ok_or_else(|| format!("reconcile run '{run_id}' not found"))?;
        if rec.run.run_id != run_id {
            return Err("loaded reconcile run_id mismatch on resume (R3-05)".into());
        }
        if ctx.tenant != rec.scope.tenant
            || ctx.source != rec.scope.source
            || ctx.container != rec.scope.container
        {
            return Err("resume context scope mismatches immutable run scope (R4-05)".into());
        }
        let f_key = Self::fence_key(rec.scope.tenant.as_deref(), &rec.scope.source);
        let Some(cur_fence) = self.read_json::<SourceFenceRecord>(&f_key)? else {
            return Err("missing authoritative source reconciliation fence on resume".into());
        };
        if cur_fence.owner_run_id != run_id || cur_fence.epoch != rec.run.fencing_epoch {
            return Err("paused run has been superseded; ordinary resume refused (R5-07)".into());
        }
        let next_epoch = cur_fence
            .epoch
            .checked_add(1)
            .ok_or_else(|| "reconciliation epoch overflow".to_string())?;
        let mut internal_ctx = ctx.clone();
        internal_ctx.authoritative_epoch = next_epoch;
        rec.run.resume(&internal_ctx)?;
        let next_fence = SourceFenceRecord {
            epoch: next_epoch,
            owner_run_id: run_id.to_string(),
        };
        let mut batch = aikoql_kernel::WriteBatch::default();
        batch
            .puts
            .push((r_key, serde_json::to_vec(&rec).map_err(|e| e.to_string())?));
        batch.puts.push((
            f_key,
            serde_json::to_vec(&next_fence).map_err(|e| e.to_string())?,
        ));
        self.engine
            .write_batch(&batch)
            .map_err(|e| format!("atomic resume_fenced WriteBatch failed: {e}"))?;
        Ok(rec.run)
    }

    /// Canonical storage key derived **exclusively** from `KOID` (never caller-supplied — R5-04).
    #[cfg(test)]
    pub(crate) fn canonical_test_obj_key(koid: &aikoql_kernel::KOID) -> Vec<u8> {
        let mut out = Vec::with_capacity(4 + 16);
        out.extend_from_slice(b"obj/");
        out.extend_from_slice(&koid.0);
        out
    }

    /// **Test-only storage prototype** verifying authoritative fence, immutable scope, `Reconcile`
    /// phase, sealed proof, canonical `encode_ko_wire`/`decode_ko_wire` identity + expected
    /// version, and atomic `pruned_count` + deletion inside one `WriteBatch` (R5-04, R5-05, R5-06).
    ///
    /// Production canonical tombstones MUST flow through `Kernel::forget` (with lifecycle, auth,
    /// audit, journal, usage, and index maintenance) inside a single held commit pipeline.
    #[cfg(test)]
    pub fn reconcile_tombstone_fenced(
        &self,
        cmd: &ReconcileTombstoneCmd,
    ) -> Result<ReconcileRun, String> {
        let _g = self.commit_lock.lock().unwrap();
        let (r_key, mut rec) = self.verify_active_reconcile_gate(
            cmd.tenant.as_deref(),
            &cmd.source,
            &cmd.container,
            &cmd.run_id,
            cmd.epoch,
        )?;
        // R5-04: derive target key exclusively from cmd.target_koid (no caller-supplied object_key).
        let object_key = Self::canonical_test_obj_key(&cmd.target_koid);
        let Some(raw_obj) = self
            .engine
            .get(&object_key)
            .map_err(|e| format!("read target object failed: {e}"))?
        else {
            return Err("reconciliation tombstone target object not found".into());
        };
        // R5-05: decode real canonical KnowledgeObject via codec::decode_ko_wire (never raw [0..8]).
        let ko = aikoql_kernel::knowledge::codec::decode_ko_wire(&raw_obj)
            .map_err(|e| format!("canonical object decode failed: {e}"))?;
        if ko.koid != cmd.target_koid {
            return Err(format!(
                "canonical target KOID mismatch (stored {}, cmd {}) (R5-04)",
                ko.koid.to_hex(),
                cmd.target_koid.to_hex()
            ));
        }
        if ko.version != cmd.expected_version {
            return Err(format!(
                "canonical object {} modified after scan (stored v{}, expected v{})",
                cmd.target_koid.to_hex(),
                ko.version,
                cmd.expected_version
            ));
        }
        rec.run.pruned_count = rec
            .run
            .pruned_count
            .checked_add(1)
            .ok_or_else(|| "pruned_count overflow".to_string())?;
        let mut batch = aikoql_kernel::WriteBatch::default();
        batch.dels.push(object_key);
        batch
            .puts
            .push((r_key, serde_json::to_vec(&rec).map_err(|e| e.to_string())?));
        self.engine
            .write_batch(&batch)
            .map_err(|e| format!("atomic reconcile tombstone WriteBatch failed: {e}"))?;
        Ok(rec.run)
    }

    #[cfg(test)]
    pub fn conditional_delete_fenced(
        &self,
        tenant: Option<&str>,
        source: &str,
        run_id: &str,
        caller_epoch: u64,
        target_key: &[u8],
    ) -> Result<(), String> {
        let _g = self.commit_lock.lock().unwrap();
        let _ =
            self.verify_active_reconcile_gate(tenant, source, "orders", run_id, caller_epoch)?;
        let mut batch = aikoql_kernel::WriteBatch::default();
        batch.dels.push(target_key.to_vec());
        self.engine
            .write_batch(&batch)
            .map_err(|e| format!("fenced conditional delete failed: {e}"))?;
        Ok(())
    }

    pub fn load(&self, run_id: &str) -> Result<Option<ReconcileRun>, String> {
        let _g = self.commit_lock.lock().unwrap();
        Ok(self
            .read_json::<BoundRunRecord>(&Self::run_key(run_id))?
            .map(|r| r.run))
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

    #[test]
    fn r3_04_begin_and_resume_roll_back_on_injected_fence_write_failure() {
        let dir = temp_store_dir("r3-04");
        let store = FileReconcileStore::open(&dir).unwrap();

        // 1. Inject failure between run write and fence write in begin_run -> run file removed.
        store
            .fail_next_fence_write
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let err = store
            .begin_run(Some("acme"), "northwind", "run-fail-begin")
            .expect_err("injected fence write failure must surface");
        assert!(err.contains("R3-04"));
        assert!(!store.run_path("run-fail-begin").exists());
        assert!(store.load("run-fail-begin").unwrap().is_none());

        // 2. Setup a valid paused run, then inject failure during resume_fenced -> previous state restored.
        let r = store
            .begin_run(Some("acme"), "northwind", "run-resume-rb")
            .unwrap();
        assert_eq!(r.fencing_epoch, 1);
        store
            .update_fenced(Some("acme"), "northwind", "run-resume-rb", 1, |run| {
                run.seal(1, &clean_summary())?;
                run.pause(1)
            })
            .unwrap();
        store
            .fail_next_fence_write
            .store(true, std::sync::atomic::Ordering::SeqCst);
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
        assert!(store.resume_fenced("run-resume-rb", &ctx).is_err());
        let after = store.load("run-resume-rb").unwrap().unwrap();
        assert_eq!(after.phase, ReconcilePhase::Paused);
        assert_eq!(after.fencing_epoch, 1);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn r3_05_update_fenced_validates_loaded_identity_and_blocks_immutable_mutation() {
        let dir = temp_store_dir("r3-05");
        let store = FileReconcileStore::open(&dir).unwrap();
        let r = store.begin_run(Some("acme"), "northwind", "run-1").unwrap();
        assert_eq!(r.fencing_epoch, 1);
        store
            .update_fenced(Some("acme"), "northwind", "run-1", 1, |run| {
                run.seal(1, &clean_summary())
            })
            .unwrap();

        // 1. Callback trying to mutate immutable run_id, fencing_epoch, or sealed proof scope is rejected.
        assert!(store
            .update_fenced(Some("acme"), "northwind", "run-1", 1, |run| {
                run.run_id = "hijacked".into();
                Ok(())
            })
            .is_err());
        assert!(store
            .update_fenced(Some("acme"), "northwind", "run-1", 1, |run| {
                run.fencing_epoch = 999;
                Ok(())
            })
            .is_err());
        assert!(store
            .update_fenced(Some("acme"), "northwind", "run-1", 1, |run| {
                run.proof.as_mut().unwrap().container = "other-table".into();
                Ok(())
            })
            .is_err());
        let persisted = store.load("run-1").unwrap().unwrap();
        assert_eq!(persisted.run_id, "run-1");
        assert_eq!(persisted.fencing_epoch, 1);
        assert_eq!(persisted.proof.unwrap().container, "orders");

        // 2. Tamper loaded run file's epoch -> callback must NEVER run.
        let mut tampered = store.load("run-1").unwrap().unwrap();
        tampered.fencing_epoch = 42;
        FileReconcileStore::write_atomic(&store.run_path("run-1"), &tampered).unwrap();
        let mut callback_called = false;
        let err = store
            .update_fenced(Some("acme"), "northwind", "run-1", 1, |_run| {
                callback_called = true;
                Ok(())
            })
            .expect_err("epoch mismatch between fence and loaded run must reject");
        assert!(err.contains("R3-05"));
        assert!(!callback_called);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn r2_09_r2_11_r3_04_transactional_store_concurrent_handles_and_stale_delete_blocked() {
        use aikoql_kernel::{MemoryEngine, StorageEngine, WriteBatch};
        use std::sync::Arc;

        let engine: Arc<dyn StorageEngine> = Arc::new(MemoryEngine::new());
        let commit_lock = Arc::new(Mutex::new(()));

        // R2-09: independently opened handles over shared authoritative engine.
        let handle_a =
            TransactionalReconcileStore::new(Arc::clone(&engine), Arc::clone(&commit_lock));
        let handle_b =
            TransactionalReconcileStore::new(Arc::clone(&engine), Arc::clone(&commit_lock));

        let barrier = Arc::new(std::sync::Barrier::new(2));
        let ha = TransactionalReconcileStore::new(Arc::clone(&engine), Arc::clone(&commit_lock));
        let hb = TransactionalReconcileStore::new(Arc::clone(&engine), Arc::clone(&commit_lock));
        let b1 = Arc::clone(&barrier);
        let b2 = Arc::clone(&barrier);
        let t1 = std::thread::spawn(move || {
            b1.wait();
            ha.begin_run_scoped(Some("acme"), "northwind", "orders", "race-1")
                .unwrap()
        });
        let t2 = std::thread::spawn(move || {
            b2.wait();
            hb.begin_run_scoped(Some("acme"), "northwind", "orders", "race-2")
                .unwrap()
        });
        let mut epochs = vec![
            t1.join().unwrap().fencing_epoch,
            t2.join().unwrap().fencing_epoch,
        ];
        epochs.sort_unstable();
        assert_eq!(
            epochs,
            vec![1, 2],
            "concurrent handles must acquire distinct monotonic epochs"
        );

        // R4-05 negative regression: run begun with "orders-src" MUST reject sealing/resuming with "northwind".
        let r_mismatch = handle_a
            .begin_run_scoped(Some("acme"), "orders-src", "orders", "run-mismatch")
            .unwrap();
        assert!(handle_a
            .update_fenced(
                Some("acme"),
                "orders-src",
                "run-mismatch",
                r_mismatch.fencing_epoch,
                |run| run.seal(r_mismatch.fencing_epoch, &clean_summary())
            )
            .is_err());

        // Valid takeover on matching scope ("acme", "northwind", "orders").
        let r_a = handle_a
            .begin_run_scoped(Some("acme"), "northwind", "orders", "run-A")
            .unwrap();
        let r_b = handle_b
            .begin_run_scoped(Some("acme"), "northwind", "orders", "run-B")
            .unwrap();
        assert!(r_b.fencing_epoch > r_a.fencing_epoch);

        // Seal AND start_reconcile before any destructive delete (R4-04).
        handle_b
            .update_fenced(
                Some("acme"),
                "northwind",
                "run-B",
                r_b.fencing_epoch,
                |run| {
                    run.seal(r_b.fencing_epoch, &clean_summary())?;
                    run.start_reconcile(r_b.fencing_epoch)
                },
            )
            .unwrap();

        let target = b"obj/order-42";
        let mut setup = WriteBatch::default();
        setup.puts.push((target.to_vec(), b"live-payload".to_vec()));
        engine.write_batch(&setup).unwrap();

        // Stale worker run-A tries to delete live object -> BLOCKED!
        let err = handle_a
            .conditional_delete_fenced(
                Some("acme"),
                "northwind",
                "run-A",
                r_a.fencing_epoch,
                target,
            )
            .expect_err("stale worker must be blocked from deleting live object");
        assert!(err.contains("R2-11"));
        assert!(engine.get(target).unwrap().is_some());

        // Active owner run-B in Reconcile phase with valid sealed proof deletes cleanly.
        handle_b
            .conditional_delete_fenced(
                Some("acme"),
                "northwind",
                "run-B",
                r_b.fencing_epoch,
                target,
            )
            .unwrap();
        assert!(engine.get(target).unwrap().is_none());

        // Atomic pause + resume advances run + fence together in one WriteBatch.
        handle_b
            .update_fenced(
                Some("acme"),
                "northwind",
                "run-B",
                r_b.fencing_epoch,
                |run| run.pause(r_b.fencing_epoch),
            )
            .unwrap();
        let next_epoch = r_b.fencing_epoch + 1;
        let resumed = handle_b
            .resume_fenced(
                "run-B",
                &ResumeContext {
                    authoritative_epoch: next_epoch,
                    source: "northwind".into(),
                    tenant: Some("acme".into()),
                    container: "orders".into(),
                    snapshot_token: "snap-1".into(),
                    mapping_rev: "map-1".into(),
                    config_rev: "cfg-1".into(),
                    dest_start_watermark: 10,
                },
            )
            .unwrap();
        assert_eq!(resumed.fencing_epoch, next_epoch);
        assert_eq!(resumed.phase, ReconcilePhase::Reconcile);
        assert_eq!(
            handle_a.load("run-B").unwrap().unwrap().fencing_epoch,
            next_epoch
        );
    }

    #[test]
    fn r4_04_r4_05_r4_06_mandatory_negative_tests() {
        use aikoql_kernel::knowledge::codec::encode_ko_wire;
        use aikoql_kernel::knowledge::kom::{KnowledgeObject, Metadata, SecurityDescriptor};
        use aikoql_kernel::{MemoryEngine, StorageEngine, WriteBatch, KOID};
        use std::sync::Arc;

        let engine: Arc<dyn StorageEngine> = Arc::new(MemoryEngine::new());
        let lock = Arc::new(Mutex::new(()));
        let store = TransactionalReconcileStore::new(Arc::clone(&engine), Arc::clone(&lock));

        let k_target = KOID(1u128.to_be_bytes());
        let mut ko = KnowledgeObject::new(
            k_target,
            Metadata {
                type_name: "order".into(),
                tenant: Some("acme".into()),
                schema_version: 1,
                tags: vec![],
            },
            SecurityDescriptor {
                owner: "system".into(),
                acl: vec![],
                classification: None,
            },
        );
        ko.version = 5;
        let obj_key = TransactionalReconcileStore::canonical_test_obj_key(&k_target);
        let mut init = WriteBatch::default();
        init.puts.push((obj_key.clone(), encode_ko_wire(&ko)));
        engine.write_batch(&init).unwrap();

        let make_cmd = |run_id: &str,
                        tenant: Option<&str>,
                        source: &str,
                        container: &str,
                        epoch: u64,
                        koid: KOID,
                        ver: u64| ReconcileTombstoneCmd {
            run_id: run_id.into(),
            tenant: tenant.map(str::to_string),
            source: source.into(),
            container: container.into(),
            epoch,
            target_koid: koid,
            expected_version: ver,
        };

        // 1. Deletion during Collect -> REJECTED.
        let r = store
            .begin_run_scoped(Some("acme"), "northwind", "orders", "neg-1")
            .unwrap();
        assert!(store
            .reconcile_tombstone_fenced(&make_cmd(
                "neg-1",
                Some("acme"),
                "northwind",
                "orders",
                r.fencing_epoch,
                k_target,
                5
            ))
            .is_err());

        // 2. Cross-source completion proof -> REJECTED.
        let mut bad_src = clean_summary();
        bad_src.proof.source = "other-source".into();
        assert!(store
            .update_fenced(Some("acme"), "northwind", "neg-1", r.fencing_epoch, |run| {
                run.seal(r.fencing_epoch, &bad_src)
            })
            .is_err());

        // 3. Cross-tenant completion proof -> REJECTED.
        let mut bad_tenant = clean_summary();
        bad_tenant.proof.tenant = Some("evil-tenant".into());
        assert!(store
            .update_fenced(Some("acme"), "northwind", "neg-1", r.fencing_epoch, |run| {
                run.seal(r.fencing_epoch, &bad_tenant)
            })
            .is_err());

        // 4. Incomplete source collection -> Done (no proof) -> deletion REJECTED.
        let r_inc = store
            .begin_run_scoped(Some("acme"), "northwind", "orders", "neg-incomplete")
            .unwrap();
        let mut truncated = clean_summary();
        truncated.truncated = true;
        store
            .update_fenced(
                Some("acme"),
                "northwind",
                "neg-incomplete",
                r_inc.fencing_epoch,
                |run| run.seal(r_inc.fencing_epoch, &truncated),
            )
            .unwrap();
        assert!(store
            .reconcile_tombstone_fenced(&make_cmd(
                "neg-incomplete",
                Some("acme"),
                "northwind",
                "orders",
                r_inc.fencing_epoch,
                k_target,
                5
            ))
            .is_err());

        // 5. Deletion before start_reconcile (Sealed) -> REJECTED.
        let r_ok = store
            .begin_run_scoped(Some("acme"), "northwind", "orders", "pos-1")
            .unwrap();
        store
            .update_fenced(
                Some("acme"),
                "northwind",
                "pos-1",
                r_ok.fencing_epoch,
                |run| run.seal(r_ok.fencing_epoch, &clean_summary()),
            )
            .unwrap();
        assert!(store
            .reconcile_tombstone_fenced(&make_cmd(
                "pos-1",
                Some("acme"),
                "northwind",
                "orders",
                r_ok.fencing_epoch,
                k_target,
                5
            ))
            .is_err());

        // 6. Immutable proof mutation -> REJECTED.
        assert!(store
            .update_fenced(
                Some("acme"),
                "northwind",
                "pos-1",
                r_ok.fencing_epoch,
                |run| {
                    run.proof.as_mut().unwrap().snapshot_token = "forged".into();
                    Ok(())
                }
            )
            .is_err());

        // 7. Deletion after pause -> REJECTED; cross-container resume -> REJECTED.
        store
            .update_fenced(
                Some("acme"),
                "northwind",
                "pos-1",
                r_ok.fencing_epoch,
                |run| {
                    run.start_reconcile(r_ok.fencing_epoch)?;
                    run.pause(r_ok.fencing_epoch)
                },
            )
            .unwrap();
        assert!(store
            .reconcile_tombstone_fenced(&make_cmd(
                "pos-1",
                Some("acme"),
                "northwind",
                "orders",
                r_ok.fencing_epoch,
                k_target,
                5
            ))
            .is_err());
        assert!(store
            .resume_fenced(
                "pos-1",
                &ResumeContext {
                    authoritative_epoch: r_ok.fencing_epoch + 99,
                    source: "northwind".into(),
                    tenant: Some("acme".into()),
                    container: "OTHER-CONTAINER".into(),
                    snapshot_token: "snap-1".into(),
                    mapping_rev: "map-1".into(),
                    config_rev: "cfg-1".into(),
                    dest_start_watermark: 10,
                },
            )
            .is_err());

        // Resume validly (caller epoch ignored; allocated internally as r_ok.fencing_epoch + 1).
        let resumed = store
            .resume_fenced(
                "pos-1",
                &ResumeContext {
                    authoritative_epoch: 999,
                    source: "northwind".into(),
                    tenant: Some("acme".into()),
                    container: "orders".into(),
                    snapshot_token: "snap-1".into(),
                    mapping_rev: "map-1".into(),
                    config_rev: "cfg-1".into(),
                    dest_start_watermark: 10,
                },
            )
            .unwrap();
        let ep = r_ok.fencing_epoch + 1;
        assert_eq!(
            resumed.fencing_epoch, ep,
            "epoch must be allocated internally"
        );

        // 8. R5-04: Mismatched KOID stored at canonical key -> REJECTED!
        let k_wrong = KOID(2u128.to_be_bytes());
        let mut wrong_ko = ko.clone();
        wrong_ko.koid = k_wrong;
        let mut swap = WriteBatch::default();
        swap.puts.push((obj_key.clone(), encode_ko_wire(&wrong_ko)));
        engine.write_batch(&swap).unwrap();
        let err = store
            .reconcile_tombstone_fenced(&make_cmd(
                "pos-1",
                Some("acme"),
                "northwind",
                "orders",
                ep,
                k_target,
                5,
            ))
            .expect_err("mismatched KOID must be rejected");
        assert!(err.contains("KOID mismatch"));

        // Restore real ko at obj_key.
        let mut restore = WriteBatch::default();
        restore.puts.push((obj_key.clone(), encode_ko_wire(&ko)));
        engine.write_batch(&restore).unwrap();

        // 9. Canonical object modified after scan (expected_version 4 != stored 5) -> REJECTED!
        assert!(store
            .reconcile_tombstone_fenced(&make_cmd(
                "pos-1",
                Some("acme"),
                "northwind",
                "orders",
                ep,
                k_target,
                4
            ))
            .is_err());
        assert!(engine.get(&obj_key).unwrap().is_some());

        // 10. Matching canonical KnowledgeObject + version succeeds and increments pruned_count to 1!
        let updated = store
            .reconcile_tombstone_fenced(&make_cmd(
                "pos-1",
                Some("acme"),
                "northwind",
                "orders",
                ep,
                k_target,
                5,
            ))
            .unwrap();
        assert_eq!(updated.pruned_count, 1);
        assert!(engine.get(&obj_key).unwrap().is_none());

        // 11. Deletion after completion (Done) -> REJECTED.
        store
            .update_fenced(Some("acme"), "northwind", "pos-1", ep, |run| run.finish(ep))
            .unwrap();
        assert!(store
            .reconcile_tombstone_fenced(&make_cmd(
                "pos-1",
                Some("acme"),
                "northwind",
                "orders",
                ep,
                k_target,
                5
            ))
            .is_err());
    }

    /// R5-07: An older paused run superseded by a newer owner MUST NOT reclaim ownership via
    /// ordinary `resume_fenced`, even when supplying a higher epoch.
    #[test]
    fn r5_07_superseded_paused_run_cannot_resume_with_higher_caller_epoch() {
        use aikoql_kernel::{MemoryEngine, StorageEngine};
        use std::sync::Arc;

        let engine: Arc<dyn StorageEngine> = Arc::new(MemoryEngine::new());
        let lock = Arc::new(Mutex::new(()));
        let store = TransactionalReconcileStore::new(engine, lock);

        let r1 = store
            .begin_run_scoped(Some("acme"), "northwind", "orders", "old-run")
            .unwrap();
        store
            .update_fenced(
                Some("acme"),
                "northwind",
                "old-run",
                r1.fencing_epoch,
                |run| {
                    run.seal(r1.fencing_epoch, &clean_summary())?;
                    run.start_reconcile(r1.fencing_epoch)?;
                    run.pause(r1.fencing_epoch)
                },
            )
            .unwrap();

        // Newer run supersedes old-run.
        let r2 = store
            .begin_run_scoped(Some("acme"), "northwind", "orders", "new-run")
            .unwrap();
        assert!(r2.fencing_epoch > r1.fencing_epoch);

        // Old paused run tries to hijack ownership with caller-supplied epoch 9999 -> REJECTED!
        let err = store
            .resume_fenced(
                "old-run",
                &ResumeContext {
                    authoritative_epoch: 9_999,
                    source: "northwind".into(),
                    tenant: Some("acme".into()),
                    container: "orders".into(),
                    snapshot_token: "snap-1".into(),
                    mapping_rev: "map-1".into(),
                    config_rev: "cfg-1".into(),
                    dest_start_watermark: 10,
                },
            )
            .expect_err("superseded paused run must not reclaim ownership via ordinary resume");
        assert!(err.contains("R5-07"));
        assert_eq!(
            store.load("new-run").unwrap().unwrap().fencing_epoch,
            r2.fencing_epoch
        );

        // R6-06: Typed commands seal -> start_reconcile -> finish cannot reopen a Done run.
        store
            .seal_fenced(
                Some("acme"),
                "northwind",
                "new-run",
                r2.fencing_epoch,
                &clean_summary(),
            )
            .unwrap();
        store
            .start_reconcile_fenced(Some("acme"), "northwind", "new-run", r2.fencing_epoch)
            .unwrap();
        store
            .finish_fenced(Some("acme"), "northwind", "new-run", r2.fencing_epoch)
            .unwrap();
        assert!(store
            .start_reconcile_fenced(Some("acme"), "northwind", "new-run", r2.fencing_epoch)
            .is_err());
        assert!(store
            .seal_fenced(
                Some("acme"),
                "northwind",
                "new-run",
                r2.fencing_epoch,
                &clean_summary(),
            )
            .is_err());
        assert!(store
            .pause_fenced(Some("acme"), "northwind", "new-run", r2.fencing_epoch)
            .is_err());
    }

    /// Child helper invoked by `r2_10_abrupt_sigkill_preserves_committed_state` via subprocess.
    /// Exits immediately as a no-op when `AIKOQL_RECONCILE_CRASH_DIR` is unset.
    #[test]
    fn r2_10_sigkill_child_helper() {
        let Ok(dir) = std::env::var("AIKOQL_RECONCILE_CRASH_DIR") else {
            return;
        };
        let store = FileReconcileStore::open(&dir).unwrap();
        let r = store
            .begin_run(Some("acme"), "northwind", "run-crash")
            .unwrap();
        assert_eq!(r.fencing_epoch, 1);
        store
            .update_fenced(Some("acme"), "northwind", "run-crash", 1, |run| {
                run.seal(1, &clean_summary())
            })
            .unwrap();
        // Simulate an in-flight temp write interrupted by abrupt SIGKILL.
        let tmp = store.run_path("run-crash").with_extension("json.tmp");
        fs::write(&tmp, b"{half-written-before-sigkill").unwrap();
        use std::io::Write;
        println!("READY");
        let _ = std::io::stdout().flush();
        std::thread::sleep(std::time::Duration::from_secs(30));
    }

    /// R2-10: Abrupt process termination (`SIGKILL`) drill verifying committed run + fence
    /// survive while an unfinished `.json.tmp` file is ignored on reopen.
    #[test]
    fn r2_10_abrupt_sigkill_preserves_committed_state() {
        use std::io::{BufRead, BufReader};
        use std::process::{Command, Stdio};

        let dir = temp_store_dir("sigkill");
        fs::create_dir_all(&dir).unwrap();
        let exe = std::env::current_exe().unwrap();
        let mut child = Command::new(exe)
            .arg("--exact")
            .arg("sources::reconcile_store::tests::r2_10_sigkill_child_helper")
            .arg("--nocapture")
            .env("AIKOQL_RECONCILE_CRASH_DIR", &dir)
            .stdout(Stdio::piped())
            .spawn()
            .expect("spawn crash-drill child process");

        let stdout = child.stdout.take().unwrap();
        let mut lines = BufReader::new(stdout).lines();
        let mut saw_ready = false;
        while let Some(Ok(line)) = lines.next() {
            if line.trim() == "READY" {
                saw_ready = true;
                break;
            }
        }
        assert!(saw_ready, "child helper must signal READY before SIGKILL");

        // Abrupt kill (SIGKILL on Unix) — no Drop handlers, no clean shutdown!
        child.kill().expect("send SIGKILL to child");
        let status = child.wait().expect("reap killed child");
        assert!(!status.success(), "SIGKILL must terminate abnormally");

        let reopened = FileReconcileStore::open(&dir).unwrap();
        let loaded = reopened
            .load("run-crash")
            .unwrap()
            .expect("committed run must survive SIGKILL");
        assert_eq!(loaded.phase, ReconcilePhase::Sealed);
        assert_eq!(loaded.fencing_epoch, 1);
        assert!(reopened
            .run_path("run-crash")
            .with_extension("json.tmp")
            .exists());
        let _ = fs::remove_dir_all(&dir);
    }
}
