//! AK-7 step 2: the physical purge of legally erased records. An erase (kernel, replicated) records its journal seq; this
//! loop sees an erase newer than the last purge and runs one flush plus a full compaction, so the erased values are in no
//! file of the storage directory. Many erases cost one purge. The purged seq lives in memory only, never in the replicated
//! key space or a file: each node, a standby too, purges its own files, and every start purges once when anything was ever
//! erased, so a restart resumes and no stale or foreign marker can suppress a purge (one compaction per start is the cost).

use aikoql_kernel::Kernel;
use aikoql_storage_v2::engine::StorageAdminApi;
use serde_json::{json, Value as J};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tracing::warn;

/// The newest erase seq whose bytes this process has purged.
static PURGED: AtomicU64 = AtomicU64::new(0);

/// One pass: purge when an erase is newer than the last purge. Returns the purged seq.
pub(crate) fn purge_once(k: &Kernel, admin: &dyn StorageAdminApi) -> Result<u64, String> {
    // read before purging: an erase that lands during the purge is newer and gets the next pass
    let erased = k.last_erase_seq().map_err(|e| e.to_string())?;
    if erased <= PURGED.load(Ordering::Acquire) {
        return Ok(PURGED.load(Ordering::Acquire));
    }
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
    PURGED.store(erased, Ordering::Release);
    Ok(erased)
}

/// Start the purge loop (every `AIKOQL_PURGE_MS`, default 1000); the first pass purges when anything was ever erased.
/// shortcut: one process-wide purged seq, so one served store per process (serve runs one). And once anything was ever
/// erased, every start runs a full compaction plus (with --archive) a fresh snapshot: minutes on a large store at each
/// restart or failover. Keep the purged seq inside the store directory if that cost shows up.
pub(crate) fn start(kernel: Arc<Kernel>, admin: Arc<dyn StorageAdminApi>) {
    let every = std::env::var("AIKOQL_PURGE_MS")
        .ok()
        .and_then(|v| v.parse().ok())
        .map(Duration::from_millis)
        .unwrap_or(Duration::from_secs(1));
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

/// After the store's files were replaced (an in-process restore): purge again whatever was ever erased.
pub(crate) fn reset() {
    PURGED.store(0, Ordering::Release);
}

/// `purge_status`: the newest erase, the newest purged erase, and whether a purge is still due.
pub(crate) fn tool_purge_status(k: &Kernel) -> Result<J, String> {
    let erased = k.last_erase_seq().map_err(|e| e.to_string())?;
    let purged = PURGED.load(Ordering::Acquire);
    Ok(json!({"erased": erased, "purged": purged, "pending": erased > purged}))
}
