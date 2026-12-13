//! Red team (PR #77, b61b0f24): the governed-encryption config refusal and the upgrade path,
//! through the real binary only (`aikoql serve --config`, `aikoql key ...` with `./aikoql.toml`)
//! and REST. The legacy database is written on disk the way the server opens it (v2 engine,
//! key ring, encrypted store, envelope), with the v0.5.2 shape: an ordinary field policy on
//! `Ontology` and a plain `remember` of the ontology.

mod common;

use aikoql_kernel::knowledge::ontology::ONTOLOGY_TYPE;
use aikoql_kernel::security::crypto::{Aes256Gcm, Crypto};
use aikoql_kernel::security::envelope::Envelope;
use aikoql_kernel::security::field_crypto::EncryptionPolicy;
use aikoql_kernel::security::keyring::KeyRing;
use aikoql_kernel::security::kms::{KeyManager, LocalKms};
use aikoql_kernel::storage::encrypted::EncryptedStore;
use aikoql_kernel::storage::store::StorageEngine;
use aikoql_kernel::*;
use serde_json::{json, Value as J};
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::Arc;
use std::time::{Duration, Instant};

fn root(label: &str) -> PathBuf {
    let r = std::env::temp_dir().join(format!("aikoql-rt-{label}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&r);
    std::fs::create_dir_all(&r).unwrap();
    common::register_temp_path(&r);
    r
}

fn toml(root: &Path, policies: &str, legacy: &str) -> PathBuf {
    let p = root.join("aikoql.toml");
    std::fs::write(
        &p,
        format!(
            "[encryption]\nenabled = true\nkey_path = \"{}\"\npassphrase = \"pw\"\n\n\
             [encryption.policies]\n{policies}\n{legacy}",
            // a Windows temp path holds backslashes; raw, TOML reads them as escape starts
            root.join("db.key")
                .display()
                .to_string()
                .replace('\\', "\\\\")
        ),
    )
    .unwrap();
    p
}

/// `aikoql key <sub> <db>` run in `root`, so it reads `root/aikoql.toml`.
fn key(root: &Path, sub: &str, db: &Path) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_aikoql"));
    for (k, _) in std::env::vars() {
        if k.starts_with("AIKOQL_") {
            cmd.env_remove(k);
        }
    }
    cmd.current_dir(root)
        .args(["key", sub])
        .arg(db)
        .output()
        .expect("run aikoql key")
}

fn text(o: &Output) -> String {
    format!(
        "status {:?}\nstdout {}\nstderr {}",
        o.status.code(),
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    )
}

/// Open the database as the server does (engine.rs `open_kernel_with_ring`).
fn open(db: &Path, key_path: &Path) -> Kernel {
    let (engine, _admin) = aikoql_runtime::backend::open_engine_with(db, false).unwrap();
    let kp = key_path.to_string_lossy().into_owned();
    let kms: Arc<dyn KeyManager> = Arc::new(LocalKms::new(&kp));
    let crypto = Arc::new(Crypto::new(Box::new(Aes256Gcm::new())));
    let ring = KeyRing::open(kms.clone(), "pw", format!("{kp}.store-dek"), crypto.clone()).unwrap();
    let envelope = Arc::new(Envelope::init(&*kms, "pw", crypto.clone()).unwrap());
    let store: Arc<dyn StorageEngine> = Arc::new(EncryptedStore::new(
        engine,
        crypto.clone(),
        ring.store_key(),
    ));
    Kernel::open(store, Arc::new(SystemClock), 0xA9C9)
        .unwrap()
        .with_field_encryption(crypto, envelope)
        .unwrap()
}

/// A v0.5.2-shaped database: `Ontology.version` encrypted by an ordinary policy.
fn legacy_db(root: &Path) -> (PathBuf, KOID) {
    let db = root.join("db");
    let k = open(&db, &root.join("db.key"));
    k.set_pre_governance_policy(ONTOLOGY_TYPE, EncryptionPolicy::new(["version"]));
    k.set_pre_governance_policy("Secret", EncryptionPolicy::new(["pin"]));
    let legacy = k.clone_handle().with_ungoverned_ontology_writes(true);
    let mut d = OntologyDef {
        namespace: "shop".into(),
        version: "7".into(),
        ..Default::default()
    };
    d.classes.insert(
        "A".into(),
        ClassDef {
            name: "A".into(),
            ..Default::default()
        },
    );
    let admin = Subject::with_roles("admin", &["admin"]);
    let mut req = RememberRequest::create(
        admin.clone(),
        Metadata {
            type_name: ONTOLOGY_TYPE.into(),
            tenant: None,
            schema_version: 1,
            tags: vec![],
        },
    );
    req.properties = d.to_property_map();
    let r = legacy.remember(req).unwrap();
    let raw = k.raw_object_at(&r.koid, r.commit_ts).unwrap().unwrap();
    assert!(matches!(
        raw.properties.get("version"),
        Some(Value::Bytes(_))
    ));
    let mut req = RememberRequest::create(
        admin,
        Metadata {
            type_name: "Secret".into(),
            tenant: None,
            schema_version: 1,
            tags: vec![],
        },
    );
    req.properties
        .insert("pin".into(), Value::Text("1234".into()));
    legacy.remember(req).unwrap();
    drop(legacy);
    drop(k);
    (db, r.koid)
}

fn http(port: u16, method: &str, path: &str, token: Option<&str>, body: &J) -> (u16, J) {
    let body = body.to_string();
    let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(60))).unwrap();
    let auth = token
        .map(|t| format!("Authorization: Bearer {t}\r\n"))
        .unwrap_or_default();
    let req = format!(
        "{method} {path} HTTP/1.1\r\nHost: x\r\nContent-Type: application/json\r\n{auth}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    s.write_all(req.as_bytes()).unwrap();
    let mut out = Vec::new();
    s.read_to_end(&mut out).unwrap();
    let raw = String::from_utf8_lossy(&out).into_owned();
    let (head, body) = raw.split_once("\r\n\r\n").unwrap_or((&raw, ""));
    let status = head
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    (
        status,
        serde_json::from_str(body).unwrap_or_else(|_| json!({ "raw": body })),
    )
}

