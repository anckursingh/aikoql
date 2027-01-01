//! Single open path for every subcommand (MRFC-0020): honors [encryption]
//! settings so no plaintext writer can open an encrypted database — that
//! would silently corrupt it. The storage open is owned by the runtime's
//! ONE authoritative opener (aikoql_runtime::backend::open_engine — v2-only
//! since the launch S-02 decommission).

use crate::config::RuntimeEncryption;
use aikoql_kernel::security::crypto::{Aes256Gcm, Crypto};
use aikoql_kernel::security::envelope::Envelope;
use aikoql_kernel::security::field_crypto::EncryptionPolicy;
use aikoql_kernel::security::keyring::KeyRing;
use aikoql_kernel::security::kms::{AwsKms, KeyManager, LocalKms};
use aikoql_kernel::storage::encrypted::EncryptedStore;
use aikoql_kernel::storage::store::StorageEngine;
use aikoql_kernel::{KError, KResult, Kernel, SystemClock};
use aikoql_storage_v2::engine::StorageAdminApi;
use std::sync::Arc;

pub(crate) fn open_kernel(
    db_path: &str,
    enc: &RuntimeEncryption,
    retain_log: bool,
    standby: Option<String>,
) -> KResult<(Kernel, Option<Arc<dyn StorageAdminApi>>)> {
    open_kernel_with_ring(db_path, enc, retain_log, standby).map(|(k, a, _)| (k, a))
}

/// `open_kernel`, also returning the key ring of an encrypted database (the
/// handle a KEK rotation runs through — AG-31).
#[allow(clippy::type_complexity)]
pub(crate) fn open_kernel_with_ring(
    db_path: &str,
    enc: &RuntimeEncryption,
    retain_log: bool,
    standby: Option<String>,
) -> KResult<(
    Kernel,
    Option<Arc<dyn StorageAdminApi>>,
    Option<Arc<KeyRing>>,
)> {
    // The runtime's ONE opener; every subcommand funnels through here.
    crate::archive::ensure_no_incomplete_restore(std::path::Path::new(db_path))
        .map_err(KError::Store)?;
    let (engine, admin) =
        aikoql_runtime::backend::open_engine_with(std::path::Path::new(db_path), retain_log)?;
    // MRFC-0080 standby reads: a read replica's store is fenced before the
    // kernel opens — any client write (or a stray open-time one) fails
    // NOT_LEADER; the replication stream still applies.
    let open = |store: Arc<dyn StorageEngine>| match &standby {
        Some(_) => Kernel::open_standby(store, Arc::new(SystemClock), 0xA9C9),
        // AG-30: a signing server attaches the signer at open so the
        // catalog bootstrap commits are inside the signed stream.
        None => match crate::AUDIT_SIGNER.get() {
            Some(signer) => Kernel::open_signed(
                store,
                Arc::new(SystemClock),
                0xA9C9,
                std::sync::Arc::clone(signer),
            ),
            None => Kernel::open(store, Arc::new(SystemClock), 0xA9C9),
        },
    };
    if let Some(why) = standby.clone() {
        let Some(a) = admin.as_ref() else {
            return Err(KError::Store(
                "a read replica needs the v2 storage admin surface".into(),
            ));
        };
        a.fence(why);
    }
    if !enc.enabled {
        let k = open(engine)?;
        crate::archive::ensure_no_incomplete_restore(std::path::Path::new(db_path))
            .map_err(KError::Store)?;
        return Ok((k, admin, None));
    }
    // AG-31: a KMS pointer key file opens through AWS KMS — AWS IAM gates
    // the KEK, the passphrase is vestigial from there on.
    let key_path = std::path::Path::new(&enc.key_path);
    let pointer = AwsKms::is_pointer(key_path);
    let kms: Arc<dyn KeyManager> = if pointer {
        Arc::new(AwsKms::with_ops(
            "",
            key_path.to_path_buf(),
            Arc::new(crate::aws_kms::SdkKmsOps::new(None).map_err(KError::Store)?),
        ))
    } else {
        Arc::new(LocalKms::new(&enc.key_path))
    };
    let pass = if pointer {
        ""
    } else {
        let Some(p) = enc.passphrase.as_deref() else {
            return Err(KError::Store(
                "encryption enabled but no passphrase: set AIKOQL_PASSPHRASE or encryption.passphrase"
                    .into(),
            ));
        };
        p
    };
    let crypto = Arc::new(Crypto::new(Box::new(Aes256Gcm::new())));
    // AG-31: the store key is a data key WRAPPED by the KEK (a pre-AG-31
    // database keeps its HKDF(KEK, store) value as that key), so the KEK
    // can rotate without re-encrypting the store.
    let ring = KeyRing::open(
        kms.clone(),
        pass,
        format!("{}.store-dek", enc.key_path),
        crypto.clone(),
    )
    .map_err(KError::Store)?;
    let envelope = Arc::new(Envelope::init(&*kms, pass, crypto.clone()).map_err(KError::Store)?);
    let store: Arc<dyn StorageEngine> = Arc::new(EncryptedStore::new(
        engine,
        crypto.clone(),
        ring.store_key(),
    ));
    let kernel = open(store)?.with_field_encryption(crypto, envelope)?;
    for (type_name, fields) in &enc.policies {
        kernel.set_encryption_policy(type_name, EncryptionPolicy::new(fields.clone()))?;
    }
    for (type_name, fields) in &enc.legacy_decrypt {
        kernel.set_legacy_decrypt_policy(type_name, EncryptionPolicy::new(fields.clone()))?;
    }
    crate::archive::ensure_no_incomplete_restore(std::path::Path::new(db_path))
        .map_err(KError::Store)?;
    Ok((kernel, admin, Some(ring)))
}

/// Subcommand variant: one config pipeline (R10, PR#2 review SE-02) —
/// encryption AND backend both come from `load()` (defaults → TOML → env;
/// subcommand flags are not server config and are not parsed).
pub(crate) fn open_kernel_auto(
    db_path: &str,
) -> KResult<(Kernel, Option<Arc<dyn StorageAdminApi>>)> {
    let cfg = crate::config::load(&[], None, None).map_err(KError::Store)?;
    open_kernel(db_path, &cfg.encryption, false, None)
}

/// AG-31 — rotate the master KEK of an encrypted database (offline: the
/// database must not be open elsewhere). Every data key is rewrapped under
/// the new KEK — nothing is re-encrypted — and the old KEK unwraps nothing
/// current afterwards (keyring.rs has the crash-safe sequence).
pub(crate) fn rotate_keys(db_path: &str, enc: &RuntimeEncryption) -> KResult<()> {
    if !enc.enabled {
        return Err(KError::Store(
            "key rotation needs [encryption] enabled".into(),
        ));
    }
    let (kernel, _admin, ring) = open_kernel_with_ring(db_path, enc, false, None)?;
    ring.expect("an encrypted open returns its key ring")
        .rotate(&kernel)
}

/// AG-31 — change the passphrase that wraps the master key of an encrypted
/// database (offline: the database must not be open elsewhere). The master
/// key itself does not change — no data key moves — and the old passphrase
/// no longer opens the database.
pub(crate) fn change_passphrase(db_path: &str, enc: &RuntimeEncryption, new: &str) -> KResult<()> {
    if !enc.enabled {
        return Err(KError::Store(
            "passphrase change needs [encryption] enabled".into(),
        ));
    }
    let old = enc
        .passphrase
        .as_deref()
        .ok_or_else(|| KError::Store("passphrase change needs a current passphrase".into()))?;
    let (_kernel, _admin, ring) = open_kernel_with_ring(db_path, enc, false, None)?;
    ring.expect("an encrypted open returns its key ring")
        .change_passphrase(old, new)
}

/// AG-31 — roll every tenant data key (DEK) and re-encrypt the encrypted
/// fields under the fresh keys, one committed journal version per object
/// (offline: the database must not be open elsewhere). Every run after a completed roll is a new
/// rotation; one after an unfinished roll resumes it. Every retired generation stays as decrypt
/// fallback for historical versions.
pub(crate) fn roll_deks(db_path: &str, enc: &RuntimeEncryption) -> KResult<usize> {
    if !enc.enabled {
        return Err(KError::Store("DEK roll needs [encryption] enabled".into()));
    }
    let (kernel, _admin, _ring) = open_kernel_with_ring(db_path, enc, false, None)?;
    kernel.roll_field_deks()
}

/// What a key command leaves behind, for its report (offline, read-only): how many retired key
/// generations are kept (none is ever retired: history may reference any of them), the governed
/// records other than ontologies that keep legacy ciphertext, and the values that start like
/// ciphertext but that no retained key opens (hex ids only).
pub(crate) fn key_report(db_path: &str, enc: &RuntimeEncryption) -> KResult<serde_json::Value> {
    let (kernel, _admin, _ring) = open_kernel_with_ring(db_path, enc, false, None)?;
    let left = kernel.legacy_ciphertext()?;
    let hex = |ids: &[aikoql_kernel::KOID]| ids.iter().map(|k| k.to_hex()).collect::<Vec<_>>();
    Ok(serde_json::json!({
        "generations_kept": kernel.field_envelope().map_or(0, |e| e.retired_generations()),
        "legacy_kept": hex(&left.other),
        "unopened": hex(&left.unopened),
    }))
}

