//! Subcommand runners extracted verbatim from cli.rs (PRR-7).
//! No behavior changes.

use crate::engine;

/// A private snapshot of the exact verified rows whose journal prefix was checked.
/// `meta.json` is outside the engine's integrity boundary and is never trusted here.
struct PinnedRestore {
    dir: std::path::PathBuf,
}

impl Drop for PinnedRestore {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn pin_ancestor_snapshot(
    backup: &std::path::Path,
    target: &aikoql_kernel::Kernel,
) -> Result<PinnedRestore, String> {
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let temp = std::env::temp_dir().join(format!(
        "aikoql-restore-verify-{}-{nonce}",
        std::process::id()
    ));
    let pinned = PinnedRestore {
        dir: std::env::temp_dir().join(format!(
            "aikoql-restore-pinned-{}-{nonce}",
            std::process::id()
        )),
    };
    let result: Result<(), String> = (|| {
        let db = aikoql_storage_v2::snapshot::restore_from(backup, temp.clone())
            .map_err(|e| format!("verify backup: {e}"))?;
        let mut last_event_key = b"ke/".to_vec();
        last_event_key.extend_from_slice(&u64::MAX.to_be_bytes());
        let last_event = db
            .predecessor(b"ke/", &last_event_key)
            .map_err(|e| format!("read backup journal: {e}"))?;
        if last_event.is_none()
            && !db
                .scan_page(b"", None, 1)
                .map_err(|e| format!("read backup rows: {e}"))?
                .is_empty()
        {
            return Err("unattested backup rows without a journal event".into());
        }
        // Take a fresh engine-native snapshot of the verified materialization.
        // The later swap reads this private copy, never the caller's mutable path.
        db.snapshot_to(&pinned.dir)
            .map_err(|e| format!("pin verified backup: {e}"))?;
        drop(db);
        // Keep the target's exclusive engine handle open through the check,
        // erasure staging and row swap. A second writer cannot erase after
        // the erasure set was captured and before replay intent is durable.
        if let Some((_, last_value)) = last_event {
            let backup_event = aikoql_kernel::codec::decode_ke(&last_value)
                .map_err(|e| format!("decode backup journal: {e}"))?;
            let target_event = target
                .journal_event(backup_event.seq)
                .map_err(|e| format!("read target journal: {e}"))?;
            if target_event.as_ref().map(|event| event.audit_hash) != Some(backup_event.audit_hash)
            {
                return Err(
                    "different database timeline; target erasures cannot be replayed into this backup"
                        .into(),
                );
            }
        }
        Ok(())
    })();
    let _ = std::fs::remove_dir_all(&temp);
    result?;
    Ok(pinned)
}
pub(crate) fn run_backup(db_path: &str) {
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let (kernel, admin) = match engine::open_kernel_auto(db_path) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("open kernel: {}", e);
            std::process::exit(1);
        }
    };
    let seq = kernel
        .journal_head()
        .unwrap_or_else(|e| {
            eprintln!("Error reading journal: {}", e);
            std::process::exit(1);
        })
        .0;
    let object_count = kernel
        .scan_heads()
        .unwrap_or_else(|e| {
            eprintln!("Error scanning heads: {}", e);
            std::process::exit(1);
        })
        .len();
    // Launch S-02: the engine-native snapshot — the only backup format.
    let Some(admin) = admin else {
        eprintln!("storage admin unavailable on this backend");
        std::process::exit(1);
    };
    let dir_name = reserve_backup_dir(db_path, ts).unwrap_or_else(|e| {
        eprintln!("reserve backup directory: {e}");
        std::process::exit(1);
    });
    let info = admin
        .snapshot_to(std::path::Path::new(&dir_name))
        .unwrap_or_else(|e| {
            eprintln!("snapshot: {}", e);
            std::process::exit(1);
        });

    let meta = serde_json::json!({
        "journal_seq": seq,
        "object_count": object_count,
        "backup_ts": ts,
        "source": db_path,
        "engine": "aikoql-v2",
        "generation": info.generation,
        "file_count": info.file_count,
    });
    let meta_json = serde_json::to_string_pretty(&meta).unwrap_or_else(|e| {
        eprintln!("write backup meta: {}", e);
        std::process::exit(1);
    });
    if let Err(e) = std::fs::write(format!("{}/meta.json", dir_name), meta_json) {
        eprintln!("write backup meta: {}", e);
        std::process::exit(1);
    }

    println!("Backup created: {}", dir_name);
    println!("  Objects: {}", object_count);
    println!("  Journal seq: {}", seq);
}

