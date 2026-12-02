//! AK-7 step 2: the physical purge of legally erased records. An erase (kernel, replicated) records its journal seq; this
//! loop sees an erase newer than the last purge and runs one flush plus a full compaction, so the erased values are in no
//! file of the storage directory. Many erases cost one purge. The purged seq is kept next to the store (`{db}.purged`),
//! never in the replicated key space: each node, a standby too, purges its own files and resumes after a restart.

use aikoql_kernel::Kernel;
use aikoql_storage_v2::engine::StorageAdminApi;
use serde_json::{json, Value as J};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tracing::warn;

/// The newest erase seq whose bytes this process has purged.
static PURGED: AtomicU64 = AtomicU64::new(0);

fn purged_path(db_path: &str) -> String {
    format!("{db_path}.purged")
}

/// One pass: purge when an erase is newer than the last purge. Returns the purged seq.
pub(crate) fn purge_once(
    k: &Kernel,
    admin: &dyn StorageAdminApi,
    db_path: &str,
) -> Result<u64, String> {
    // read before purging: an erase that lands during the purge is newer and gets the next pass
    let erased = k.last_erase_seq().map_err(|e| e.to_string())?;
    if erased <= PURGED.load(Ordering::Acquire) {
        return Ok(PURGED.load(Ordering::Acquire));
    }
    admin.storage_purge().map_err(|e| e.to_string())?;
    std::fs::write(purged_path(db_path), erased.to_string())
        .map_err(|e| format!("{}: {e}", purged_path(db_path)))?;
    PURGED.store(erased, Ordering::Release);
    Ok(erased)
}

/// Start the purge loop (every `AIKOQL_PURGE_MS`, default 1000), resuming from `{db}.purged`.
pub(crate) fn start(kernel: Arc<Kernel>, admin: Arc<dyn StorageAdminApi>, db_path: String) {
    let done = std::fs::read_to_string(purged_path(&db_path))
        .ok()
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or(0);
    PURGED.store(done, Ordering::Release);
    let every = std::env::var("AIKOQL_PURGE_MS")
        .ok()
        .and_then(|v| v.parse().ok())
        .map(Duration::from_millis)
        .unwrap_or(Duration::from_secs(1));
    std::thread::spawn(move || loop {
        if let Err(e) = purge_once(&kernel, admin.as_ref(), &db_path) {
            warn!("ak-7 purge failed (the erased records stay unreachable; retrying): {e}");
        }
        std::thread::sleep(every);
    });
}

/// `purge_status`: the newest erase, the newest purged erase, and whether a purge is still due.
pub(crate) fn tool_purge_status(k: &Kernel) -> Result<J, String> {
    let erased = k.last_erase_seq().map_err(|e| e.to_string())?;
    let purged = PURGED.load(Ordering::Acquire);
    Ok(json!({"erased": erased, "purged": purged, "pending": erased > purged}))
}