fn serve(root: &Path, db: &Path, cfg: &Path, log: &str) -> (common::Server, String) {
    let srv = common::spawn_server(
        db,
        &root.join(log),
        &[("AIKOQL_ADMIN_PASSWORD", "pw")],
        &["--config", cfg.to_str().unwrap()],
    );
    common::wait_health(srv.port, Instant::now() + Duration::from_secs(120));
    let (status, login) = http(
        srv.port,
        "POST",
        "/api/login",
        None,
        &json!({"username": "admin", "password": "pw"}),
    );
    assert_eq!(status, 200, "{login}");
    let token = login["token"].as_str().expect("token").to_string();
    (srv, token)
}

// ---------------------------------------------------------------------------------------------
// Config attacks (class 3: production entry point)
// ---------------------------------------------------------------------------------------------

/// Claim: an `[encryption.policies]` entry naming any governed type stops the config from loading,
/// for `serve` and for the `key` subcommands. Regression.
#[test]
fn cli01_policies_on_governed_types_are_refused_by_serve_and_key() {
    let r = root("cli01");
    for ty in [
        "Ontology",
        "aikoql:ontology-impact",
        "aikoql:decision",
        "aikoql:certification",
        "aikoql:governance-policy",
        "aikoql:active-ontology",
    ] {
        let cfg = toml(&r, &format!("Secret = [\"pin\"]\n\"{ty}\" = [\"x\"]\n"), "");
        let o = key(&r, "migrate-governed", &r.join("db"));
        assert_eq!(o.status.code(), Some(1), "{ty}: {}", text(&o));
        assert!(
            String::from_utf8_lossy(&o.stderr).contains(ty),
            "{}",
            text(&o)
        );
        let o = key(&r, "roll-deks", &r.join("db"));
        assert_eq!(o.status.code(), Some(1), "{ty}: {}", text(&o));
        let mut srv = common::spawn_server(
            &r.join("db"),
            &r.join("serve.log"),
            &[],
            &["--config", cfg.to_str().unwrap()],
        );
        let st = common::wait_exit(&mut srv.child, Instant::now() + Duration::from_secs(60));
        assert!(!st.success(), "serve started with a policy on {ty}");
        let log = std::fs::read_to_string(r.join("serve.log")).unwrap_or_default();
        assert!(log.contains(ty), "{log}");
    }
}

