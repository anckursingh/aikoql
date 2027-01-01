//! AK-7 step 2: the physical purge of legally erased records. An erase (kernel, replicated) records its journal seq; this
//! loop sees an erase newer than the last purge and runs one flush plus a full compaction, so the erased values are in no
//! file of the storage directory. Many erases cost one purge. The purged seq is never in the replicated key space (each
//! node, a standby too, purges its own files); it is kept in `{db}/PURGED`, a file no snapshot copies (snapshot_to takes
//! only the engine's pinned files), so a restart does not purge again while a restored, rebuilt or re-created store starts
//! without it and purges once. A marker above the store's newest erase is stale and ignored; a restore in place removes it.

use aikoql_kernel::Kernel;
use aikoql_storage_v2::engine::StorageAdminApi;
use serde_json::{json, Value as J};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tracing::warn;

/// The newest erase seq whose bytes this process has purged.
static PURGED: AtomicU64 = AtomicU64::new(0);
/// When the last purge finished (Unix ms; 0 = none since start): the deletion SLA is measured against it.
static PURGED_AT: AtomicU64 = AtomicU64::new(0);
/// The store directory whose `PURGED` marker this process keeps.
static DIR: std::sync::OnceLock<std::path::PathBuf> = std::sync::OnceLock::new();
/// The marker file inside the store directory.
pub(crate) const MARKER: &str = "PURGED";