/// Reserve the backup path atomically: two CLI backups in one second must not
/// target the same snapshot directory. The original timestamp name remains the
/// first choice for compatibility with existing operator scripts.
pub(crate) fn reserve_backup_dir(db_path: &str, ts: u64) -> std::io::Result<String> {
    for suffix in 0..1000 {
        let name = if suffix == 0 {
            format!("{db_path}.backup.{ts}")
        } else {
            format!("{db_path}.backup.{ts}.{suffix}")
        };
        match std::fs::create_dir(&name) {
            Ok(()) => return Ok(name),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        "1000 backup directories already use this timestamp",
    ))
}

pub(crate) fn run_restore(backup_dir: &str, target_path: &str) {
    if let Err(e) = crate::archive::ensure_no_incomplete_restore(std::path::Path::new(target_path))
    {
        eprintln!("restore: {e}");
        std::process::exit(1);
    }
    let meta_path = format!("{}/meta.json", backup_dir);
    if let Ok(meta_str) = std::fs::read_to_string(&meta_path) {
        if let Ok(meta) = serde_json::from_str::<serde_json::Value>(&meta_str) {
            println!("Restoring from: {}", backup_dir);
            println!(
                "  Original source: {}",
                meta.get("source").and_then(|s| s.as_str()).unwrap_or("?")
            );
            println!(
                "  Object count: {}",
                meta.get("object_count")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0)
            );
            println!(
                "  Journal seq: {}",
                meta.get("journal_seq")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0)
            );
        }
    }
    // Launch S-02: engine-native restore — verify, materialize, swap rows.
    let (kernel, admin) = match engine::open_kernel_auto(target_path) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("open kernel: {}", e);
            std::process::exit(1);
        }
    };
    let Some(admin) = admin else {
        eprintln!("storage admin unavailable on this backend");
        std::process::exit(1);
    };
    // AK-7: what the store being replaced erased is erased again in the restored one (a local backup has no ledger)
    // Finish an interrupted earlier restore before reading the current erasure
    // ledger. A failed replay leaves the sidecar and refuses this restore.
    if let Err(e) =
        crate::archive::apply_pending_erasures(&kernel, std::path::Path::new(target_path))
    {
        eprintln!("restore: pending erasures: {e}");
        std::process::exit(1);
    }
    let erased: Vec<_> = kernel
        .erasures()
        .unwrap_or_else(|e| {
            eprintln!("restore: read the store's erasures: {e}");
            std::process::exit(1);
        })
        .into_iter()
        .map(|(koid, _)| koid)
        .collect();
    #[cfg(debug_assertions)]
    if let Some(park) = std::env::var_os("AIKOQL_TEST_RESTORE_PARK_AFTER_ERASURE_READ") {
        let park = std::path::PathBuf::from(park);
        std::fs::write(&park, b"ready").expect("write restore park marker");
        let release = park.with_extension("release");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while !release.exists() {
            assert!(
                std::time::Instant::now() < deadline,
                "restore park timed out"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }
    let mut pinned = None;
    if !erased.is_empty() {
        // An audit-event prefix proves this backup belongs to the target's
        // current timeline, including snapshots from before the source-index
        // marker existed. A copied marker alone cannot distinguish a fork.
        pinned = Some(
            pin_ancestor_snapshot(std::path::Path::new(backup_dir), &kernel).unwrap_or_else(|e| {
                eprintln!("restore: {e}");
                std::process::exit(1);
            }),
        );
    }
    let restore_path = pinned
        .as_ref()
        .map_or_else(|| std::path::Path::new(backup_dir), |p| p.dir.as_path());
    if let Err(e) = crate::archive::stage_pending_erasures(
        std::path::Path::new(target_path),
        &erased.iter().map(|koid| koid.to_hex()).collect::<Vec<_>>(),
    ) {
        eprintln!("restore: stage erasures: {e}");
        std::process::exit(1);
    }
    let restored = admin.restore_from(restore_path);
    drop(pinned);
    let info = restored.unwrap_or_else(|e| {
        eprintln!("restore: {}", e);
        std::process::exit(1);
    });
    #[cfg(debug_assertions)]
    if std::env::var_os("AIKOQL_TEST_RESTORE_EXIT_AFTER_SWAP").as_deref()
        == Some(std::ffi::OsStr::new("1"))
    {
        std::process::exit(86);
    }
    // The old handle still holds the replaced journal head, HLC and auth state.
    // Erasure replay must run through a kernel opened on the restored rows.
    drop(admin);
    drop(kernel);
    let (restored, _) = engine::open_kernel_auto(target_path).unwrap_or_else(|e| {
        eprintln!("restore: reopen restored store: {e}");
        std::process::exit(1);
    });
    if let Err(e) =
        crate::archive::apply_pending_erasures(&restored, std::path::Path::new(target_path))
    {
        eprintln!("restore: restored, but the store's erasures could not be applied again: {e}");
        std::process::exit(1);
    }
    #[cfg(debug_assertions)]
    if std::env::var_os("AIKOQL_TEST_RESTORE_EXIT_AFTER_REPLAY").as_deref()
        == Some(std::ffi::OsStr::new("1"))
    {
        std::process::exit(87);
    }
    drop(restored);
    println!(
        "Restored to: {} ({} rows, generation {})",
        target_path, info.rows_restored, info.generation
    );
}
pub(crate) fn run_audit(db_path: &str, export_jsonl: Option<&str>) {
    if let Some(out) = export_jsonl {
        export_audit_jsonl(db_path, out);
        return;
    }
    let (kernel, _admin) = match engine::open_kernel_auto(db_path) {
        Ok((k, admin)) => (k, admin),
        Err(e) => {
            eprintln!("open kernel: {}", e);
            std::process::exit(1);
        }
    };
    match kernel.compliance_report() {
        Ok(report) => {
            let json = serde_json::to_string_pretty(&serde_json::json!({
                "encryption_enabled": report.encryption_enabled,
                "policies_registered": report.policies_registered,
                "policy_types": report.policy_types,
            }))
            .unwrap_or_else(|e| e.to_string());
            println!("{}", json);
        }
        Err(e) => {
            eprintln!("Error: {}", e);
            std::process::exit(1);
        }
    }
}

/// Task 7: `audit --export-jsonl PATH` — stream the local audit log
/// (JSONL, one object per line) to PATH. Gated on the license's
/// audit-export flag: without a verified license the command fails closed
/// (exit 2) before creating the file.
fn export_audit_jsonl(db_path: &str, out: &str) {
    // The subcommand path never runs config::load, so resolve the license
    // the same way: AIKOQL_LICENSE wins, else next to the database.
    let license_path = std::env::var("AIKOQL_LICENSE")
        .ok()
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| format!("{db_path}/.aikoql-license"));
    let licensed = std::fs::read(&license_path)
        .ok()
        .and_then(|bytes| crate::license::verify_license(&bytes).ok())
        .is_some_and(|s| s.features.audit_export);
    if !licensed {
        eprintln!("enterprise feature: audit export");
        std::process::exit(2);
    }
    let log_path = crate::audit::audit_log_path(db_path);
    // Refuse to export onto the live log itself (or an alias of it) —
    // create(truncate)-then-copy of the source is a silent evidence wipe.
    if same_file(out, &log_path) {
        eprintln!("export refused: {out} is the live audit log");
        std::process::exit(2);
    }
    let mut from = std::fs::File::open(&log_path).unwrap_or_else(|e| {
        eprintln!("open audit log {log_path}: {e}");
        std::process::exit(1);
    });
    let mut to = std::fs::File::create(out).unwrap_or_else(|e| {
        eprintln!("create export {out}: {e}");
        std::process::exit(1);
    });
    if let Err(e) = std::io::copy(&mut from, &mut to) {
        eprintln!("export: {e}");
        std::process::exit(1);
    }
    println!("Exported audit log to: {out}");
}