/// Republish every governed record that still holds field ciphertext from before governed
/// writes as plaintext, through publication (offline: the database must not be open elsewhere).
/// Reads the legacy fields with [encryption.legacy_decrypt]. Run it before `key roll-deks`,
/// which refuses while any such record remains.
pub(crate) fn migrate_governed(db_path: &str, enc: &RuntimeEncryption) -> KResult<usize> {
    if !enc.enabled {
        return Err(KError::Store(
            "the governed migration needs [encryption] enabled".into(),
        ));
    }
    let (kernel, _admin, _ring) = open_kernel_with_ring(db_path, enc, false, None)?;
    kernel.migrate_governed_ciphertext()
}

/// AG-31 — move the master KEK of an encrypted database into AWS KMS
/// (offline: the database must not be open elsewhere). The KEK itself does
/// not change — no data key moves — it is wrapped under a new CMK into the
/// key file, and AWS IAM gates every later open instead of the passphrase.
/// shortcut: ImportKeyMaterial (the CMK holds OUR key, not a wrap of it) is
/// the upgrade path for full BYOK control.
pub(crate) fn install_to_kms(enc: &RuntimeEncryption, region: Option<&str>) -> KResult<()> {
    if !enc.enabled {
        return Err(KError::Store(
            "key install needs [encryption] enabled".into(),
        ));
    }
    let key_path = std::path::Path::new(&enc.key_path);
    if !key_path.exists() {
        return Err(KError::Store(format!(
            "no master key file at {} — open the database once first",
            enc.key_path
        )));
    }
    if AwsKms::is_pointer(key_path) {
        return Err(KError::Store(
            "the master key is already held by AWS KMS".into(),
        ));
    }
    let Some(pass) = enc.passphrase.as_deref() else {
        return Err(KError::Store(
            "key install needs a current passphrase".into(),
        ));
    };
    let kek = LocalKms::new(&enc.key_path)
        .master_key(pass)
        .map_err(KError::Store)?;
    let ops =
        Arc::new(crate::aws_kms::SdkKmsOps::new(region.map(String::from)).map_err(KError::Store)?);
    // install verifies the unwrap through the seam BEFORE replacing the
    // local file, so a wrong region or permission set cannot strand the DB.
    AwsKms::with_ops("", key_path.to_path_buf(), ops)
        .install(&kek, pass)
        .map_err(KError::Store)
}

#[cfg(test)]
mod tests {
    use super::open_kernel_auto;
    use crate::config::ENV_LOCK;
    use aikoql_kernel::storage::store::{StorageEngine, WriteBatch};

    // Temp db paths written by THIS test thread, swept when the thread exits
    // (the main thread's destructor runs at process exit — statics are NOT
    // dropped on Windows MSVC, TLS is).
    thread_local! {
        static TEMP_PATHS: std::cell::RefCell<TempSweeper> =
            const { std::cell::RefCell::new(TempSweeper { paths: Vec::new() }) };
    }

    struct TempSweeper {
        paths: Vec<std::path::PathBuf>,
    }
    impl Drop for TempSweeper {
        fn drop(&mut self) {
            for p in &self.paths {
                let _ = std::fs::remove_file(p);
                let _ = std::fs::remove_dir_all(p);
                // Sidecars next to the registered stem.
                let Some(name) = p.file_name() else { continue };
                if let Ok(rd) = std::fs::read_dir(p.parent().unwrap_or(std::path::Path::new("."))) {
                    let prefix = format!("{}.", name.to_string_lossy());
                    for e in rd.flatten() {
                        if e.file_name().to_string_lossy().starts_with(&prefix) {
                            let _ = std::fs::remove_file(e.path());
                            let _ = std::fs::remove_dir_all(e.path());
                        }
                    }
                }
            }
        }
    }