/// Attack: case variants and spacing of the governed names in `[encryption.policies]` load (type
/// names are case-sensitive, so they name ordinary types); the same variants in
/// `[encryption.legacy_decrypt]` are refused (not governed), so an operator cannot think a
/// decrypt-only setting is in force when it is not. Duplicate keys are refused by the parser.
#[test]
fn cli02_case_variants_and_duplicate_keys() {
    let r = root("cli02");
    let db = r.join("db");
    for variant in ["ontology", "ONTOLOGY", " Ontology", "AIKOQL:DECISION"] {
        toml(&r, &format!("\"{variant}\" = [\"version\"]\n"), "");
        let o = key(&r, "migrate-governed", &db);
        assert_eq!(
            o.status.code(),
            Some(0),
            "{variant:?} in policies: {}",
            text(&o)
        );
        toml(
            &r,
            "Secret = [\"pin\"]\n",
            &format!("[encryption.legacy_decrypt]\n\"{variant}\" = [\"version\"]\n"),
        );
        let o = key(&r, "migrate-governed", &db);
        assert_eq!(
            o.status.code(),
            Some(1),
            "{variant:?} in legacy_decrypt loaded: {}",
            text(&o)
        );
    }
    // the same key twice, bare and quoted
    toml(
        &r,
        "Secret = [\"pin\"]\nOntology = [\"a\"]\n\"Ontology\" = [\"b\"]\n",
        "",
    );
    let o = key(&r, "migrate-governed", &db);
    assert_eq!(o.status.code(), Some(1), "{}", text(&o));
    // policies and legacy_decrypt naming the same governed type
    toml(
        &r,
        "Ontology = [\"version\"]\n",
        "[encryption.legacy_decrypt]\nOntology = [\"version\"]\n",
    );
    let o = key(&r, "migrate-governed", &db);
    assert_eq!(o.status.code(), Some(1), "{}", text(&o));
    // dotted-key spelling of the same table
    std::fs::write(
        r.join("aikoql.toml"),
        format!(
            "encryption.enabled = true\nencryption.key_path = \"{}\"\nencryption.passphrase = \
             \"pw\"\nencryption.policies.Ontology = [\"version\"]\n",
            r.join("db.key").display().to_string().replace('\\', "\\\\")
        ),
    )
    .unwrap();
    let o = key(&r, "migrate-governed", &db);
    assert_eq!(o.status.code(), Some(1), "dotted keys loaded: {}", text(&o));
}

/// Claim: the migration is offline. Attack: run it while a server holds the database. It must
/// fail without writing, and the server keeps serving. Also: with encryption disabled it refuses.
#[test]
fn cli03_migrate_while_the_server_holds_the_database() {
    let r = root("cli03");
    let (db, _ont) = legacy_db(&r);
    let cfg = toml(
        &r,
        "Secret = [\"pin\"]\n",
        "[encryption.legacy_decrypt]\nOntology = [\"version\"]\n",
    );
    let (srv, token) = serve(&r, &db, &cfg, "serve.log");
    let o = key(&r, "migrate-governed", &db);
    assert_ne!(
        o.status.code(),
        Some(0),
        "the migration ran beside a live server: {}",
        text(&o)
    );
    let o = key(&r, "roll-deks", &db);
    assert_ne!(
        o.status.code(),
        Some(0),
        "the roll ran beside a live server: {}",
        text(&o)
    );
    let (status, body) = http(
        srv.port,
        "GET",
        "/api/v1/ontology",
        Some(&token),
        &json!({}),
    );
    assert_eq!(status, 200, "{body}");
    srv.shutdown();

    std::fs::write(r.join("aikoql.toml"), "[encryption]\nenabled = false\n").unwrap();
    let o = key(&r, "migrate-governed", &db);
    assert_eq!(o.status.code(), Some(1), "{}", text(&o));
}