/// Task 9: the audit log's content for the HTTP export route — the same
/// bytes `audit --export-jsonl` streams. The HTTP response is a full
/// in-memory String anyway, so read_to_string matches the transport.
pub(crate) fn audit_jsonl(db_path: &str) -> Result<String, String> {
    let log_path = crate::audit::audit_log_path(db_path);
    std::fs::read_to_string(&log_path).map_err(|e| format!("open audit log {log_path}: {e}"))
}

/// Is `a` the same file as `b`? Canonical paths catch a direct path and
/// symlinks; the inode/dev pair also catches a hardlink alias.
fn same_file(a: &str, b: &str) -> bool {
    if let (Ok(ca), Ok(cb)) = (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        if ca == cb {
            return true;
        }
    }
    same_inode(a, b)
}

#[cfg(unix)]
fn same_inode(a: &str, b: &str) -> bool {
    use std::os::unix::fs::MetadataExt;
    match (std::fs::metadata(a), std::fs::metadata(b)) {
        (Ok(ma), Ok(mb)) => ma.ino() == mb.ino() && ma.dev() == mb.dev(),
        _ => false,
    }
}

#[cfg(not(unix))]
fn same_inode(_a: &str, _b: &str) -> bool {
    false // canonicalize still catches direct paths and symlinks
}
pub(crate) fn run_report(path: &str) {
    eprintln!("Analyzing directory: {}\n", path);

    let result = match aikoql_ingestion::ingest_directory(path) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("Error: {}", e);
            std::process::exit(1);
        }
    };

    let report = aikoql_ingestion::build_report(
        &result.ir,
        path,
        result.files_processed,
        result.files_skipped,
        result.dirs_skipped,
        result.binary_skipped,
    );
    println!("{}", aikoql_ingestion::format_report(&report));
}
pub(crate) fn run_keygen(path: &str) {
    use aikoql_kernel::security::crypto::{Aes256Gcm, CryptoProvider};
    use aikoql_kernel::security::kms::LocalKms;
    use aikoql_kernel::security::KeyManager;
    // Passphrase: AIKOQL_PASSPHRASE env, else generate one and print it once —
    // the key file is useless without it, so keep a copy.
    let passphrase = std::env::var("AIKOQL_PASSPHRASE")
        .ok()
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| {
            let p = Aes256Gcm::new()
                .generate_key()
                .iter()
                .map(|b| format!("{:02x}", b))
                .collect();
            println!("generated passphrase (save it): {p}");
            p
        });
    if path == "-" {
        println!("{}", passphrase);
        return;
    }
    if let Some(parent) = std::path::Path::new(path).parent() {
        if !parent.as_os_str().is_empty() {
            if let Err(e) = std::fs::create_dir_all(parent) {
                eprintln!("create key dir: {}", e);
                std::process::exit(1);
            }
        }
    }
    // Writes the v2 key envelope (88 bytes) — the format serve reads.
    if let Err(e) = LocalKms::new(path).master_key(&passphrase) {
        eprintln!("write key file: {}", e);
        std::process::exit(1);
    }
    println!("Key written to: {}", path);
    println!("Set encryption.key_path in aikoql.toml to this path.");
    println!(
        "Restrict file permissions: chmod 600 {} (Linux) or equivalent.",
        path
    );
}

#[cfg(test)]
mod backup_tests {
    #[test]
    fn two_backups_in_one_second_reserve_distinct_directories() {
        let root = std::env::temp_dir().join(format!(
            "aikoql-backup-reservation-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&root).unwrap();
        let db = root.join("db");
        let db = db.to_str().unwrap();
        let first = super::reserve_backup_dir(db, 42).unwrap();
        let second = super::reserve_backup_dir(db, 42).unwrap();
        assert_eq!(first, format!("{db}.backup.42"));
        assert_eq!(second, format!("{db}.backup.42.1"));
        assert!(std::path::Path::new(&first).is_dir());
        assert!(std::path::Path::new(&second).is_dir());
        let db_owned = db.to_owned();
        let handles: Vec<_> = (0..8)
            .map(|_| {
                let db = db_owned.clone();
                std::thread::spawn(move || super::reserve_backup_dir(&db, 42).unwrap())
            })
            .collect();
        let mut concurrent: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
        concurrent.sort();
        concurrent.dedup();
        assert_eq!(
            concurrent.len(),
            8,
            "concurrent reservations must be unique"
        );
        std::fs::remove_dir_all(root).unwrap();
    }
}