    fn scratch(tag: &str) -> String {
        // Killed runs never reach TLS drop — sweep their corpses at the
        // next startup (only entries older than a day, so a concurrent
        // live run's fresh files are untouched).
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| {
            let Ok(rd) = std::fs::read_dir(std::env::temp_dir()) else {
                return;
            };
            let cutoff = std::time::SystemTime::now() - std::time::Duration::from_secs(86_400);
            for e in rd.flatten() {
                let name = e.file_name();
                let name = name.to_string_lossy();
                if !name.starts_with("aikoql_mcp_backend_") {
                    continue;
                }
                let stale = e
                    .metadata()
                    .and_then(|m| m.modified())
                    .ok()
                    .is_some_and(|t| t < cutoff);
                if stale {
                    let _ = std::fs::remove_file(e.path());
                    let _ = std::fs::remove_dir_all(e.path());
                }
            }
        });
        let mut p = std::env::temp_dir();
        p.push(format!("aikoql_mcp_backend_{}_{}", tag, std::process::id()));
        let _ = std::fs::remove_file(&p);
        TEMP_PATHS.with(|t| t.borrow_mut().paths.push(p.clone()));
        p.to_string_lossy().into_owned()
    }

    /// Launch S-02 — the startup path (open_kernel_auto = load() +
    /// open_kernel, the funnel every subcommand uses): an existing v2
    /// database reopens, and a missing path creates a fresh v2 directory.
    /// A legacy FILE fails closed (pinned in aikoql_runtime::backend).
    #[test]
    fn mcp_startup_path_reopens_existing_and_creates_fresh() {
        let _guard = ENV_LOCK.lock().unwrap(); // serializes with config tests' env windows

        let path = scratch("startup-existing");
        {
            let e = aikoql_storage_v2::AikoqlStorageEngineV2::open(&path).unwrap();
            let mut b = WriteBatch::new();
            b.put(b"k".to_vec(), b"v".to_vec());
            e.write_batch(&b).unwrap();
        }
        {
            let (_kernel, _admin) = open_kernel_auto(&path).unwrap();
        }

        let fresh = scratch("startup-fresh");
        {
            let (_kernel, _admin) = open_kernel_auto(&fresh).unwrap();
        }
        assert!(
            std::path::Path::new(&fresh).join("CURRENT").is_file(),
            "a missing path must create a v2 database directory through the startup path"
        );
    }

    // --- AG-31 — kr001: rotation keeps every object readable and retires the
    // old KEK. RED: the KMS mints a new KEK, but the store key is derived
    // from the KEK, so the database no longer opens. ---
    #[test]
    fn kr001_rotation_keeps_every_object_readable_and_retires_the_old_kek() {
        use aikoql_kernel::{Metadata, RememberRequest, Subject, Value};
        let dir = scratch("kr001");
        let key = format!("{dir}.key");
        let enc = super::RuntimeEncryption {
            enabled: true,
            key_path: key.clone(),
            passphrase: Some("pw".into()),
            policies: [("Secret".to_string(), vec!["pin".to_string()])].into(),
            legacy_decrypt: Default::default(),
        };
        let alice = Subject::new("alice");
        let write = |k: &aikoql_kernel::Kernel, t: &str, body: &str| {
            let mut req = RememberRequest::create(
                alice.clone(),
                Metadata {
                    type_name: t.into(),
                    tenant: None,
                    schema_version: 1,
                    tags: vec![],
                },
            );
            req.properties
                .insert("pin".into(), Value::Text(body.into()));
            k.remember(req).unwrap().koid
        };
        let ids: Vec<_> = {
            let (k, _) = super::open_kernel(&dir, &enc, false, None).unwrap();
            (0..20)
                .map(|i| write(&k, "note", &format!("n{i}")))
                .chain((0..5).map(|i| write(&k, "Secret", &format!("{i}{i}{i}{i}"))))
                .collect()
        };
        let old_kek = std::fs::read(&key).unwrap();
        super::rotate_keys(&dir, &enc).unwrap();
        assert_ne!(
            std::fs::read(&key).unwrap(),
            old_kek,
            "a new KEK is in place"
        );
        {
            let (k, _) =
                super::open_kernel(&dir, &enc, false, None).expect("the rotated database opens");
            for (i, id) in ids.iter().enumerate() {
                let ko = k.get(alice.clone(), id).unwrap();
                let want = if i < 20 {
                    format!("n{i}")
                } else {
                    let j = i - 20;
                    format!("{j}{j}{j}{j}")
                };
                assert_eq!(ko.properties.get("pin"), Some(&Value::Text(want)), "{id:?}");
            }
        }
        let new_kek = std::fs::read(&key).unwrap();
        std::fs::write(&key, &old_kek).unwrap();
        assert!(
            super::open_kernel(&dir, &enc, false, None).is_err(),
            "the old KEK unwraps nothing current"
        );
        std::fs::write(&key, &new_kek).unwrap();
        TEMP_PATHS.with(|t| t.borrow_mut().paths.push(key.into()));
    }

    fn secret_enc(dir: &str) -> super::RuntimeEncryption {
        super::RuntimeEncryption {
            enabled: true,
            key_path: format!("{dir}.key"),
            passphrase: Some("pw".into()),
            policies: [("Secret".to_string(), vec!["pin".to_string()])].into(),
            legacy_decrypt: Default::default(),
        }
    }

    fn ctx_of(tenant: Option<&str>) -> aikoql_kernel::KnowledgeContext {
        let mut subject = aikoql_kernel::Subject::new("alice");
        if let Some(t) = tenant {
            subject = subject.in_tenant(t);
        }
        let mut ctx = aikoql_kernel::KnowledgeContext::new(subject);
        ctx.tenant = tenant.map(String::from);
        ctx
    }

    type Written = (aikoql_kernel::KOID, Option<String>, String);

    /// One object, optionally for a tenant; returns (koid, tenant, pin).
    fn put_secret(k: &aikoql_kernel::Kernel, tenant: Option<&str>, pin: &str) -> Written {
        use aikoql_kernel::{Metadata, RememberRequest, Value};
        let ctx = ctx_of(tenant);
        let mut req = RememberRequest::create(
            ctx,
            Metadata {
                type_name: "Secret".into(),
                tenant: tenant.map(String::from),
                schema_version: 1,
                tags: vec![],
            },
        );
        req.properties.insert("pin".into(), Value::Text(pin.into()));
        (
            k.remember(req).unwrap().koid,
            tenant.map(String::from),
            pin.to_string(),
        )
    }

    fn read_all(dir: &str, enc: &super::RuntimeEncryption, want: &[Written]) {
        let (k, _) = super::open_kernel(dir, enc, false, None).expect("the database opens");
        for (id, tenant, pin) in want {
            let ko = k.get(ctx_of(tenant.as_deref()), id).unwrap();
            assert_eq!(
                ko.properties.get("pin"),
                Some(&aikoql_kernel::Value::Text(pin.clone())),
                "{id:?}"
            );
        }
    }

    /// AG-31 — kr002: a rotation stopped after any step (the crash windows)
    /// reopens with every object readable, and a later rotation succeeds.
    #[test]
    fn kr002_an_interrupted_rotation_recovers_at_every_step() {
        for step in 1..=5 {
            let dir = scratch(&format!("kr002-{step}"));
            let enc = secret_enc(&dir);
            TEMP_PATHS.with(|t| t.borrow_mut().paths.push(enc.key_path.clone().into()));
            let want: Vec<_> = {
                let (k, _) = super::open_kernel(&dir, &enc, false, None).unwrap();
                (0..4)
                    .map(|i| put_secret(&k, [None, Some("acme")][i % 2], &format!("p{i}")))
                    .collect()
            };
            {
                let (k, _, ring) = super::open_kernel_with_ring(&dir, &enc, false, None).unwrap();
                let err = ring
                    .unwrap()
                    .rotate_steps(&k, &mut |n| {
                        if n == step {
                            Err(aikoql_kernel::KError::Store("injected stop".into()))
                        } else {
                            Ok(())
                        }
                    })
                    .unwrap_err();
                assert!(
                    err.to_string().contains("injected stop"),
                    "step {step}: {err}"
                );
            }
            read_all(&dir, &enc, &want);
            super::rotate_keys(&dir, &enc).unwrap_or_else(|e| panic!("step {step}: {e}"));
            read_all(&dir, &enc, &want);
        }
    }

    /// AG-31 — kr003: rotation online, under write load — writers keep
    /// committing field-encrypted objects (new tenants included: a DEK
    /// minted mid-rotation must land in the new generation).
    #[test]
    fn kr003_rotation_under_write_load_loses_nothing() {
        let dir = scratch("kr003");
        let enc = secret_enc(&dir);
        TEMP_PATHS.with(|t| t.borrow_mut().paths.push(enc.key_path.clone().into()));
        let want = {
            let (k, _, ring) = super::open_kernel_with_ring(&dir, &enc, false, None).unwrap();
            let ring = ring.unwrap();
            let k = &k;
            std::thread::scope(|s| {
                let writers: Vec<_> = (0..4)
                    .map(|w| {
                        s.spawn(move || {
                            (0..40)
                                .map(|i| {
                                    let tenant = format!("t{w}-{}", i / 10); // new tenants as it goes
                                    put_secret(k, Some(&tenant), &format!("{w}:{i}"))
                                })
                                .collect::<Vec<_>>()
                        })
                    })
                    .collect();
                ring.rotate(k).unwrap();
                ring.rotate(k).unwrap(); // twice, while the writers run
                writers
                    .into_iter()
                    .flat_map(|h| h.join().unwrap())
                    .collect::<Vec<_>>()
            })
        };
        assert_eq!(want.len(), 160);
        read_all(&dir, &enc, &want);
    }

    /// AG-31 — kr004 (deterministic interleave): a writer minting a NEW
    /// tenant's DEK inside the rotation window (after the rewrap snapshot,
    /// before the adopt) must wait for the rotation — otherwise its DEK is
    /// missing from the new generation and its object is unreadable.
    #[test]
    fn kr004_a_dek_minted_mid_rotation_lands_in_the_new_generation() {
        let dir = scratch("kr004");
        let enc = secret_enc(&dir);
        TEMP_PATHS.with(|t| t.borrow_mut().paths.push(enc.key_path.clone().into()));
        let mut want = Vec::new();
        {
            let (k, _, ring) = super::open_kernel_with_ring(&dir, &enc, false, None).unwrap();
            want.push(put_secret(&k, Some("old"), "before"));
            let k = &k;
            let late = std::thread::scope(|s| {
                let mut writer = None;
                ring.unwrap()
                    .rotate_steps(k, &mut |step| {
                        if step == 3 {
                            writer = Some(s.spawn(move || put_secret(k, Some("brand-new"), "mid")));
                            // a guarded rotation blocks this writer; give an
                            // unguarded one the time to let it through
                            std::thread::sleep(std::time::Duration::from_millis(300));
                        }
                        Ok(())
                    })
                    .unwrap();
                writer.unwrap().join().unwrap()
            });
            want.push(late);
        }
        read_all(&dir, &enc, &want);
    }

    /// AG-31 — kr005: a passphrase change re-wraps the master key file (the
    /// key itself never changes: every object — field ciphertext included —
    /// stays readable), the old passphrase stops opening the database, and a
    /// later KEK rotation wraps under the new passphrase.
    #[test]
    fn kr005_passphrase_change_retires_the_old_passphrase_and_keeps_everything_readable() {
        let dir = scratch("kr005");
        let enc = secret_enc(&dir);
        TEMP_PATHS.with(|t| t.borrow_mut().paths.push(enc.key_path.clone().into()));
        let want = {
            let (k, _) = super::open_kernel(&dir, &enc, false, None).unwrap();
            vec![
                put_secret(&k, Some("t1"), "alpha"),
                put_secret(&k, None, "beta"),
            ]
        };
        let key_file = std::fs::read(&enc.key_path).unwrap();

        super::change_passphrase(&dir, &enc, "pw-new").unwrap();
        assert_ne!(
            std::fs::read(&enc.key_path).unwrap(),
            key_file,
            "the envelope is rewrapped"
        );

        let enc_new = super::RuntimeEncryption {
            passphrase: Some("pw-new".into()),
            ..enc.clone()
        };
        read_all(&dir, &enc_new, &want);

        // The old passphrase no longer opens the database.
        assert!(super::open_kernel(&dir, &enc, false, None).is_err());

        // A later KEK rotation wraps under the NEW passphrase (the ring's
        // copy must stay in sync, or the rotated key file is unreadable).
        super::rotate_keys(&dir, &enc_new).unwrap();
        read_all(&dir, &enc_new, &want);
    }

    /// AG-31 — kr006: a DEK roll re-encrypts every encrypted field under
    /// fresh data keys through the journal (one committed version per
    /// object), keeps every object readable, is idempotent, and the
    /// previous generation survives a later KEK rotation.
    #[test]
    fn kr006_dek_roll_reencrypts_every_field_and_keeps_history_readable() {
        use aikoql_kernel::Subject;
        let dir = scratch("kr006");
        let enc = secret_enc(&dir);
        TEMP_PATHS.with(|t| t.borrow_mut().paths.push(enc.key_path.clone().into()));
        let (want, old_dek) = {
            let (k, _) = super::open_kernel(&dir, &enc, false, None).unwrap();
            let old_dek = k.field_envelope().unwrap().tenant_key("t1").unwrap();
            (
                vec![
                    put_secret(&k, Some("t1"), "alpha"),
                    put_secret(&k, None, "beta"),
                ],
                old_dek,
            )
        };

        assert_eq!(
            super::roll_deks(&dir, &enc).unwrap(),
            2,
            "one version per object"
        );

        {
            let (k, _) = super::open_kernel(&dir, &enc, false, None).unwrap();
            let alice = Subject::new("alice");
            for (koid, tenant, pin) in &want {
                // T-55: a tenant-less subject cannot read a tenant's rows —
                // mirror ctx_of's in_tenant qualification per object.
                let subj = match tenant {
                    Some(t) => alice.clone().in_tenant(t),
                    None => alice.clone(),
                };
                let ko = k.get(subj, koid).unwrap();
                assert_eq!(
                    ko.properties.get("pin"),
                    Some(&aikoql_kernel::Value::Text(pin.clone()))
                );
                assert_eq!(ko.version, 2, "the roll committed one new version");
            }
            let e = k.field_envelope().unwrap();
            assert_ne!(e.tenant_key("t1").unwrap(), old_dek, "fresh DEK in place");
            assert_eq!(
                e.prev_key("t1"),
                Some(old_dek),
                "the old generation stays decryptable"
            );
        }

        // (a second roll is a new rotation: kr015.) A KEK rotation after the roll rewraps the previous generation too
        // (or historical versions are unreadable under the new KEK).
        super::rotate_keys(&dir, &enc).unwrap();
        {
            let (k, _) = super::open_kernel(&dir, &enc, false, None).unwrap();
            assert_eq!(k.field_envelope().unwrap().prev_key("t1"), Some(old_dek));
        }
    }

    const LEGACY_NS: [(Option<&str>, &str); 2] =
        [(None, "legacy-shop"), (Some("acme"), "legacy-acme")];

    /// A database as a release before governed writes left it: field encryption on with a policy
    /// on the Ontology type, two ontologies (one per scope) saved through remember, which
    /// encrypted their `version` field, and two ordinary secrets. Returns the ontologies' ids.
    fn legacy_db(dir: &str) -> Vec<(aikoql_kernel::KOID, Option<&'static str>)> {
        use aikoql_kernel::{Metadata, RememberRequest, Subject, Value};
        let old = secret_enc(dir);
        TEMP_PATHS.with(|t| t.borrow_mut().paths.push(old.key_path.clone().into()));
        let (k, _) = super::open_kernel(dir, &old, false, None).unwrap();
        k.set_pre_governance_policy(
            aikoql_kernel::knowledge::ontology::ONTOLOGY_TYPE,
            super::EncryptionPolicy::new(["version"]),
        );
        let legacy = k.clone_handle().with_ungoverned_ontology_writes(true);
        let mut out = Vec::new();
        for (tenant, ns) in LEGACY_NS {
            let mut def = aikoql_kernel::OntologyDef {
                namespace: ns.into(),
                version: "7".into(),
                ..Default::default()
            };
            def.classes.insert(
                "Thing".into(),
                aikoql_kernel::ClassDef {
                    name: "Thing".into(),
                    ..Default::default()
                },
            );
            let mut subject = Subject::with_roles("alice", &["admin"]);
            if let Some(t) = tenant {
                subject = subject.in_tenant(t);
            }
            let mut ctx = aikoql_kernel::KnowledgeContext::new(subject);
            ctx.tenant = tenant.map(String::from);
            let mut req = RememberRequest::create(
                ctx,
                Metadata {
                    type_name: aikoql_kernel::knowledge::ontology::ONTOLOGY_TYPE.into(),
                    tenant: tenant.map(String::from),
                    schema_version: 1,
                    tags: vec![],
                },
            );
            req.properties = def.to_property_map();
            let r = legacy.remember(req).unwrap();
            let raw = k.raw_object_at(&r.koid, r.commit_ts).unwrap().unwrap();
            assert!(
                matches!(raw.properties.get("version"), Some(Value::Bytes(_))),
                "the legacy ontology holds ciphertext at rest"
            );
            out.push((r.koid, tenant));
        }
        drop(legacy);
        put_secret(&k, Some("t1"), "alpha");
        put_secret(&k, None, "beta");
        out
    }

    /// The encryption settings an operator runs the new binary with, through the real config
    /// loader: the ordinary policy, plus (or not) the decrypt-only setting for legacy ontologies.
    fn loaded_enc(dir: &str, legacy_decrypt: bool) -> super::RuntimeEncryption {
        let mut toml = format!(
            "[encryption]\nenabled = true\nkey_path = \"{}.key\"\npassphrase = \"pw\"\n\n\
             [encryption.policies]\nSecret = [\"pin\"]\n",
            // a Windows temp path holds backslashes; raw, TOML reads them as escape starts
            dir.replace('\\', "\\\\")
        );
        if legacy_decrypt {
            toml.push_str("\n[encryption.legacy_decrypt]\nOntology = [\"version\"]\n");
        }
        let path = format!("{dir}.toml");
        std::fs::write(&path, toml).unwrap();
        TEMP_PATHS.with(|t| t.borrow_mut().paths.push(path.clone().into()));
        let args: Vec<String> = ["aikoql", "--config", &path]
            .iter()
            .map(|s| s.to_string())
            .collect();
        crate::config::load(&args, None, None)
            .expect("the post-upgrade config loads")
            .encryption
    }

    /// One REST call as an admin, as the server routes it.
    fn rest(
        k: &aikoql_kernel::Kernel,
        dir: &str,
        method: &str,
        path: &str,
        body: serde_json::Value,
    ) -> (String, serde_json::Value) {
        use std::collections::HashMap;
        use std::sync::Mutex;
        let sessions = Mutex::new(HashMap::new());
        sessions.lock().unwrap().insert(
            "tok".into(),
            crate::HttpSession {
                cloud_tenant: None,
                username: "admin".into(),
                roles: vec!["admin".into()],
                created: std::time::Instant::now(),
                ttl_secs: 86_400,
            },
        );
        let rate = Mutex::new(crate::rate_limiter::RateLimiter::new(false, 1));
        let (status, _ct, out) = crate::api_rest::route_v1(
            method,
            path,
            &body.to_string(),
            k,
            dir,
            &sessions,
            Some("tok".into()),
            &rate,
            None,
        );
        (
            status,
            serde_json::from_str(&out).unwrap_or(serde_json::json!({ "raw": out })),
        )
    }

    fn tenant_query(tenant: Option<&str>) -> String {
        tenant.map(|t| format!("?tenant={t}")).unwrap_or_default()
    }

    /// The upgrade the review asked for: a database encrypted under the old governed-type policy,
    /// opened with the supported post-upgrade config (the ordinary policy, plus decrypt-only for
    /// the legacy ontologies) through the real loader. Both scopes' legacy ontologies read as
    /// plaintext through REST, and the DEK roll is refused, naming the migration command, before
    /// it swaps any key.
    #[test]
    fn kr008_an_upgraded_database_reads_its_legacy_ontologies_and_refuses_the_roll() {
        let _guard = ENV_LOCK.lock().unwrap();
        let dir = scratch("kr008");
        let legacy = legacy_db(&dir);
        let enc = loaded_enc(&dir, true);
        {
            let (opened, _) = super::open_kernel(&dir, &enc, false, None).unwrap();
            // the server hands its workers handles cloned from the opened kernel
            let cloned = opened.clone_handle();
            for ((koid, tenant), k) in legacy.iter().flat_map(|l| [(l, &opened), (l, &cloned)]) {
                let (status, body) = rest(
                    k,
                    &dir,
                    "GET",
                    &format!("/api/v1/get/{}{}", koid.to_hex(), tenant_query(*tenant)),
                    serde_json::json!({}),
                );
                assert_eq!(status, "200 OK", "{body}");
                assert_eq!(
                    body["data"]["properties"]["version"], "7",
                    "{tenant:?}: {body}"
                );
            }
        }
        let err = super::roll_deks(&dir, &enc).expect_err("a roll over legacy ciphertext");
        assert!(
            err.to_string().contains("aikoql key migrate-governed"),
            "{err}"
        );
        let (k, _) = super::open_kernel(&dir, &enc, false, None).unwrap();
        assert_eq!(
            k.field_envelope().unwrap().prev_key("t1"),
            None,
            "the refused roll swapped no key"
        );
    }

    /// The review's scenario: an operator removed the governed-type policy to start the new
    /// binary and configured nothing else. The server starts; the roll is refused, naming the
    /// migration command, instead of stranding the legacy ciphertext under a retired key.
    #[test]
    fn kr010_without_legacy_decrypt_the_roll_is_refused_by_name() {
        let _guard = ENV_LOCK.lock().unwrap();
        let dir = scratch("kr010");
        legacy_db(&dir);
        let enc = loaded_enc(&dir, false);
        drop(super::open_kernel(&dir, &enc, false, None).expect("the server starts"));
        let err = super::roll_deks(&dir, &enc).expect_err("a roll over legacy ciphertext");
        assert!(
            err.to_string().contains("aikoql key migrate-governed"),
            "{err}"
        );
        let (k, _) = super::open_kernel(&dir, &enc, false, None).unwrap();
        assert_eq!(k.field_envelope().unwrap().prev_key("t1"), None);
    }

    /// The impact reports publication stored for one ontology.
    fn impacts_of(
        k: &aikoql_kernel::Kernel,
        koid: &aikoql_kernel::KOID,
    ) -> Vec<aikoql_kernel::KnowledgeObject> {
        let subj = aikoql_kernel::Subject::with_roles("system", &["admin"]).internal();
        k.scan_by_type(&subj, aikoql_kernel::knowledge::governance::IMPACT_TYPE)
            .unwrap()
            .into_iter()
            .filter(|ko| {
                ko.properties.get("ontology") == Some(&aikoql_kernel::Value::Text(koid.to_hex()))
            })
            .collect()
    }

    /// The upgrade path end to end: the migration republishes each legacy ontology through
    /// publication as plaintext (one new version, an impact report that says its dependents are
    /// unknown); REST then serves it as the active ontology and a save naming GET's version lands.
    /// The roll re-encrypts the ordinary objects only; after a restart a re-run of the roll moves
    /// nothing and the ontologies still read as plaintext. A second migration finds nothing.
    #[test]
    fn kr011_migrate_governed_then_roll_restart_and_reroll() {
        let _guard = ENV_LOCK.lock().unwrap();
        let _serial = crate::http::ontology_serial();
        let dir = scratch("kr011");
        let legacy = legacy_db(&dir);
        let enc = loaded_enc(&dir, true);
        assert_eq!(super::migrate_governed(&dir, &enc).unwrap(), 2);
        {
            let (k, _) = super::open_kernel(&dir, &enc, false, None).unwrap();
            assert!(k.governed_ciphertext().unwrap().is_empty());
            for ((koid, tenant), (_, ns)) in legacy.iter().zip(LEGACY_NS) {
                // history is served as stored, never decrypted
                let subj = aikoql_kernel::Subject::with_roles("system", &["admin"]).internal();
                let head = k
                    .history(subj, koid)
                    .unwrap()
                    .into_iter()
                    .map(|(_, ko)| ko)
                    .max_by_key(|ko| ko.version)
                    .unwrap();
                assert_eq!(head.version, 2, "one publication, never an in-place bump");
                assert_eq!(
                    head.properties.get("version"),
                    Some(&aikoql_kernel::Value::Text("7".into())),
                    "plaintext at rest"
                );
                let impacts = impacts_of(&k, koid);
                assert_eq!(impacts.len(), 1, "{tenant:?}");
                assert_eq!(
                    impacts[0].properties.get("dependents_truncated"),
                    Some(&aikoql_kernel::Value::Bool(true)),
                    "the migration does not know the dependents"
                );
                let q = tenant_query(*tenant);
                let (status, body) = rest(
                    &k,
                    &dir,
                    "GET",
                    &format!("/api/v1/ontology{q}"),
                    serde_json::json!({}),
                );
                assert_eq!(status, "200 OK", "{body}");
                assert_eq!(body["data"]["properties"]["version"], "7", "{body}");
                let version = body["data"]["version"].as_u64().expect("a version");
                assert_eq!(version, 2, "{body}");
                let def = serde_json::json!({
                    "namespace": ns, "version": "7",
                    "classes": [{"name": "Thing"}, {"name": "More"}],
                    "relationships": [], "mappings": [],
                });
                let (status, body) = rest(
                    &k,
                    &dir,
                    "POST",
                    "/api/v1/ontology",
                    serde_json::json!({"definition": def, "expected_version": version,
                                       "tenant": tenant}),
                );
                assert_eq!(status, "200 OK", "a save naming GET's version: {body}");
            }
        }
        assert_eq!(
            super::roll_deks(&dir, &enc).unwrap(),
            2,
            "the two secrets only"
        );
        // a restart, then the roll again: a new rotation, the two secrets move again and the
        // migrated ontologies (plaintext) are untouched
        assert_eq!(super::roll_deks(&dir, &enc).unwrap(), 2);
        let (k, _) = super::open_kernel(&dir, &enc, false, None).unwrap();
        for (koid, tenant) in &legacy {
            let (status, body) = rest(
                &k,
                &dir,
                "GET",
                &format!("/api/v1/get/{}{}", koid.to_hex(), tenant_query(*tenant)),
                serde_json::json!({}),
            );
            assert_eq!(status, "200 OK", "{body}");
            assert_eq!(body["data"]["properties"]["version"], "7", "{body}");
            assert_eq!(body["data"]["version"], 3, "migration + one save: {body}");
        }
        drop(k);
        assert_eq!(super::migrate_governed(&dir, &enc).unwrap(), 0);
    }

    /// Without the decrypt-only setting the migration cannot read the legacy fields: it is
    /// refused, naming the setting, and writes nothing.
    #[test]
    fn kr012_migrate_governed_without_legacy_decrypt_is_refused_by_name() {
        let _guard = ENV_LOCK.lock().unwrap();
        let dir = scratch("kr012");
        let legacy = legacy_db(&dir);
        let enc = loaded_enc(&dir, false);
        let err = super::migrate_governed(&dir, &enc).expect_err("a migration with no key map");
        assert!(
            err.to_string().contains("[encryption.legacy_decrypt]"),
            "{err}"
        );
        let (k, _) = super::open_kernel(&dir, &enc, false, None).unwrap();
        assert_eq!(k.governed_ciphertext().unwrap().len(), 2);
        for (koid, _) in &legacy {
            assert!(impacts_of(&k, koid).is_empty(), "nothing was published");
        }
    }

    /// Decrypt-only never encrypts: an ontology written while it is configured is stored as
    /// plaintext, even through the legacy remember path.
    #[test]
    fn kr013_legacy_decrypt_never_encrypts_a_write() {
        use aikoql_kernel::{Metadata, RememberRequest, Subject, Value};
        let _guard = ENV_LOCK.lock().unwrap();
        let dir = scratch("kr013");
        let enc = loaded_enc(&dir, true);
        let (k, _) = super::open_kernel(&dir, &enc, false, None).unwrap();
        let legacy = k.clone_handle().with_ungoverned_ontology_writes(true);
        let mut def = aikoql_kernel::OntologyDef {
            namespace: "kr013".into(),
            version: "7".into(),
            ..Default::default()
        };
        def.classes.insert(
            "Thing".into(),
            aikoql_kernel::ClassDef {
                name: "Thing".into(),
                ..Default::default()
            },
        );
        let mut req = RememberRequest::create(
            Subject::with_roles("alice", &["admin"]),
            Metadata {
                type_name: aikoql_kernel::knowledge::ontology::ONTOLOGY_TYPE.into(),
                tenant: None,
                schema_version: 1,
                tags: vec![],
            },
        );
        req.properties = def.to_property_map();
        let r = legacy.remember(req).unwrap();
        let raw = k.raw_object_at(&r.koid, r.commit_ts).unwrap().unwrap();
        assert_eq!(
            raw.properties.get("version"),
            Some(&Value::Text("7".into()))
        );
    }

    /// A legacy ontology the old release forgot keeps its ciphertext in a deleted head. The
    /// migration leaves it alone: a forgotten ontology gets no publication (no new version, no
    /// impact report, decision or active-version record), and the roll still runs.
    #[test]
    fn kr014_a_forgotten_legacy_ontology_is_not_republished() {
        use aikoql_kernel::{ForgetMode, LifecycleState, Subject};
        let _guard = ENV_LOCK.lock().unwrap();
        let _serial = crate::http::ontology_serial();
        let dir = scratch("kr014");
        let legacy = legacy_db(&dir);
        let (gone, gone_tenant) = legacy[1];
        {
            // the old release forgot ontologies like any record: a tombstone keeping its fields
            let (k, _) = super::open_kernel(&dir, &secret_enc(&dir), false, None).unwrap();
            k.set_pre_governance_policy(
                aikoql_kernel::knowledge::ontology::ONTOLOGY_TYPE,
                super::EncryptionPolicy::new(["version"]),
            );
            let mut alice = Subject::with_roles("alice", &["admin"]);
            if let Some(t) = gone_tenant {
                alice = alice.in_tenant(t);
            }
            k.clone_handle()
                .with_ungoverned_ontology_writes(true)
                .forget(alice, &gone, ForgetMode::Tombstone, None, None)
                .unwrap();
        }
        let enc = loaded_enc(&dir, true);
        assert_eq!(
            super::migrate_governed(&dir, &enc).unwrap(),
            1,
            "the live legacy ontology only"
        );
        {
            let (k, _) = super::open_kernel(&dir, &enc, false, None).unwrap();
            assert!(
                impacts_of(&k, &gone).is_empty(),
                "a forgotten ontology got a publication"
            );
            let (_, version, _, state) = k
                .scan_heads()
                .unwrap()
                .into_iter()
                .find(|(koid, ..)| *koid == gone)
                .unwrap();
            assert_eq!(version, 2, "saved, then forgotten; nothing after");
            assert_eq!(state, LifecycleState::Deleted);
        }
        assert_eq!(
            super::roll_deks(&dir, &enc).unwrap(),
            2,
            "the roll runs: the two secrets"
        );
    }

    /// Every roll is a real rotation: an operator rolling twice (after a suspected leak) gets
    /// fresh data keys both times and every encrypted field moves both times, across restarts
    /// and a KEK rotation between them; each retired generation still opens the history it
    /// encrypted.
    #[test]
    fn kr015_every_roll_mints_a_new_generation_and_keeps_the_old_ones() {
        use aikoql_kernel::security::crypto::{Aes256Gcm, Crypto};
        use aikoql_kernel::security::{EncryptionPolicy, FieldCrypto};
        use aikoql_kernel::Subject;
        use std::sync::Arc;
        let dir = scratch("kr015");
        let enc = secret_enc(&dir);
        TEMP_PATHS.with(|t| t.borrow_mut().paths.push(enc.key_path.clone().into()));
        let key_of = |dir: &str| {
            let k = super::open_kernel(dir, &enc, false, None).unwrap().0;
            k.field_envelope().unwrap().tenant_key("t1").unwrap()
        };
        let want = {
            let (k, _) = super::open_kernel(&dir, &enc, false, None).unwrap();
            vec![
                put_secret(&k, Some("t1"), "alpha"),
                put_secret(&k, None, "beta"),
            ]
        };
        // An unscoped admin reads tenant history under the object's tenant key.
        // This must hold even before rotation, then continue to hold after each roll.
        {
            let (k, _) = super::open_kernel(&dir, &enc, false, None).unwrap();
            let admin = Subject::with_roles("system", &["admin"]).internal();
            for (koid, _, _) in &want {
                assert_eq!(k.history(admin.clone(), koid).unwrap().len(), 1);
            }
        }
        let gen0 = key_of(&dir);
        assert_eq!(super::roll_deks(&dir, &enc).unwrap(), 2, "first roll");
        let gen1 = key_of(&dir);
        super::rotate_keys(&dir, &enc).unwrap();
        assert_eq!(
            super::roll_deks(&dir, &enc).unwrap(),
            2,
            "a second roll moves every field again"
        );
        let gen2 = key_of(&dir);
        assert_ne!(gen1, gen0, "the first roll minted a generation");
        assert_ne!(gen2, gen1, "the second roll minted another");
        assert_ne!(gen2, gen0);
        // a KEK rotation after both rolls rewraps every retired generation, not only the newest
        super::rotate_keys(&dir, &enc).unwrap();
        read_all(&dir, &enc, &want);

        let (k, _) = super::open_kernel(&dir, &enc, false, None).unwrap();
        let fc = FieldCrypto::new(
            Arc::new(Crypto::new(Box::new(Aes256Gcm::new()))),
            k.field_envelope().unwrap(),
        );
        let policy = EncryptionPolicy::new(["pin"]);
        let admin = Subject::with_roles("system", &["admin"]).internal();
        for (koid, tenant, pin) in &want {
            let history = k.history(admin.clone(), koid).unwrap();
            assert_eq!(
                history.iter().map(|(_, ko)| ko.version).max(),
                Some(3),
                "one version per roll"
            );
            // the history each retired generation encrypted still opens
            for (_, ko) in history {
                let mut props = ko.properties.clone();
                let tenant = tenant.as_deref().unwrap_or("default");
                fc.decrypt_fields(tenant, "Secret", &mut props, &policy)
                    .unwrap_or_else(|e| panic!("version {} of {koid:?}: {e}", ko.version));
                assert_eq!(
                    props.get("pin"),
                    Some(&aikoql_kernel::Value::Text(pin.clone()))
                );
            }
        }
        assert_eq!(
            k.field_envelope().unwrap().prev_keys("t1"),
            vec![gen1, gen0],
            "both retired generations kept, newest first"
        );
    }

    #[test]
    fn kr024_admin_created_tenant_field_uses_the_stored_tenant_key() {
        use aikoql_kernel::{Metadata, RememberRequest, Subject, Value};
        let dir = scratch("kr024");
        let enc = secret_enc(&dir);
        TEMP_PATHS.with(|t| t.borrow_mut().paths.push(enc.key_path.clone().into()));
        let admin = Subject::with_roles("system", &["admin"]).internal();
        let id = {
            let (k, _) = super::open_kernel(&dir, &enc, false, None).unwrap();
            let mut req = RememberRequest::create(
                admin.clone(),
                Metadata {
                    type_name: "Secret".into(),
                    tenant: Some("t1".into()),
                    schema_version: 1,
                    tags: vec![],
                },
            );
            req.properties
                .insert("pin".into(), Value::Text("alpha".into()));
            let id = k.remember(req).unwrap().koid;
            assert_eq!(
                k.get(admin.clone(), &id).unwrap().properties.get("pin"),
                Some(&Value::Text("alpha".into()))
            );
            id
        };
        let (reopened, _) = super::open_kernel(&dir, &enc, false, None).unwrap();
        assert_eq!(
            reopened.get(admin, &id).unwrap().properties.get("pin"),
            Some(&Value::Text("alpha".into()))
        );
    }

    #[test]
    fn kr025_reads_prior_admin_tenant_record_encrypted_under_default_key() {
        use aikoql_kernel::security::crypto::{Aes256Gcm, Crypto};
        use aikoql_kernel::security::{EncryptionPolicy, FieldCrypto};
        use aikoql_kernel::{Metadata, RememberRequest, Subject, Value};
        use std::sync::Arc;
        let dir = scratch("kr025");
        let enc = secret_enc(&dir);
        TEMP_PATHS.with(|t| t.borrow_mut().paths.push(enc.key_path.clone().into()));
        let admin = Subject::with_roles("system", &["admin"]).internal();
        let id = {
            let (k, _) = super::open_kernel(&dir, &enc, false, None).unwrap();
            // Persist the default DEK as the prior writer did when it encrypted.
            put_secret(&k, None, "seed");
            let fc = FieldCrypto::new(
                Arc::new(Crypto::new(Box::new(Aes256Gcm::new()))),
                k.field_envelope().unwrap(),
            );
            let mut props = aikoql_kernel::PropertyMap::new();
            props.insert("pin".into(), Value::Text("old".into()));
            fc.encrypt_fields(
                "default",
                "Secret",
                &mut props,
                &EncryptionPolicy::new(["pin"]),
            )
            .unwrap();
            let mut req = RememberRequest::create(
                admin.clone(),
                Metadata {
                    type_name: "Secret".into(),
                    tenant: Some("t1".into()),
                    schema_version: 1,
                    tags: vec![],
                },
            );
            req.properties = props;
            let id = k.remember(req).unwrap().koid;
            assert_eq!(
                k.get(admin.clone(), &id).unwrap().properties.get("pin"),
                Some(&Value::Text("old".into()))
            );
            id
        };
        let (reopened, _) = super::open_kernel(&dir, &enc, false, None).unwrap();
        assert_eq!(
            reopened.get(admin, &id).unwrap().properties.get("pin"),
            Some(&Value::Text("old".into()))
        );
    }

    /// A roll stopped part-way (a crash) is resumed by the next run under the same generation,
    /// migrating only what is left; the run after a completed roll is a new rotation.
    /// No roll loses data: a legacy ontology forgotten before the upgrade, then the migration,
    /// two rolls, a KEK rotation and a restart — every stored version of every legacy ontology,
    /// the tombstone included, still opens under a kept generation.
    #[test]
    fn kr017_two_rolls_after_the_upgrade_keep_every_version_and_tombstone_readable() {
        use aikoql_kernel::security::crypto::{Aes256Gcm, Crypto};
        use aikoql_kernel::{ForgetMode, Subject, Value};
        use std::sync::Arc;
        let _guard = ENV_LOCK.lock().unwrap();
        let _serial = crate::http::ontology_serial();
        let dir = scratch("kr017");
        let legacy = legacy_db(&dir);
        let (gone, gone_tenant) = legacy[1];
        {
            let (k, _) = super::open_kernel(&dir, &secret_enc(&dir), false, None).unwrap();
            k.set_pre_governance_policy(
                aikoql_kernel::knowledge::ontology::ONTOLOGY_TYPE,
                super::EncryptionPolicy::new(["version"]),
            );
            let mut alice = Subject::with_roles("alice", &["admin"]);
            if let Some(t) = gone_tenant {
                alice = alice.in_tenant(t);
            }
            k.clone_handle()
                .with_ungoverned_ontology_writes(true)
                .forget(alice, &gone, ForgetMode::Tombstone, None, None)
                .unwrap();
        }
        let enc = loaded_enc(&dir, true);
        assert_eq!(super::migrate_governed(&dir, &enc).unwrap(), 1);
        assert_eq!(super::roll_deks(&dir, &enc).unwrap(), 2, "the two secrets");
        assert_eq!(super::roll_deks(&dir, &enc).unwrap(), 2, "and again");
        super::rotate_keys(&dir, &enc).unwrap();

        let (k, _) = super::open_kernel(&dir, &enc, false, None).unwrap();
        let fc = aikoql_kernel::security::FieldCrypto::new(
            Arc::new(Crypto::new(Box::new(Aes256Gcm::new()))),
            k.field_envelope().unwrap(),
        );
        let admin = Subject::with_roles("system", &["admin"]).internal();
        let mut opened = 0;
        for (koid, tenant) in &legacy {
            let mut versions: Vec<_> = k
                .history(admin.clone(), koid)
                .unwrap()
                .into_iter()
                .map(|(ts, _)| k.raw_object_at(koid, ts).unwrap().unwrap())
                .collect();
            // Inspect stored ciphertext, not the decrypted public history.
            // The tombstone is the head: history does not list it.
            let (_, _, ts, _) = k
                .scan_heads()
                .unwrap()
                .into_iter()
                .find(|(id, ..)| id == koid)
                .unwrap();
            versions.push(k.raw_object_at(koid, ts).unwrap().unwrap());
            for ko in versions {
                let tenants: Vec<&str> = match tenant {
                    Some(t) => vec![t, "default"],
                    None => vec!["default"],
                };
                match ko.properties.get("version") {
                    Some(Value::Bytes(b)) => {
                        assert_eq!(
                            fc.open_field(&tenants, "version", b),
                            Some(Value::Text("7".into())),
                            "version {} of {koid:?} no longer opens",
                            ko.version
                        );
                        opened += 1;
                    }
                    Some(Value::Text(t)) => assert_eq!(t, "7"),
                    other => panic!("version {} of {koid:?}: {other:?}", ko.version),
                }
            }
        }
        assert!(
            opened >= 3,
            "v1 of each ontology and the tombstone hold ciphertext: {opened}"
        );
    }

    /// A pre-governance store: field encryption with the v0.5.2 policies (Secret, and the given
    /// governed type), and a handle whose plain writes may store governed records.
    fn pre_governance(
        dir: &str,
        ty: &str,
        field: &str,
    ) -> (aikoql_kernel::Kernel, aikoql_kernel::Kernel) {
        let enc = secret_enc(dir);
        TEMP_PATHS.with(|t| t.borrow_mut().paths.push(enc.key_path.clone().into()));
        let (k, _) = super::open_kernel(dir, &enc, false, None).unwrap();
        k.set_pre_governance_policy(ty, super::EncryptionPolicy::new([field]));
        let legacy = k.clone_handle().with_ungoverned_ontology_writes(true);
        (k, legacy)
    }

    fn ontology_props(ns: &str) -> aikoql_kernel::PropertyMap {
        let mut def = aikoql_kernel::OntologyDef {
            namespace: ns.into(),
            version: "7".into(),
            ..Default::default()
        };
        def.classes.insert(
            "Thing".into(),
            aikoql_kernel::ClassDef {
                name: "Thing".into(),
                ..Default::default()
            },
        );
        def.to_property_map()
    }

    fn head_of(k: &aikoql_kernel::Kernel, koid: &aikoql_kernel::KOID) -> (u64, u64) {
        let (_, version, ts, _) = k
            .scan_heads()
            .unwrap()
            .into_iter()
            .find(|(id, ..)| id == koid)
            .unwrap();
        (version, ts)
    }

    /// A tenant's ontology that a tenant-less admin saved before governed writes was encrypted
    /// under the default key: it is counted, migrated and plaintext afterwards.
    #[test]
    fn kr018_a_tenant_ontology_under_the_default_key_migrates() {
        use aikoql_kernel::{KnowledgeContext, Metadata, RememberRequest, Subject, Value};
        let _guard = ENV_LOCK.lock().unwrap();
        let _serial = crate::http::ontology_serial();
        let dir = scratch("kr018");
        let koid = {
            let (_k, legacy) = pre_governance(
                &dir,
                aikoql_kernel::knowledge::ontology::ONTOLOGY_TYPE,
                "version",
            );
            let mut req = RememberRequest::create(
                KnowledgeContext::new(Subject::with_roles("root", &["admin"])),
                Metadata {
                    type_name: aikoql_kernel::knowledge::ontology::ONTOLOGY_TYPE.into(),
                    tenant: Some("acme".into()),
                    schema_version: 1,
                    tags: vec![],
                },
            );
            req.properties = ontology_props("acme-shop");
            legacy.remember(req).unwrap().koid
        };
        let enc = loaded_enc(&dir, true);
        assert_eq!(
            super::migrate_governed(&dir, &enc).unwrap(),
            1,
            "counted and migrated"
        );
        let (k, _) = super::open_kernel(&dir, &enc, false, None).unwrap();
        let (version, ts) = head_of(&k, &koid);
        assert_eq!(version, 2, "one publication");
        assert_eq!(
            k.raw_object_at(&koid, ts)
                .unwrap()
                .unwrap()
                .properties
                .get("version"),
            Some(&Value::Text("7".into())),
            "plaintext at rest"
        );
    }

    /// Detection looks keys up, never mints one: a tenant that never encrypted anything still has
    /// no key after a value of theirs that only looks like ciphertext is inspected and reported.
    #[test]
    fn kr019_detection_mints_no_key_and_a_lookalike_value_blocks_nothing() {
        use aikoql_kernel::{Metadata, Subject, Value};
        let _guard = ENV_LOCK.lock().unwrap();
        let _serial = crate::http::ontology_serial();
        let dir = scratch("kr019");
        let enc = loaded_enc(&dir, true);
        TEMP_PATHS.with(|t| t.borrow_mut().paths.push(enc.key_path.clone().into()));
        let (k, _) = super::open_kernel(&dir, &enc, false, None).unwrap();
        put_secret(&k, Some("t1"), "1234");
        let mut props = ontology_props("ghost-shop");
        props.insert("attachment".into(), Value::Bytes(vec![0x01; 40]));
        let mut ctx = aikoql_kernel::KnowledgeContext::new(
            Subject::with_roles("ed", &["editor"]).in_tenant("ghost"),
        );
        ctx.tenant = Some("ghost".into());
        let published = k
            .publish_ontology(aikoql_kernel::knowledge::governance::Publication::direct(
                ctx,
                None,
                0,
                Metadata {
                    type_name: aikoql_kernel::knowledge::ontology::ONTOLOGY_TYPE.into(),
                    tenant: Some("ghost".into()),
                    schema_version: 1,
                    tags: vec![],
                },
                props,
            ))
            .unwrap();
        let left = k.legacy_ciphertext().unwrap();
        assert!(left.ontologies.is_empty(), "a lookalike value counts");
        assert_eq!(left.unopened, vec![published.koid], "reported by id");
        assert_eq!(
            k.field_envelope().unwrap().existing_key("ghost"),
            None,
            "detection minted a key for a tenant that never encrypted"
        );
        drop(k);
        assert_eq!(super::roll_deks(&dir, &enc).unwrap(), 1, "the roll runs");
    }

    /// The roll versions no tombstone and no governed record: a forgotten secret and a live legacy
    /// decision (a governed type the release before governed writes let `remember` store) keep
    /// their versions.
    #[test]
    fn kr020_the_roll_versions_no_tombstone_and_no_governed_record() {
        use aikoql_kernel::knowledge::governance::DECISION_TYPE;
        use aikoql_kernel::{
            ForgetMode, KnowledgeContext, Metadata, RememberRequest, Subject, Value,
        };
        let dir = scratch("kr020");
        let (decision, gone) = {
            let (k, legacy) = pre_governance(&dir, DECISION_TYPE, "rationale");
            let mut req = RememberRequest::create(
                KnowledgeContext::new(Subject::with_roles("alice", &["admin"])),
                Metadata {
                    type_name: DECISION_TYPE.into(),
                    tenant: None,
                    schema_version: 1,
                    tags: vec![],
                },
            );
            req.properties
                .insert("rationale".into(), Value::Text("approved in 2025".into()));
            let decision = legacy.remember(req).unwrap().koid;
            let (gone, _, _) = put_secret(&k, None, "old");
            k.forget(
                Subject::with_roles("alice", &["admin"]),
                &gone,
                ForgetMode::Tombstone,
                None,
                None,
            )
            .unwrap();
            put_secret(&k, None, "live");
            (decision, gone)
        };
        let before = {
            let (k, _) = super::open_kernel(&dir, &secret_enc(&dir), false, None).unwrap();
            (head_of(&k, &decision).0, head_of(&k, &gone).0)
        };
        {
            // an embedder that re-installs the pre-governance policy: the walk still skips both
            let (k, _) = super::open_kernel(&dir, &secret_enc(&dir), false, None).unwrap();
            k.set_pre_governance_policy(DECISION_TYPE, super::EncryptionPolicy::new(["rationale"]));
            assert_eq!(k.roll_field_deks().unwrap(), 1, "the live secret only");
            assert_eq!(
                head_of(&k, &decision).0,
                before.0,
                "the governed decision was versioned"
            );
            assert_eq!(
                head_of(&k, &gone).0,
                before.1,
                "the tombstone was versioned"
            );
        }
    }

    /// A Bytes value on an ordinary type that only looks like ciphertext (0x01, opened by no
    /// generation) blocks nothing: the roll runs, keeps the lookalike as it is, and re-encrypts
    /// the live secrets.
    #[test]
    fn kr021_the_roll_skips_a_lookalike_value_on_an_ordinary_type() {
        use aikoql_kernel::{KnowledgeContext, Metadata, RememberRequest, Subject, Value};
        let dir = scratch("kr021");
        let (k, legacy) = pre_governance(&dir, "Secret", "pin");
        // a plain Bytes value that starts 0x01, stored through the pre-governance handle
        let mut req = RememberRequest::create(
            KnowledgeContext::new(Subject::with_roles("alice", &["admin"])),
            Metadata {
                type_name: "Secret".into(),
                tenant: None,
                schema_version: 1,
                tags: vec![],
            },
        );
        req.properties.insert(
            "pin".into(),
            Value::Bytes(vec![0x01, 0xDE, 0xAD, 0xBE, 0xEF]),
        );
        let lookalike = legacy.remember(req).unwrap().koid;
        put_secret(&k, None, "live");
        drop(legacy);
        drop(k);
        let (k, _) = super::open_kernel(&dir, &secret_enc(&dir), false, None).unwrap();
        assert_eq!(
            k.roll_field_deks().unwrap(),
            1,
            "the live secret only; the lookalike aborts nothing"
        );
        let (look, _) = head_of(&k, &lookalike);
        assert_eq!(look, 1, "the lookalike was never versioned");
    }

    /// A tenant admin's Deny on aikoql-migrate cannot block the operator's migration: the
    /// migration is the process's own service (internal), held to no deployed policy, like the
    /// roll. A tenant deny cannot protect data from an operator who holds the DEKs anyway.
    #[test]
    fn kr022_a_tenant_deny_never_blocks_the_operator_s_migration() {
        use aikoql_kernel::knowledge::ontology::ONTOLOGY_TYPE;
        use aikoql_kernel::{KnowledgeContext, Metadata, RememberRequest, Subject};
        let _guard = ENV_LOCK.lock().unwrap();
        let _serial = crate::http::ontology_serial();
        let dir = scratch("kr022");
        let koid = {
            let (k, legacy) = pre_governance(&dir, ONTOLOGY_TYPE, "version");
            let mut req = RememberRequest::create(
                KnowledgeContext::new(Subject::with_roles("root", &["admin"])),
                Metadata {
                    type_name: ONTOLOGY_TYPE.into(),
                    tenant: Some("acme".into()),
                    schema_version: 1,
                    tags: vec![],
                },
            );
            req.properties = ontology_props("acme-shop");
            let koid = legacy.remember(req).unwrap().koid;
            // a tenant admin denies the migration principal in this tenant
            let admin = Subject::with_roles("acme-admin", &["admin"]).in_tenant("acme");
            k.deploy_policy(
                "BlockMigrate",
                "Deny",
                "aikoql-migrate",
                "Write",
                ONTOLOGY_TYPE,
                None,
                &admin,
            )
            .unwrap();
            koid
        };
        let enc = loaded_enc(&dir, true);
        assert_eq!(
            super::migrate_governed(&dir, &enc).unwrap(),
            1,
            "the operator's migration is held to no deployed policy"
        );
        let (k, _) = super::open_kernel(&dir, &enc, false, None).unwrap();
        let (version, ts) = head_of(&k, &koid);
        assert_eq!(version, 2, "one publication");
        assert_eq!(
            k.raw_object_at(&koid, ts)
                .unwrap()
                .unwrap()
                .properties
                .get("version"),
            Some(&aikoql_kernel::Value::Text("7".into())),
            "plaintext at rest"
        );
    }

    /// A Windows temp path in the config: the fixtures write the path into TOML, and a raw
    /// backslash there reads as an escape start (kr008 on the Windows runner). The write escapes
    /// them, so the config loads on any platform. On Windows the path is a real temp dir (the
    /// fixture writes the TOML there); elsewhere a Windows-shaped path stands in, so the escape
    /// is pinned on every platform.
    #[test]
    fn kr023_a_windows_temp_path_loads_through_the_config_loader() {
        #[cfg(windows)]
        let dir = std::env::temp_dir()
            .join("aikoql_mcp_backend_kr023")
            .display()
            .to_string();
        #[cfg(not(windows))]
        let dir = "C:\\Users\\runner\\AppData\\Local\\Temp\\aikoql_mcp_backend_kr023".to_string();
        // no key file: the config loader reads the path, it does not open it
        let enc = loaded_enc(&dir, true);
        assert!(enc.enabled);
        assert!(
            !enc.legacy_decrypt.is_empty(),
            "the decrypt-only policy loads"
        );
    }

    #[test]
    fn kr016_an_unfinished_roll_resumes_and_a_finished_one_rotates_again() {
        let dir = scratch("kr016");
        let enc = secret_enc(&dir);
        TEMP_PATHS.with(|t| t.borrow_mut().paths.push(enc.key_path.clone().into()));
        let key_of = |dir: &str| {
            let k = super::open_kernel(dir, &enc, false, None).unwrap().0;
            k.field_envelope().unwrap().tenant_key("t1").unwrap()
        };
        let want = {
            let (k, _) = super::open_kernel(&dir, &enc, false, None).unwrap();
            vec![
                put_secret(&k, Some("t1"), "alpha"),
                put_secret(&k, Some("t1"), "gamma"),
                put_secret(&k, None, "beta"),
            ]
        };
        let gen0 = key_of(&dir);
        {
            let (k, _) = super::open_kernel(&dir, &enc, false, None).unwrap();
            let crash = k
                .roll_field_deks_with(|n| match n {
                    1 => Err(aikoql_kernel::KError::Store(
                        "crash after one object".into(),
                    )),
                    _ => Ok(()),
                })
                .expect_err("the roll stops after one object");
            assert!(crash.to_string().contains("crash after one object"));
        }
        let gen1 = key_of(&dir);
        assert_ne!(gen1, gen0, "the stopped roll had swapped generations");
        read_all(&dir, &enc, &want);
        assert_eq!(
            super::roll_deks(&dir, &enc).unwrap(),
            2,
            "the re-run resumes: only the two objects left"
        );
        assert_eq!(key_of(&dir), gen1, "a resume mints nothing");
        assert_eq!(
            super::roll_deks(&dir, &enc).unwrap(),
            3,
            "after a completed roll the next one is a new rotation"
        );
        let gen2 = key_of(&dir);
        assert_ne!(gen2, gen1);
        read_all(&dir, &enc, &want);
        let (k, _) = super::open_kernel(&dir, &enc, false, None).unwrap();
        assert_eq!(
            k.field_envelope().unwrap().prev_keys("t1"),
            vec![gen1, gen0]
        );
    }

    /// AG-31 — kr007: the install guards fail closed BEFORE any AWS call:
    /// no encryption config, a missing key file, and a key file that is
    /// already a KMS pointer.
    #[test]
    fn kr007_install_guards_fail_before_touching_aws() {
        let dir = scratch("kr007");
        let enc = secret_enc(&dir);
        TEMP_PATHS.with(|t| t.borrow_mut().paths.push(enc.key_path.clone().into()));

        let plain = super::RuntimeEncryption {
            enabled: false,
            ..enc.clone()
        };
        assert!(
            super::install_to_kms(&plain, None).is_err(),
            "needs encryption"
        );

        let missing = super::RuntimeEncryption {
            key_path: format!("{dir}.never-created.key"),
            ..enc.clone()
        };
        assert!(
            super::install_to_kms(&missing, None).is_err(),
            "no key file, no install"
        );

        // A pointer file (written through the seam's mock-free format) is
        // already KMS-held — a second install refuses.
        let pointer = format!("{dir}.pointer.key");
        let mut raw = Vec::new();
        raw.extend_from_slice(b"AIKOQL-KMS1");
        std::fs::write(&pointer, &raw).unwrap();
        TEMP_PATHS.with(|t| t.borrow_mut().paths.push(pointer.clone().into()));
        let already = super::RuntimeEncryption {
            key_path: pointer,
            ..enc
        };
        assert!(
            super::install_to_kms(&already, None).is_err(),
            "a pointer file is already KMS-held"
        );
    }
}