/// Claim (class 4): from data the previous release persisted, the supported configuration reads
/// it, `migrate-governed` moves it to plaintext once, `roll-deks` then runs, and after a restart the
/// ontology reads and saves with the version GET reports.
#[test]
fn cli04_upgrade_migrate_roll_restart_read_save() {
    let r = root("cli04");
    let (db, ont) = legacy_db(&r);

    // the old config no longer loads
    toml(&r, "Secret = [\"pin\"]\nOntology = [\"version\"]\n", "");
    let o = key(&r, "migrate-governed", &db);
    assert_eq!(o.status.code(), Some(1), "{}", text(&o));

    // without legacy_decrypt: the roll refuses, the migration refuses, nothing is written
    toml(&r, "Secret = [\"pin\"]\n", "");
    let o = key(&r, "roll-deks", &db);
    assert_eq!(o.status.code(), Some(1), "{}", text(&o));
    assert!(
        String::from_utf8_lossy(&o.stderr).contains("migrate-governed"),
        "{}",
        text(&o)
    );
    let o = key(&r, "migrate-governed", &db);
    assert_eq!(o.status.code(), Some(1), "{}", text(&o));
    let stderr = String::from_utf8_lossy(&o.stderr);
    assert!(
        !stderr.contains("pw"),
        "the passphrase in an error: {stderr}"
    );

    // the supported config: migrate, re-run, roll
    let cfg = toml(
        &r,
        "Secret = [\"pin\"]\n",
        "[encryption.legacy_decrypt]\nOntology = [\"version\"]\n",
    );
    let o = key(&r, "migrate-governed", &db);
    assert_eq!(o.status.code(), Some(0), "{}", text(&o));
    assert!(
        String::from_utf8_lossy(&o.stdout).contains("\"ontologies\":1"),
        "{}",
        text(&o)
    );
    let o = key(&r, "migrate-governed", &db);
    assert!(
        String::from_utf8_lossy(&o.stdout).contains("\"ontologies\":0"),
        "{}",
        text(&o)
    );
    let o = key(&r, "roll-deks", &db);
    assert_eq!(o.status.code(), Some(0), "{}", text(&o));

    for (boot, want) in [("serve1.log", "7"), ("serve2.log", "8")] {
        let (srv, token) = serve(&r, &db, &cfg, boot);
        let (status, body) = http(
            srv.port,
            "GET",
            &format!("/api/v1/get/{}", ont.to_hex()),
            Some(&token),
            &json!({}),
        );
        assert_eq!(status, 200, "{boot}: {body}");
        assert_eq!(
            body["data"]["properties"]["version"],
            json!(want),
            "{boot}: {body}"
        );
        // decrypt-only never opens a write path: a plain remember of a governed type is refused
        for ty in ["Ontology", "aikoql:decision", "aikoql:certification"] {
            let (status, body) = http(
                srv.port,
                "POST",
                "/api/v1/remember",
                Some(&token),
                &json!({"type_name": ty, "properties": {"version": "9", "rationale": "x"}}),
            );
            assert_ne!(
                status, 200,
                "{boot}: a plain remember of {ty} was stored: {body}"
            );
        }
        let (status, body) = http(
            srv.port,
            "POST",
            "/api/v1/remember",
            Some(&token),
            &json!({"koid": ont.to_hex(), "type_name": "Note", "properties": {"version": "9"}}),
        );
        assert_ne!(
            status, 200,
            "{boot}: the ontology was retyped by a plain write: {body}"
        );
        let (status, body) = http(
            srv.port,
            "GET",
            "/api/v1/ontology",
            Some(&token),
            &json!({}),
        );
        assert_eq!(status, 200, "{boot}: {body}");
        let version = body["data"]["version"].as_u64().expect("a version");
        let (status, saved) = http(
            srv.port,
            "POST",
            "/api/v1/ontology",
            Some(&token),
            &json!({
                "definition": {"namespace": "shop", "version": "8",
                    "classes": [{"name": "A"}, {"name": format!("B{version}")}],
                    "relationships": [], "mappings": []},
                "expected_version": version,
            }),
        );
        assert_eq!(
            status, 200,
            "{boot}: a save naming GET's version {version}: {saved}"
        );
        srv.shutdown();
    }
    // the roll stays usable after the upgrade (a second distinct roll is "known": it mints nothing)
    let o = key(&r, "roll-deks", &db);
    assert_eq!(o.status.code(), Some(0), "{}", text(&o));
}