/// A restore can put previously purged bytes back on disk while replaying the
/// same erase sequence. Invalidate the old marker durably before consuming the
/// pending-erasure sidecar, so the next start must physically purge those bytes.
pub(crate) fn invalidate_marker_at(dir: &std::path::Path) -> Result<(), String> {
    match std::fs::remove_file(dir.join(MARKER)) {
        Ok(()) => {
            #[cfg(unix)]
            std::fs::File::open(dir)
                .and_then(|d| d.sync_all())
                .map_err(|e| format!("sync purge marker removal in {}: {e}", dir.display()))?;
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(format!("remove purge marker in {}: {e}", dir.display())),
    }
    PURGED.store(0, Ordering::Release);
    PURGED_AT.store(0, Ordering::Release);
    Ok(())
}

fn write_marker(seq: u64) {
    let Some(dir) = DIR.get() else { return };
    let tmp = dir.join("PURGED.tmp");
    // a failed write only costs one purge at the next start
    if std::fs::write(&tmp, seq.to_string()).is_ok() {
        let _ = std::fs::rename(&tmp, dir.join(MARKER));
    }
}

/// One pass: purge when an erase is newer than the last purge. Returns the purged seq.
pub(crate) fn purge_once(k: &Kernel, admin: &dyn StorageAdminApi) -> Result<u64, String> {
    // read before purging: an erase that lands during the purge is newer and gets the next pass
    let erased = k.last_erase_seq().map_err(|e| e.to_string())?;
    if erased <= PURGED.load(Ordering::Acquire) {
        return Ok(PURGED.load(Ordering::Acquire));
    }
    let projection_pending = k
        .memory_projection_erase_pending()
        .map_err(|e| e.to_string())?;
    admin.storage_purge().map_err(|e| e.to_string())?;
    // with no consumer of the retained log (no standby connected, no archive), nothing releases it and it keeps the
    // erased frames: release it all; a standby that connects later re-bootstraps from a snapshot taken after this purge
    if crate::replication::LEADER
        .get()
        .is_some_and(|a| a.has_no_consumer())
    {
        admin
            .release_log(admin.last_seq())
            .map_err(|e| e.to_string())?;
    }
    // erased documents' uploads (recorded by the kernel on every erase path): a failure is logged and retried at the
    // next purge, never holding this one back
    if let Some(dir) = DIR.get() {
        if let Err(e) = crate::tools::doc_graph::sweep_erased_artifacts(k, &dir.to_string_lossy()) {
            warn!(
                "ak-7: erased documents' uploads not all removed (retried at the next purge): {e}"
            );
        }
    }
    // A later pass must compact out the temporary locator before reporting completion.
    if projection_pending {
        return Ok(PURGED.load(Ordering::Acquire));
    }
    PURGED.store(erased, Ordering::Release);
    PURGED_AT.store(crate::archive::now_ms(), Ordering::Release);
    write_marker(erased);
    Ok(erased)
}

/// The default purge interval: a purge is a full compaction (~13 ms/MB), so every 15 minutes; the deletion SLA quotes it.
pub(crate) const DEFAULT_EVERY: Duration = Duration::from_secs(15 * 60);

/// Start the purge loop (every `AIKOQL_PURGE_MS`, default 15 min), resuming from the store's `PURGED` marker.
/// shortcut: one process-wide purged seq, so one served store per process (serve runs one).
pub(crate) fn start(kernel: Arc<Kernel>, admin: Arc<dyn StorageAdminApi>, db_dir: &str) {
    let dir = std::path::PathBuf::from(db_dir);
    let marked = std::fs::read_to_string(dir.join(MARKER))
        .ok()
        .and_then(|t| t.trim().parse::<u64>().ok())
        .unwrap_or(0);
    // never past what this store has erased: a marker above it is not this store's
    if kernel.last_erase_seq().is_ok_and(|erased| marked <= erased) {
        PURGED.store(marked, Ordering::Release);
    }
    let _ = DIR.set(dir);
    let every = std::env::var("AIKOQL_PURGE_MS")
        .ok()
        .and_then(|v| v.parse().ok())
        .map(Duration::from_millis)
        .unwrap_or(DEFAULT_EVERY);
    std::thread::spawn(move || loop {
        if let Err(e) = purge_once(&kernel, admin.as_ref()) {
            warn!("ak-7 purge failed (the erased records stay unreachable; retrying): {e}");
        }
        std::thread::sleep(every);
    });
}

/// The newest erase seq whose bytes this node has purged (the archive snapshots again after it moves).
pub(crate) fn purged() -> u64 {
    PURGED.load(Ordering::Acquire)
}

/// `purge_status`: the newest erase, the newest purged erase, and whether a purge is still due.
pub(crate) fn tool_purge_status(k: &Kernel) -> Result<J, String> {
    let erased = k.last_erase_seq().map_err(|e| e.to_string())?;
    let purged = PURGED.load(Ordering::Acquire);
    let at = PURGED_AT.load(Ordering::Acquire);
    Ok(
        json!({"erased": erased, "purged": purged, "pending": erased > purged, "purged_at_ms": (at > 0).then_some(at)}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use aikoql_kernel::{ForgetMode, Metadata, RememberRequest, Subject, SystemClock, Value};
    use aikoql_storage_v2::AikoqlStorageEngineV2;

    #[test]
    fn purge_waits_for_managed_memory_cleanup_acknowledgment() {
        let dir = tempfile::tempdir().unwrap();
        let storage = Arc::new(AikoqlStorageEngineV2::open(dir.path()).unwrap());
        let k = Kernel::open(storage.clone(), Arc::new(SystemClock), 7).unwrap();
        let owner = Subject::new("alice");
        let mut req = RememberRequest::create(
            owner.clone(),
            Metadata {
                type_name: "Memory".into(),
                tenant: None,
                schema_version: 1,
                tags: vec![],
            },
        );
        req.properties
            .insert("name".into(), Value::Text("handoff".into()));
        let id = k.remember_named_memory(req, true).unwrap().koid;
        k.forget(owner, &id, ForgetMode::Erase, None, None).unwrap();

        let erase = k.last_erase_seq().unwrap();
        assert!(purge_once(&k, storage.as_ref()).unwrap() < erase);
        assert_eq!(tool_purge_status(&k).unwrap()["pending"], true);

        let jobs = k.memory_projection_cleanup_page(None, 1).unwrap();
        k.acknowledge_memory_projection_cleanup(&jobs[0]).unwrap();
        assert_eq!(purge_once(&k, storage.as_ref()).unwrap(), erase);
        assert_eq!(tool_purge_status(&k).unwrap()["pending"], false);
    }
}
