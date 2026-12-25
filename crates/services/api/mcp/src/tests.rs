use crate::{model_store_dir, semantic_status_snapshot, set_semantic_status, validate_listen};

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
            // v2 databases are directories (launch S-02).
            let _ = std::fs::remove_dir_all(p);
            // T-72 (POC-4): the audit sidecar next to the DB vanishes with
            // it — the stem is pid-unique, so a `{stem}.` prefix match is
            // own-files only.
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

fn tmp_db(tag: &str) -> String {
    let p = std::env::temp_dir().join(format!("mnemo-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&p);
    TEMP_PATHS.with(|t| t.borrow_mut().paths.push(p.clone()));
    p.to_string_lossy().into_owned()
}
#[test]
fn model_install_reads_model_dir_with_or_without_a_model_id() {
    use crate::cli::model_install_args;
    use aikoql_semantic::provider::DEFAULT_MODEL_SET;
    // no id: the whole default set (embedder, reranker, entity tagger)
    assert_eq!(
        model_install_args(&["install", "--model-dir", "/m"]),
        Ok((DEFAULT_MODEL_SET.to_vec(), Some("/m")))
    );
    assert_eq!(
        model_install_args(&["install"]),
        Ok((DEFAULT_MODEL_SET.to_vec(), None))
    );
    // an id: just that model, which is how a user installs another one or only some
    assert_eq!(
        model_install_args(&["install", "org/model", "--model-dir", "/m"]),
        Ok((vec!["org/model"], Some("/m")))
    );
    assert!(model_install_args(&["install", "--model-dir"]).is_err());
    assert_eq!(DEFAULT_MODEL_SET.len(), 3);
    assert!(DEFAULT_MODEL_SET.contains(&aikoql_semantic::provider::DEFAULT_MODEL_ID));
}

#[test]
fn auto_install_adds_only_the_default_models_the_user_did_not_override_and_does_not_have() {
    use crate::extras_to_auto_install as want;
    use aikoql_semantic::provider::{
        DEFAULT_ENTITY_MODEL_ID as ENT, DEFAULT_RERANK_MODEL_ID as RR,
    };
    let none_installed = |_: &str| false;
    // defaults wanted (empty) and absent: both are fetched
    assert_eq!(want(true, "", "", &none_installed), vec![RR, ENT]);
    // auto-install off: nothing is fetched
    assert!(want(false, "", "", &none_installed).is_empty());
    // the user turned one off, or named another model: the default is not theirs to get
    assert_eq!(want(true, "none", "", &none_installed), vec![ENT]);
    assert_eq!(want(true, "", "org/mine", &none_installed), vec![RR]);
    assert!(want(true, "none", "none", &none_installed).is_empty());
    // already installed: left alone
    assert_eq!(want(true, "", "", &|id: &str| id == RR), vec![ENT]);
}

#[test]
fn model_store_dir_flag_wins() {
    let p = model_store_dir(Some("C:/tmp/models"));
    assert_eq!(p, std::path::PathBuf::from("C:/tmp/models"));
}

#[test]
fn model_store_dir_default_ends_in_aikoql_models() {
    let p = model_store_dir(None);
    let mut comps = p.components().rev();
    assert_eq!(
        comps.next().map(|c| c.as_os_str()),
        Some(std::ffi::OsStr::new("models"))
    );
    assert_eq!(
        comps.next().map(|c| c.as_os_str()),
        Some(std::ffi::OsStr::new(".aikoql"))
    );
}

#[test]
fn semantic_status_roundtrip() {
    set_semantic_status("unavailable", "no model installed");
    let s = semantic_status_snapshot();
    assert_eq!(s.state, "unavailable");
    assert_eq!(s.detail, "no model installed");
    set_semantic_status("ready", "live");
    assert_eq!(semantic_status_snapshot().state, "ready");
}

// R1 (review round 3): plaintext TCP is loopback-only — a non-loopback bind
// is rejected fail-closed (the bearer token must not travel unencrypted).

#[test]
fn listen_remote_without_tls_rejected() {
    for bad in ["0.0.0.0:9090", "192.168.1.5:9090"] {
        let err = validate_listen(bad).unwrap_err();
        assert!(
            err.contains("non-loopback"),
            "remote {bad} must be rejected, got: {err}"
        );
    }
}

#[test]
fn listen_loopback_allowed() {
    assert_eq!(validate_listen("127.0.0.1:9090").unwrap(), "127.0.0.1:9090");
    assert_eq!(validate_listen("[::1]:9090").unwrap(), "[::1]:9090");
}

#[test]
fn listen_empty_host_maps_to_loopback() {
    assert_eq!(validate_listen(":9090").unwrap(), "127.0.0.1:9090");
}

#[test]
fn listen_invalid_address_rejected() {
    assert!(validate_listen("not an address").is_err());
}
use crate::http::truncate;

#[test]
fn truncate_never_splits_multibyte_chars() {
    // 25 x 'a' + '—' (bytes 25..28) + 'zzzz' = 32 bytes. max 30 → end 27
    // lands inside the em dash and must back off to a char boundary.
    let s = "aaaaaaaaaaaaaaaaaaaaaaaaa—zzzz";
    let t = truncate(s, 30);
    assert!(t.ends_with("..."));
    assert_eq!(&t[t.len() - 4..], "a...");
}

#[test]
fn truncate_passthrough_short_strings() {
    assert_eq!(truncate("hi", 10), "hi");
}

#[test]
fn enrich_file_contains_adds_file_entities_and_relations() {
    use aikoql_ingestion::{EntityCandidate, Evidence, KnowledgeIr};
    let mut ir = KnowledgeIr {
        entities: vec![
            EntityCandidate {
                name: "graph_api".into(),
                type_hint: Some("Function".into()),
                mentions: vec![],
                confidence: 0.8,
                evidence: Evidence {
                    document_id: Some("src/main.rs".into()),
                    ..Default::default()
                },
            },
            EntityCandidate {
                name: "retry_loop".into(),
                type_hint: Some("Function".into()),
                mentions: vec![],
                confidence: 0.8,
                evidence: Evidence {
                    document_id: Some("src/main.rs".into()),
                    ..Default::default()
                },
            },
            // doc == name fallback path entity: no duplicate File entity,
            // no self-contains relation.
            EntityCandidate {
                name: "src/lib.rs".into(),
                type_hint: Some("file".into()),
                mentions: vec![],
                confidence: 0.8,
                evidence: Evidence {
                    document_id: Some("src/lib.rs".into()),
                    ..Default::default()
                },
            },
        ],
        ..Default::default()
    };
    crate::ingest::enrich_file_contains(&mut ir);
    let files: Vec<&str> = ir
        .entities
        .iter()
        .filter(|e| e.type_hint.as_deref() == Some("file"))
        .map(|e| e.name.as_str())
        .collect();
    assert_eq!(files, vec!["src/lib.rs", "src/main.rs"]);
    let contains: Vec<(&str, &str, &str)> = ir
        .relations
        .iter()
        .map(|r| (r.subject.as_str(), r.predicate.as_str(), r.object.as_str()))
        .collect();
    assert_eq!(contains.len(), 2);
    assert!(contains.contains(&("src/main.rs", "contains", "graph_api")));
    assert!(contains.contains(&("src/main.rs", "contains", "retry_loop")));
}

#[test]
fn semantic_scores_parses_caches_and_scores() {
    // Regression check for the EMB_CACHE self-deadlock: the cache-insert
    // branch used to re-lock the mutex it already held via a match
    // scrutinee temporary, wedging the first request (and every request
    // after it) forever. This test walks both branches: parse+insert,
    // then cache-hit.
    let db = tmp_db("sem");
    let _ = std::fs::remove_dir_all(&db);
    let engine = aikoql_storage_v2::AikoqlStorageEngineV2::open(std::path::Path::new(&db))
        .expect("open store");
    let k = crate::Kernel::open(
        std::sync::Arc::new(engine),
        std::sync::Arc::new(crate::SystemClock),
        0,
    )
    .expect("open kernel");

    let mut props = crate::PropertyMap::new();
    props.insert(
        "entity_embeddings".into(),
        crate::Value::Text(r#"{"a::b":[1.0,0.0]}"#.into()),
    );
    let r = k
        .remember(crate::RememberRequest {
            context: crate::KnowledgeContext::from(&crate::Subject::with_roles("test", &["admin"])),
            koid: None,
            expected_version: Some(0),
            idempotency_key: Some("sem-scores-test".into()),
            metadata: crate::Metadata {
                type_name: "aikoql:ingested-directory".into(),
                tenant: None,
                schema_version: 1,
                tags: vec![],
            },
            properties: props,
            semantic: None,
            relationships: vec![],
            security: None,
            extensions: crate::ExtensionMap::new(),
            origin: crate::Origin::Human,
            note: None,
            referential_policy: crate::ReferentialPolicy::Permissive,
        })
        .expect("remember");
    let args = serde_json::json!({"koid": r.koid.to_hex(), "subject": "test", "roles": ["admin"]});

    let scores = crate::tools::semantic_scores(&k, &args, &[1.0, 0.0]).expect("scores");
    assert!((scores["a::b"] - 1.0).abs() < 1e-6);
    let cached = crate::tools::semantic_scores(&k, &args, &[1.0, 0.0]).expect("cached hit");
    assert_eq!(cached.len(), 1);

    drop(k);
    let _ = std::fs::remove_dir_all(&db);
}

#[test]
fn snapshot_manifest_props_carry_source_revision() {
    use crate::ingest::snapshot_manifest_props;
    use crate::Value;
    let with_rev = aikoql_ingestion::KnowledgeIr {
        source_revision: Some("abc123def".into()),
        ..Default::default()
    };
    let props = snapshot_manifest_props(&with_rev, "E:/repo", "{}".into(), "{}".into());
    assert_eq!(
        props.get("source_revision"),
        Some(&Value::Text("abc123def".into())),
        "revision must be a first-class snapshot property"
    );
    assert_eq!(
        props.get("source_path"),
        Some(&Value::Text("E:/repo".into()))
    );
    assert_eq!(props.get("entity_count"), Some(&Value::Int(0)));

    let without_rev = aikoql_ingestion::KnowledgeIr::default();
    let props = snapshot_manifest_props(&without_rev, "E:/repo", "{}".into(), "{}".into());
    assert!(
        !props.contains_key("source_revision"),
        "non-git ingest must omit the revision column"
    );
}

/// PRG-007: execution_id makes execute_program exactly-once — replays with
/// the same id return the stored result without re-running, and the journal
/// (aikoql:execution records) holds exactly one record per id.
#[test]
fn execute_program_idempotency_execution_id_replays() {
    let db = tmp_db("prg7");
    let _ = std::fs::remove_dir_all(&db);
    let k = crate::Kernel::open(
        std::sync::Arc::new(
            aikoql_storage_v2::AikoqlStorageEngineV2::open(std::path::Path::new(&db))
                .expect("open store"),
        ),
        std::sync::Arc::new(crate::SystemClock),
        0,
    )
    .expect("open kernel");
    let subject = crate::Subject::with_roles("test", &["admin"]);

    // Seed: two facts the program can filter on.
    for name in ["Alice", "Bob"] {
        let mut req = crate::RememberRequest::create(
            subject.clone(),
            crate::Metadata {
                type_name: "Doc".into(),
                tenant: None,
                schema_version: 1,
                tags: vec![],
            },
        );
        req.properties
            .insert("name".into(), crate::Value::Text(name.into()));
        k.remember(req).expect("seed fact");
    }

    // Deploy a parameterized program.
    let prog = crate::tools::tool_deploy_program(
        &k,
        &serde_json::json!({
            "subject": "test", "roles": ["admin"],
            "name": "FindDoc",
            "body": "MATCH Doc WHERE name == \"{{who}}\" RETURN *",
            "language": "aikoql"
        }),
    )
    .expect("deploy");
    let prog_koid = prog["koid"].as_str().unwrap().to_string();

    // First execution with an execution_id.
    let exec1 = crate::tools::tool_execute_program(
        &k,
        &serde_json::json!({
            "subject": "test", "roles": ["admin"],
            "koid": &prog_koid, "params": {"who": "Alice"}, "execution_id": "exec-1"
        }),
    )
    .expect("exec1");
    assert_eq!(exec1["count"], 1);
    assert_eq!(exec1["results"][0]["properties"]["name"], "Alice");

    // Same execution_id, different params: replay — must return the stored
    // result of the first run, proving the program was not re-run.
    let replay = crate::tools::tool_execute_program(
        &k,
        &serde_json::json!({
            "subject": "test", "roles": ["admin"],
            "koid": &prog_koid, "params": {"who": "Bob"}, "execution_id": "exec-1"
        }),
    )
    .expect("replay");
    assert_eq!(replay, exec1);

    // A new execution_id runs again.
    let exec2 = crate::tools::tool_execute_program(
        &k,
        &serde_json::json!({
            "subject": "test", "roles": ["admin"],
            "koid": &prog_koid, "params": {"who": "Bob"}, "execution_id": "exec-2"
        }),
    )
    .expect("exec2");
    assert_eq!(exec2["count"], 1);
    assert_eq!(exec2["results"][0]["properties"]["name"], "Bob");

    // Journal: exactly one record per id, carrying the FIRST run's params —
    // the replay did not overwrite it (the write committed exactly once).
    let (rec1_koid, _, _) = k
        .resolve_idempotency(&format!("execute-program-{prog_koid}-exec-1"))
        .expect("resolve")
        .expect("exec-1 record");
    let (rec2_koid, _, _) = k
        .resolve_idempotency(&format!("execute-program-{prog_koid}-exec-2"))
        .expect("resolve")
        .expect("exec-2 record");
    assert_ne!(rec1_koid, rec2_koid);
    let rec1 = k
        .get(crate::KnowledgeContext::from(&subject), &rec1_koid)
        .expect("get exec-1 record");
    assert_eq!(rec1.metadata.type_name, "aikoql:execution");
    assert_eq!(
        rec1.properties.get("program"),
        Some(&crate::Value::Text(prog_koid.clone()))
    );
    assert!(matches!(
        rec1.properties.get("params"),
        Some(crate::Value::Text(s)) if s.contains("\"Alice\"")
    ));

    drop(k);
    let _ = std::fs::remove_dir_all(&db);
}

// ---------------------------------------------------------------------------
// P3-M1 (§53–55): auth surface — RED trio against today's behavior
// ---------------------------------------------------------------------------

/// auth002 RED: the session token must be a 256-bit CSPRNG hex string
/// (64 chars). Today it is `{:x}{:x}` time-nanos + pid — short, predictable,
/// and structurally derivable from the process start time.
#[test]
fn auth002_session_token_256bit_unpredictable() {
    let auth = crate::http::AuthResolver::new(vec![], Some("admin"), 86_400);
    let sessions = crate::Mutex::new(crate::HashMap::new());
    let body = serde_json::json!({"username": "admin", "password": "admin"}).to_string();
    let t1 = crate::http::handle_login(&body, &sessions, &auth, "127.0.0.1".parse().unwrap())
        .expect("login");
    let t2 = crate::http::handle_login(&body, &sessions, &auth, "127.0.0.1".parse().unwrap())
        .expect("login");
    assert_eq!(t1.len(), 64, "token must be 256-bit hex (32 bytes)");
    assert!(
        t1.chars().all(|c| c.is_ascii_hexdigit()),
        "token must be hex-encoded"
    );
    assert_ne!(t1, t2, "two logins must never share a token");
}

/// auth005 RED: every route outside the pinned allowlist (openapi.json,
/// abi-version, metrics-info — health/metrics/login live outside route_v1)
/// must refuse an unauthenticated caller. Today 11 arms serve anonymously.
#[test]
fn auth005_route_matrix_unauthenticated_401() {
    let db = tmp_db("auth5");
    let _ = std::fs::remove_dir_all(&db);
    let k = crate::Kernel::open(
        std::sync::Arc::new(
            aikoql_storage_v2::AikoqlStorageEngineV2::open(std::path::Path::new(&db))
                .expect("open store"),
        ),
        std::sync::Arc::new(crate::SystemClock),
        0,
    )
    .expect("open kernel");
    let sessions = crate::Mutex::new(crate::HashMap::new());
    let rl = crate::Mutex::new(crate::rate_limiter::RateLimiter::new(true, 100_000));

    // Allowlist stays open — any status except the auth failure counts.
    for (method, path) in [
        ("GET", "/api/v1/openapi.json"),
        ("GET", "/api/v1/abi-version"),
        ("GET", "/api/v1/metrics-info"),
    ] {
        let (status, _, _) =
            crate::api_rest::route_v1(method, path, "", &k, &db, &sessions, None, &rl, None);
        assert!(
            !status.starts_with("401"),
            "{method} {path} must stay on the allowlist, got {status}"
        );
    }

    // Everything else must 401 without a session.
    for (method, path) in [
        ("GET", "/api/v1/audit"),
        ("GET", "/api/v1/backups"),
        ("POST", "/api/v1/discover-ontology"),
        ("GET", "/api/v1/schema"),
        ("GET", "/api/v1/graph"),
        ("POST", "/api/v1/backup"),
        ("POST", "/api/v1/restore"),
        ("POST", "/api/v1/verify-backup"),
        ("POST", "/api/v1/remember"),
        ("GET", "/api/v1/get/deadbeef"),
        ("POST", "/api/v1/aikoql"),
        ("POST", "/api/v1/documents"),
        ("POST", "/api/v1/agent/memory-search"),
    ] {
        let (status, _, body) =
            crate::api_rest::route_v1(method, path, "", &k, &db, &sessions, None, &rl, None);
        assert!(
            status.starts_with("401"),
            "{method} {path} unauthenticated must 401, got {status}: {body}"
        );
    }

    drop(k);
    let _ = std::fs::remove_dir_all(&db);
}

/// auth008 (regression): the REST rate limiter keys per principal — an
/// exhausted token bucket never bleeds into other tokens or "anon".
#[test]
fn auth008_rate_limiter_keys_per_principal() {
    let mut rl = crate::rate_limiter::RateLimiter::new(true, 3);
    for _ in 0..3 {
        assert!(rl.check_at("tok-a", 1000).is_ok());
    }
    assert!(rl.check_at("tok-a", 1000).is_err(), "tok-a exhausted");
    assert!(
        rl.check_at("tok-b", 1000).is_ok(),
        "separate principal bucket"
    );
    assert!(
        rl.check_at("anon", 1000).is_ok(),
        "anonymous bucket untouched"
    );
}

/// Sign-in backoff: five wrong passwords are free, then each failure
/// doubles the wait (1 s, 2 s, ...), during which even the right password
/// is refused (429 on /api/login).
#[test]
fn logins_back_off_after_five_failures() {
    let auth = crate::http::AuthResolver::new(vec![], Some("pw"), 86400);
    for _ in 0..4 {
        assert!(auth.verify("admin", "wrong").is_none());
    }
    assert_eq!(auth.locked_for("admin"), None, "four failures are free");
    assert!(auth.verify("admin", "wrong").is_none());
    assert_eq!(
        auth.locked_for("admin"),
        Some(1),
        "the fifth starts the backoff"
    );
    assert!(
        auth.verify("admin", "pw").is_none(),
        "locked: even the right password"
    );
    let sessions = crate::Mutex::new(crate::HashMap::new());
    let ok = serde_json::json!({"username": "admin", "password": "pw"}).to_string();
    let err =
        crate::http::handle_login(&ok, &sessions, &auth, "127.0.0.1".parse().unwrap()).unwrap_err();
    assert!(err.0.starts_with("429"), "{err:?}");
    // a name that is not a login is never tracked (the map stays bounded)
    for _ in 0..10 {
        assert!(auth.verify("ghost", "x").is_none());
    }
    assert_eq!(auth.locked_for("ghost"), None);
}

#[test]
fn a_successful_sign_in_resets_the_backoff() {
    let auth = crate::http::AuthResolver::new(vec![], Some("pw"), 86400);
    for _ in 0..4 {
        assert!(auth.verify("admin", "wrong").is_none());
    }
    assert!(auth.verify("admin", "pw").is_some());
    for _ in 0..4 {
        assert!(auth.verify("admin", "wrong").is_none());
    }
    assert_eq!(auth.locked_for("admin"), None);
}

// AG-52: the login backoff survives a restart — the fail state is written
// to a sidecar next to the database and reloaded by the next serve.
#[test]
fn ag52_login_backoff_survives_restart() {
    let db = tmp_db("ag52-state");
    let state = std::path::PathBuf::from(format!("{db}.login-backoff.json"));
    let resolver =
        || crate::http::AuthResolver::with_state(vec![], Some("pw"), 86400, Some(state.clone()));
    let saved = || -> std::collections::HashMap<String, (u32, i64)> {
        serde_json::from_str(&std::fs::read_to_string(&state).unwrap()).unwrap()
    };
    let now = || {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as i64
    };
    // the saved lock is moved rather than waited for: a restart hashes the admin password
    // first, which on a slow runner outlasts a one-second lock
    let lock_until = |until: i64| {
        let mut fails = saved();
        fails.get_mut("admin").unwrap().1 = until;
        std::fs::write(&state, serde_json::to_string(&fails).unwrap()).unwrap();
    };
    let auth = resolver();
    for _ in 0..5 {
        assert!(auth.verify("admin", "wrong").is_none());
    }
    assert_eq!(auth.locked_for("admin"), Some(1));
    assert_eq!(saved()["admin"].0, 5, "the lock is written to the sidecar");
    drop(auth);

    // a fresh serve: the persisted state re-arms the backoff
    lock_until(now() + 60_000);
    let auth = resolver();
    assert!(
        matches!(auth.locked_for("admin"), Some(59..=60)),
        "backoff must survive a restart: {:?}",
        auth.locked_for("admin")
    );
    drop(auth);

    // a lock that ran out while the server was down has expired (wall clock, not process
    // lifetime), and the right password then clears the persisted state
    lock_until(now() - 1);
    let auth = resolver();
    assert_eq!(auth.locked_for("admin"), None);
    assert!(
        auth.verify("admin", "pw").is_some(),
        "right password clears it"
    );
    assert!(!saved().contains_key("admin"));
}

// AG-52: the per-IP layer — failures from one address lock the address
// (a username spray can't dodge the per-login backoff), and X-Forwarded-For
// is trusted only from the configured proxy.
#[test]
fn ag52_per_ip_backoff_behind_trusted_proxy() {
    let mut auth = crate::http::AuthResolver::new(vec![], Some("pw"), 86400);
    auth.set_trusted_proxy(Some("10.0.0.1".parse().unwrap()));
    let h = "X-Forwarded-For: 1.2.3.4, 5.6.7.8\r\n";
    let ip4 = |s: &str| s.parse::<std::net::IpAddr>().unwrap();
    assert_eq!(
        auth.client_ip(ip4("10.0.0.1"), h),
        ip4("5.6.7.8"),
        "the trusted proxy's last XFF hop is the client"
    );
    assert_eq!(
        auth.client_ip(ip4("9.9.9.9"), h),
        ip4("9.9.9.9"),
        "XFF from a non-proxy peer is ignored"
    );
    assert_eq!(
        auth.client_ip(ip4("10.0.0.1"), "X-Forwarded-For: garbage\r\n"),
        ip4("10.0.0.1"),
        "an unparseable XFF falls back to the peer"
    );

    let ip: std::net::IpAddr = "6.6.6.6".parse().unwrap();
    for _ in 0..crate::http::FREE_IP_FAILS {
        assert!(
            auth.verify("ghost", "x").is_none(),
            "unknown login, counted per IP"
        );
        auth.ip_failure(ip);
    }
    assert!(auth.ip_wait(ip).is_some(), "the address is locked");
    let sessions = crate::Mutex::new(crate::HashMap::new());
    let body = serde_json::json!({"username": "admin", "password": "pw"}).to_string();
    let err = crate::http::handle_login(&body, &sessions, &auth, ip).unwrap_err();
    assert!(
        err.0.starts_with("429"),
        "a locked IP is refused even with the right password: {err:?}"
    );
}

/// auth001 RED: login verifies CONFIGURED credentials (argon2id) — no
/// hardcoded admin/admin. The resolver here bootstraps admin from the
/// AIKOQL_ADMIN_PASSWORD path; the second half pins [auth].users hashes.
#[test]
fn auth001_login_configured_creds_ok_wrong_401() {
    let auth = crate::http::AuthResolver::new(vec![], Some("s3cret-pw"), 86400);
    let sessions = crate::Mutex::new(crate::HashMap::new());
    let ok = serde_json::json!({"username": "admin", "password": "s3cret-pw"}).to_string();
    assert!(
        crate::http::handle_login(&ok, &sessions, &auth, "127.0.0.1".parse().unwrap()).is_ok(),
        "bootstrap admin must log in"
    );
    let wrong = serde_json::json!({"username": "admin", "password": "admin"}).to_string();
    assert!(
        crate::http::handle_login(&wrong, &sessions, &auth, "127.0.0.1".parse().unwrap()).is_err(),
        "the old hardcoded admin/admin pair must be dead"
    );
    let nobody = serde_json::json!({"username": "user", "password": "user"}).to_string();
    assert!(
        crate::http::handle_login(&nobody, &sessions, &auth, "127.0.0.1".parse().unwrap()).is_err()
    );

    // [auth].users path: a configured hash verifies and maps to its roles.
    use argon2::password_hash::PasswordHasher;
    let salt =
        argon2::password_hash::SaltString::generate(&mut argon2::password_hash::rand_core::OsRng);
    let hash = argon2::Argon2::default()
        .hash_password(b"cfg-pw", &salt)
        .expect("hash")
        .to_string();
    let auth = crate::http::AuthResolver::new(
        vec![crate::config::AuthUser {
            username: "ops".into(),
            hash,
            roles: vec!["operator".into()],
        }],
        None,
        86400,
    );
    let ok = serde_json::json!({"username": "ops", "password": "cfg-pw"}).to_string();
    let tok = crate::http::handle_login(&ok, &sessions, &auth, "127.0.0.1".parse().unwrap())
        .expect("configured login");
    let subj = crate::http::validate_token(Some(&tok), &sessions).expect("valid session");
    assert_eq!(subj.name, "ops");
    assert_eq!(subj.roles, vec!["operator".to_string()]);
}

/// auth003 RED: sessions carry the configured TTL and validate_token
/// enforces it (TTL 0 = every session already expired).
#[test]
fn auth003_session_expiry_rejects_after_ttl() {
    let auth = crate::http::AuthResolver::new(vec![], Some("pw"), 0);
    let sessions = crate::Mutex::new(crate::HashMap::new());
    let body = serde_json::json!({"username": "admin", "password": "pw"}).to_string();
    let tok = crate::http::handle_login(&body, &sessions, &auth, "127.0.0.1".parse().unwrap())
        .expect("login");
    assert!(
        crate::http::validate_token(Some(&tok), &sessions).is_none(),
        "TTL 0 must expire immediately"
    );

    let auth = crate::http::AuthResolver::new(vec![], Some("pw"), 86_400);
    let tok = crate::http::handle_login(&body, &sessions, &auth, "127.0.0.1".parse().unwrap())
        .expect("login");
    assert!(crate::http::validate_token(Some(&tok), &sessions).is_some());
}

/// auth004 RED (unit): remote HTTP requires configured credentials, and the
/// metrics listener is loopback-only unless armed — the same fail-closed
/// reasoning as --listen. (Binary-level spawn pins live in auth_surface.rs.)
#[test]
fn auth004_remote_http_refused_without_auth() {
    assert!(crate::remote_http_requires_auth(true, false).is_err());
    assert!(crate::remote_http_requires_auth(true, true).is_ok());
    assert!(crate::remote_http_requires_auth(false, false).is_ok());
    assert!(crate::validate_http_listen("0.0.0.0:9091", false, false).is_err());
    assert!(crate::validate_http_listen("0.0.0.0:9091", false, true).is_err());
    // armed remote HTTP also needs TLS: logins must not cross in plaintext
    assert!(crate::validate_http_listen("0.0.0.0:9091", true, false).is_err());
    assert!(crate::validate_http_listen("0.0.0.0:9091", true, true).is_ok());
    assert!(crate::validate_http_listen("127.0.0.1:9091", false, false).is_ok());
    assert!(crate::validate_http_listen(":9091", false, false).is_ok());
    assert!(crate::validate_http_listen("nonsense", false, false).is_err());
}

/// auth006 RED: graph_api executes as the CALLER's subject — a
/// tenant-confined session sees nothing of another tenant's heads. A
/// hardcoded admin context (today's graph-browser) would see everything.
#[test]
fn auth006_graph_runs_as_session_subject_not_hardcoded_admin() {
    let db = tmp_db("auth6");
    let _ = std::fs::remove_dir_all(&db);
    let k = crate::Kernel::open(
        std::sync::Arc::new(
            aikoql_storage_v2::AikoqlStorageEngineV2::open(std::path::Path::new(&db))
                .expect("open store"),
        ),
        std::sync::Arc::new(crate::SystemClock),
        0,
    )
    .expect("open kernel");

    // Seed one head under tenant "acme".
    let seed = crate::Subject::with_roles("seed", &["admin"]);
    let mut req = crate::RememberRequest::create(
        seed,
        crate::Metadata {
            type_name: "Note".into(),
            tenant: Some("acme".into()),
            schema_version: 1,
            tags: vec![],
        },
    );
    req.properties
        .insert("body".into(), crate::Value::Text("x".into()));
    k.remember(req).expect("seed head");

    // Confined subject: either an empty graph or a confinement error —
    // never the acme head. (The pin: an internal admin ctx would see it.)
    let confined = crate::Subject::scoped("bob".into(), vec![], Some("other".into()));
    // confined away is also not-hardcoded-admin
    if let Ok(s) = crate::http::graph_api(&k, "/api/graph", &confined) {
        let v: serde_json::Value = serde_json::from_str(&s).expect("graph json");
        assert_eq!(
            v["nodes"].as_array().map(|a| a.len()).unwrap_or(0),
            0,
            "confined subject must see no heads"
        );
    }

    // An unscoped admin sees the head.
    let free = crate::Subject::scoped("alice".into(), vec!["admin".into()], None);
    let s = crate::http::graph_api(&k, "/api/graph", &free).expect("admin graph");
    let v: serde_json::Value = serde_json::from_str(&s).expect("graph json");
    assert!(
        v["nodes"].as_array().map(|a| a.len()).unwrap_or(0) >= 1,
        "unscoped admin must see the seeded head"
    );

    drop(k);
    let _ = std::fs::remove_dir_all(&db);
}

// ---------------------------------------------------------------------------
// P3-M2 (met004–006) — StorageAdmin surface REDs. met004 is behavioral:
// the catalog and the role gate fail on today's code. met005/006 target the
// planned API surface (StorageAdminApi in aikoql-storage-v2, call_tool's
// admin param) — compile-level REDs, acceptable for new surface (rule 1).
// ---------------------------------------------------------------------------

/// met004 RED: the operator-gated storage admin surface — the catalog must
/// list storage_stats/storage_compact/storage_checkpoint, and the capability
/// gate admits only operator/admin. developer and auditor are denied on
/// TCP; the stdio role-less passthrough (P1-10) still holds.
#[test]
fn met004_storage_admin_tools_exist_and_are_operator_gated() {
    let names: Vec<String> = crate::tool_registry::tools_list()["tools"]
        .as_array()
        .expect("tools array")
        .iter()
        .map(|t| t["name"].as_str().unwrap().to_string())
        .collect();
    for tool in ["storage_stats", "storage_compact", "storage_checkpoint"] {
        assert!(names.contains(&tool.to_string()), "missing tool: {tool}");
    }

    use crate::authz::check_capability;
    use crate::session::TrustMode;
    let roles = |r: &[&str]| -> Vec<String> { r.iter().map(|s| s.to_string()).collect() };
    for tool in ["storage_stats", "storage_compact", "storage_checkpoint"] {
        assert!(check_capability(TrustMode::Tcp, &roles(&["operator"]), tool).is_ok());
        assert!(check_capability(TrustMode::Tcp, &roles(&["admin"]), tool).is_ok());
        assert!(
            check_capability(TrustMode::Tcp, &roles(&["developer"]), tool).is_err(),
            "developer must not run {tool}"
        );
        assert!(
            check_capability(TrustMode::Tcp, &roles(&["auditor"]), tool).is_err(),
            "auditor must not run {tool}"
        );
    }
    // Stdio role-less passthrough (review P1-10) extends to the new tools.
    assert!(check_capability(TrustMode::Stdio, &[], "storage_stats").is_ok());
}

/// met005 RED: the /metrics payload gains aikoql_storage_* series when a
/// StorageAdminApi cap is present and stays bare without one. (Compile RED:
/// StorageAdminApi and the prometheus_metrics admin param do not exist yet.)
#[test]
fn met005_metrics_carry_storage_series_only_with_cap() {
    use aikoql_kernel::storage::store::StorageEngine;
    use aikoql_storage_v2::engine::StorageAdminApi; // RED: new surface
    use aikoql_storage_v2::AikoqlStorageEngineV2;
    use std::sync::Arc;

    let dir = std::env::temp_dir().join(format!("mnemo-met005-{}", std::process::id()));
    TEMP_PATHS.with(|t| t.borrow_mut().paths.push(dir.clone()));
    let _ = std::fs::remove_dir_all(&dir);
    let e = Arc::new(AikoqlStorageEngineV2::open(dir.to_str().unwrap()).unwrap());
    let engine: Arc<dyn StorageEngine> = e.clone();
    let cap: Arc<dyn StorageAdminApi> = e.clone(); // RED: trait missing
    let k = crate::Kernel::open(engine, Arc::new(crate::SystemClock), 0).expect("open kernel");

    let bare = crate::http::prometheus_metrics(&k, None);
    assert!(
        !bare.contains("aikoql_storage_"),
        "no cap, no storage series:\n{bare}"
    );

    let with = crate::http::prometheus_metrics(&k, Some(cap.as_ref()));
    for series in [
        "aikoql_storage_wal_bytes",
        "aikoql_storage_segment_bytes",
        "aikoql_storage_compaction_backlog_bytes",
    ] {
        assert!(with.contains(series), "missing series {series} in:\n{with}");
    }

    drop(k);
    let _ = std::fs::remove_dir_all(&dir);
}

/// met006 RED: storage_compact through the MCP dispatcher returns
/// CompactStats-shaped JSON and the oracle (engine.scan) re-verifies the
/// database byte-equal afterwards; a call without the admin cap is refused,
/// never silently ignored. (Compile RED: call_tool's admin param + the
/// StorageAdminApi impl do not exist yet.)
#[test]
fn met006_storage_compact_via_mcp_returns_stats_and_preserves_data() {
    use aikoql_kernel::storage::store::{StorageEngine, WriteBatch};
    use aikoql_storage_v2::db::Config;
    use aikoql_storage_v2::engine::StorageAdminApi; // RED: new surface
    use aikoql_storage_v2::AikoqlStorageEngineV2;
    use std::sync::Arc;

    let dir = std::env::temp_dir().join(format!("mnemo-met006-{}", std::process::id()));
    TEMP_PATHS.with(|t| t.borrow_mut().paths.push(dir.clone()));
    let _ = std::fs::remove_dir_all(&dir);
    let mut c = Config::new(dir.clone());
    c.memtable_bytes = 512; // force flushes so compact has segments to merge
    c.l0_compact_trigger = 0;
    c.checkpoint_bytes = 0;
    let e = Arc::new(AikoqlStorageEngineV2::open_with_config(c).unwrap());
    let kernel_engine: Arc<dyn StorageEngine> = e.clone();
    let scan_engine: Arc<dyn StorageEngine> = e.clone();
    let cap: Arc<dyn StorageAdminApi> = e.clone(); // RED: trait missing

    for i in 0..5 {
        let mut b = WriteBatch::new();
        b.put(format!("k{i}").into_bytes(), vec![0x2e; 300]);
        kernel_engine.write_batch(&b).unwrap();
    }
    let k = crate::Kernel::open(kernel_engine.clone(), Arc::new(crate::SystemClock), 0)
        .expect("open kernel");
    let mut session = crate::session::McpSession::default();

    // Oracle baseline AFTER kernel open — the kernel writes its own
    // meta/type_index record (and since P5-M7 the catalog rows) on open,
    // and only compact-induced changes may differ after. Pin content, not
    // the internal key count.
    let before: Vec<(Vec<u8>, Vec<u8>)> = scan_engine.scan(b"").unwrap();
    for i in 0..5 {
        assert!(
            before
                .iter()
                .any(|(key, _)| key == format!("k{i}").as_bytes()),
            "oracle must see user key k{i}"
        );
    }
    assert!(
        before.iter().any(|(key, _)| key == b"meta/type_index"),
        "oracle must see the type_index backfill marker"
    );
    let path = dir.to_str().unwrap().to_string();

    let txns: crate::tools::TxnRegistry = crate::Mutex::new(crate::HashMap::new());
    let denied = crate::tool_registry::call_tool(
        &k,
        "storage_compact",
        &crate::json!({}),
        &path,
        &mut session,
        None,
        &txns,
    )
    .expect("call_tool answers (stdio passthrough)");
    assert_eq!(
        denied["isError"], true,
        "no-cap call must be refused loudly"
    );
    let denied_text = denied["content"][0]["text"].as_str().unwrap_or("");
    assert!(
        denied_text.contains("storage admin unavailable"),
        "got: {denied_text}"
    );

    let out = crate::tool_registry::call_tool(
        &k,
        "storage_compact",
        &crate::json!({}),
        &path,
        &mut session,
        Some(cap.as_ref()),
        &txns,
    )
    .expect("storage_compact with cap");
    assert_eq!(out["isError"], false, "compact must succeed: {out}");
    let text = out["content"][0]["text"].as_str().unwrap_or("");
    let payload: serde_json::Value = serde_json::from_str(text).expect("compact payload is JSON");
    assert!(
        payload["segments_in"].as_u64().unwrap_or(0) >= 2,
        "CompactStats-shaped result, merged the flushed pile: {payload}"
    );

    // The oracle re-verifies the db after the admin-triggered merge.
    let after: Vec<(Vec<u8>, Vec<u8>)> = scan_engine.scan(b"").unwrap();
    assert_eq!(before, after, "compact must preserve the key-value content");

    drop((k, e, kernel_engine, scan_engine, cap));
    let _ = std::fs::remove_dir_all(&dir);
}

/// P3-M5 follow-up: register_schema over the tool surface drives the full
/// constraint pipeline — advisory violations land in constraint_diagnostics
/// with mode/severity/koid, enforced uniqueness still blocks.
#[test]
fn register_schema_tool_drives_constraint_diagnostics() {
    use crate::tools::constraints::{tool_constraint_diagnostics, tool_register_schema};
    let db = tmp_db("cst");
    let _ = std::fs::remove_dir_all(&db);
    let engine = aikoql_storage_v2::AikoqlStorageEngineV2::open(std::path::Path::new(&db))
        .expect("open store");
    let k = crate::Kernel::open(
        std::sync::Arc::new(engine),
        std::sync::Arc::new(crate::SystemClock),
        0,
    )
    .expect("open kernel");

    let args = serde_json::json!({
        "type_name": "Person",
        "checks": [{"name": "ck_age", "expr": "age >= 18", "mode": "Advisory", "severity": "Warning"}],
        "uniques": [{"properties": ["email"], "scope": "Type", "mode": "Enforced", "severity": "Error"}],
    });
    let reg = tool_register_schema(&k, &args).expect("register");
    assert_eq!(reg["registered"], serde_json::json!(true));

    let person = |email: &str, age: i64, idem: &str| {
        let mut props = crate::PropertyMap::new();
        props.insert("age".into(), crate::Value::Int(age));
        props.insert("email".into(), crate::Value::Text(email.into()));
        crate::RememberRequest {
            context: crate::KnowledgeContext::from(&crate::Subject::with_roles("test", &["admin"])),
            koid: None,
            expected_version: Some(0),
            idempotency_key: Some(idem.into()),
            metadata: crate::Metadata {
                type_name: "Person".into(),
                tenant: None,
                schema_version: 1,
                tags: vec![],
            },
            properties: props,
            semantic: None,
            relationships: vec![],
            security: None,
            extensions: crate::ExtensionMap::new(),
            origin: crate::Origin::Human,
            note: None,
            referential_policy: crate::ReferentialPolicy::Permissive,
        }
    };

    // age 15 violates ck_age but the mode is Advisory → write succeeds.
    let r = k
        .remember(person("ann@x.com", 15, "cst-1"))
        .expect("advisory write succeeds");
    let koid = r.koid;

    // Same email under the Enforced unique → blocked.
    assert!(
        k.remember(person("ann@x.com", 30, "cst-2")).is_err(),
        "enforced unique must block the duplicate"
    );

    // Diagnostics show the advisory event with mode + severity + koid.
    let diag = tool_constraint_diagnostics(&k, &serde_json::json!({})).expect("diag");
    let events = diag["events"].as_array().expect("events array");
    let age_evt = events
        .iter()
        .find(|e| e["constraint"] == serde_json::json!("ck_age"))
        .expect("ck_age event recorded");
    assert_eq!(age_evt["mode"], serde_json::json!("Advisory"));
    assert_eq!(age_evt["severity"], serde_json::json!("Warning"));
    assert_eq!(age_evt["koid"], serde_json::json!(koid.to_hex()));

    drop(k);
    let _ = std::fs::remove_dir_all(&db);
}

/// Dogfood (EI ingest, 2026-09-29): the adapter's external-id lookup ran a
/// full MATCH scan of ExternalIDIndex per object — ~600 ms at 150K objects,
/// O(n) and growing. The idempotency key is already an O(1) engine lookup
/// (get_idem); this tool exposes it read-only, and a miss classifies to
/// NOT_FOUND (what the adapter maps to ErrNotFound).
#[test]
fn get_by_idem_tool_resolves_idempotency() {
    let db = tmp_db("gbi");
    let _ = std::fs::remove_dir_all(&db);
    let engine = aikoql_storage_v2::AikoqlStorageEngineV2::open(std::path::Path::new(&db))
        .expect("open store");
    let k = crate::Kernel::open(
        std::sync::Arc::new(engine),
        std::sync::Arc::new(crate::SystemClock),
        0,
    )
    .expect("open kernel");

    let mut props = crate::PropertyMap::new();
    props.insert(
        "external_id".into(),
        crate::Value::Text("github.com:repo:acme/widgets".into()),
    );
    let r = k
        .remember(crate::RememberRequest {
            context: crate::KnowledgeContext::from(&crate::Subject::with_roles("test", &["admin"])),
            koid: None,
            expected_version: Some(0),
            idempotency_key: Some("github.com:repo:acme/widgets".into()),
            metadata: crate::Metadata {
                type_name: "Repository".into(),
                tenant: None,
                schema_version: 1,
                tags: vec![],
            },
            properties: props,
            semantic: None,
            relationships: vec![],
            security: None,
            extensions: crate::ExtensionMap::new(),
            origin: crate::Origin::Human,
            note: None,
            referential_policy: crate::ReferentialPolicy::Permissive,
        })
        .expect("remember");

    let out = crate::tools::knowledge::tool_get_by_idem(
        &k,
        &crate::json!({"key": "github.com:repo:acme/widgets", "subject": "test"}),
    )
    .expect("lookup");
    assert_eq!(out["koid"], crate::json!(r.koid.to_hex()));
    assert_eq!(out["type_name"], crate::json!("Repository"));
    assert_eq!(
        out["properties"]["external_id"],
        crate::json!("github.com:repo:acme/widgets")
    );

    let miss = crate::tools::knowledge::tool_get_by_idem(&k, &crate::json!({"key": "nope"}))
        .expect_err("missing key must be an error");
    assert!(
        miss.to_lowercase().contains("not found"),
        "classifiable message, got: {miss}"
    );
    let wrapped = crate::error_codes::wrap_result(Err::<crate::J, _>(miss));
    assert_eq!(wrapped["error"]["code"], crate::json!("NOT_FOUND"));

    drop(k);
    let _ = std::fs::remove_dir_all(&db);
}

// AG-05: the error-ergonomics hygiene leg — NO tool may surface a bare
// string error. Every tool failure must carry code + hint + next so agents
// can parse the failure and act on it. Drives every tool in the list with
// empty args: successes pass untouched, any isError result must parse as
// the structured envelope with all three fields.
#[test]
fn ag05_no_tool_returns_a_bare_string_error() {
    let db = tmp_db("ag05");
    let k = crate::Kernel::open(
        std::sync::Arc::new(
            aikoql_storage_v2::AikoqlStorageEngineV2::open(std::path::Path::new(&db))
                .expect("open store"),
        ),
        std::sync::Arc::new(crate::SystemClock),
        0,
    )
    .expect("open kernel");
    let mut session = crate::session::McpSession::default();
    let txns: crate::tools::txn::TxnRegistry = Default::default();
    let names: Vec<String> = crate::tool_registry::tools_list()["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap().to_string())
        .collect();
    for name in names {
        let r = crate::tool_registry::call_tool(
            &k,
            &name,
            &crate::json!({}),
            &db,
            &mut session,
            None,
            &txns,
        );
        let frame = match r {
            Ok(f) => f,
            Err((code, msg)) => panic!("{name}: pre-dispatch error {code}: {msg}"),
        };
        if frame["isError"] != true {
            continue;
        }
        let text = frame["content"][0]["text"].as_str().unwrap_or_default();
        let env: crate::J = serde_json::from_str(text)
            .unwrap_or_else(|_| panic!("{name}: isError result is not JSON: {text}"));
        assert_eq!(env["ok"], false, "{name}: error envelope ok:false: {env}");
        for field in ["code", "hint", "next"] {
            assert!(
                env["error"][field].is_string(),
                "{name}: error.{field} missing (bare string error): {env}"
            );
        }
    }
    drop(k);
    let _ = std::fs::remove_dir_all(&db);
}

// AG-41: claim_task/release_task ride the kernel claim ops — the claim
// lands once, the loser gets the structured CLAIM_CONFLICT envelope, and
// release frees the task for the next agent.
#[test]
fn ag41_claim_tool_claims_once_and_releases() {
    let db = tmp_db("ag41");
    let _ = std::fs::remove_dir_all(&db);
    let k = crate::Kernel::open(
        std::sync::Arc::new(
            aikoql_storage_v2::AikoqlStorageEngineV2::open(std::path::Path::new(&db))
                .expect("open store"),
        ),
        std::sync::Arc::new(crate::SystemClock),
        0,
    )
    .expect("open kernel");
    let mut session = crate::session::McpSession::default();
    let txns: crate::tools::txn::TxnRegistry = Default::default();
    let task = {
        let mut rr = crate::RememberRequest::create(
            crate::Subject::new("mcp-agent"),
            crate::Metadata {
                type_name: "aikoql:task".into(),
                tenant: None,
                schema_version: 1,
                tags: vec![],
            },
        );
        rr.properties
            .insert("task".into(), aikoql_kernel::Value::Text("claim-me".into()));
        rr.security = Some(aikoql_kernel::SecurityDescriptor {
            owner: "mcp-agent".into(),
            acl: vec![aikoql_kernel::AclEntry {
                principal: "other-agent".into(),
                action: aikoql_kernel::Action::Write,
                effect: aikoql_kernel::Effect::Allow,
            }],
            classification: None,
        });
        k.remember(rr).unwrap().koid
    };
    let hex = task.to_hex();
    let call = |args: &crate::J, session: &mut crate::session::McpSession| {
        crate::tool_registry::call_tool(&k, "claim_task", args, &db, session, None, &txns)
    };
    let ok = call(
        &crate::json!({"task": hex, "lease_seconds": 60}),
        &mut session,
    )
    .unwrap();
    assert_eq!(ok["isError"], false);
    let data: crate::J = serde_json::from_str(ok["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(data["task"], hex);
    assert_eq!(data["holder"], "mcp-agent");
    assert!(data["claim_until"].is_u64());
    assert_eq!(data["renewed"], false);
    // A second claim by ANOTHER agent loses: the shared envelope carries
    // CLAIM_CONFLICT. (A same-holder reclaim would renew instead.)
    let conflict = call(
        &crate::json!({"task": hex, "subject": "other-agent"}),
        &mut session,
    )
    .unwrap();
    assert_eq!(conflict["isError"], true);
    let env: crate::J =
        serde_json::from_str(conflict["content"][0]["text"].as_str().unwrap()).unwrap();
    assert!(
        env["error"]["message"]
            .as_str()
            .unwrap()
            .contains("CLAIM_CONFLICT"),
        "the losing claim must say CLAIM_CONFLICT: {env}"
    );
    // Release frees the task for the next claim.
    let rel = crate::tool_registry::call_tool(
        &k,
        "release_task",
        &crate::json!({"task": hex}),
        &db,
        &mut session,
        None,
        &txns,
    )
    .unwrap();
    assert_eq!(rel["isError"], false);
    let again = call(&crate::json!({"task": hex}), &mut session).unwrap();
    assert_eq!(again["isError"], false);
    drop(k);
    let _ = std::fs::remove_dir_all(&db);
}

// POC-4 S-3/S-6: the provenance + timeline panels render events[] — the
// wire must carry the event's audit_hash and the version's asserted
// event-time (valid_from) for that to be possible at all.
#[test]
fn s03_trace_events_carry_audit_hash_and_versions_carry_valid_from() {
    let db = tmp_db("s03");
    let _ = std::fs::remove_dir_all(&db);
    let k = crate::Kernel::open(
        std::sync::Arc::new(
            aikoql_storage_v2::AikoqlStorageEngineV2::open(std::path::Path::new(&db))
                .expect("open store"),
        ),
        std::sync::Arc::new(crate::SystemClock),
        0,
    )
    .expect("open kernel");
    let t0 = 1_700_000_000_000u64;
    let r = crate::tools::tool_remember(
        &k,
        &serde_json::json!({
            "subject": "admin", "roles": ["admin"], "type_name": "device",
            "properties": {"device_id": "s03"}, "valid_from": t0,
        }),
    )
    .expect("remember");
    let koid = r["koid"].as_str().expect("koid").to_string();
    let tr = crate::tools::tool_trace(
        &k,
        &serde_json::json!({"subject": "admin", "roles": ["admin"], "koid": koid}),
    )
    .expect("trace");

    let ev = &tr["events"][0];
    let ah = ev["audit_hash"]
        .as_str()
        .expect("events must carry audit_hash");
    assert_eq!(ah.len(), 64, "audit_hash must be 64 hex chars, got: {ah}");
    assert!(ah.chars().all(|c| c.is_ascii_hexdigit()), "hex only: {ah}");
    assert_eq!(ev["kind"], "Created");
    assert_eq!(ev["actor"], "admin");
    assert_eq!(
        tr["versions"][0]["valid_from"], t0,
        "versions must carry the asserted event-time: {tr}"
    );

    drop(k);
    let _ = std::fs::remove_dir_all(&db);
    let _ = std::fs::remove_file(format!("{db}.audit.log"));
}

// POC-4 S-8: the OntologyRegistry was loaded only at startup, so the
// studio's Auto-Discover saved an Ontology KO that queries could not see
// until a server restart — a fresh KB was a dead end in the query editor.
#[test]
fn s08_discover_ontology_hot_reloads_the_compile_registry() {
    let _serial = crate::http::ontology_serial();
    let db = tmp_db("s08");
    let _ = std::fs::remove_dir_all(&db);
    let k = crate::Kernel::open(
        std::sync::Arc::new(
            aikoql_storage_v2::AikoqlStorageEngineV2::open(std::path::Path::new(&db))
                .expect("open store"),
        ),
        std::sync::Arc::new(crate::SystemClock),
        0,
    )
    .expect("open kernel");
    crate::tools::tool_remember(
        &k,
        &serde_json::json!({
            "subject": "admin", "roles": ["admin"], "type_name": "p4d_fact",
            "properties": {"case_id": "s08"},
        }),
    )
    .expect("remember");

    let subject = crate::Subject::scoped("admin".into(), vec!["admin".into()], None);
    let empty = crate::OntologyRegistry::empty();
    // Precondition: before discovery no installed registry resolves the
    // type. (S-7 superseded the old "query must fail first" pin — the
    // compile-path fallback makes an unregistered query succeed regardless,
    // so this test now pins the slot republish itself.)
    assert!(
        crate::http::current_ontology()
            .as_deref()
            .map(|ont| ont.resolve_class("p4d_fact").is_none())
            .unwrap_or(true),
        "precondition: no registry must resolve p4d_fact before discovery"
    );

    // Auto-Discover (the studio button's route) must republish the registry.
    crate::tools::tool_discover_ontology(&k, &serde_json::json!({})).expect("discover");

    // No restart: the hot-reloaded registry in the slot resolves the type.
    let hot = crate::http::current_ontology().expect("slot populated");
    assert!(
        hot.resolve_class("p4d_fact").is_some(),
        "discover must republish the registry so p4d_fact resolves"
    );
    let after = crate::http::aikoql_endpoint(
        &k,
        "MATCH p4d_fact RETURN *",
        &subject,
        None,
        &empty,
        crate::semantic_query::Mode::Semantic,
    );
    assert!(
        after.is_ok(),
        "the query must succeed after discovery without a restart: {after:?}"
    );

    drop(k);
    let _ = std::fs::remove_dir_all(&db);
    let _ = std::fs::remove_file(format!("{db}.audit.log"));
}

// ---------------------------------------------------------------------------
// Studio hardening M2: discovery is tenant-confined, previewable, and
// refreshes on re-run. Before: the tools scanned every tenant as an unscoped
// admin whatever the caller's tenant, always persisted, and the fixed
// idempotency key made a second run replay the first result.
// ---------------------------------------------------------------------------

pub(crate) fn m2_kernel(tag: &str) -> crate::Kernel {
    let db = tmp_db(tag);
    let _ = std::fs::remove_dir_all(&db);
    crate::Kernel::open(
        std::sync::Arc::new(
            aikoql_storage_v2::AikoqlStorageEngineV2::open(std::path::Path::new(&db))
                .expect("open store"),
        ),
        std::sync::Arc::new(crate::SystemClock),
        0,
    )
    .expect("open kernel")
}

fn m2_put(k: &crate::Kernel, ty: &str, tenant: Option<&str>) {
    let mut a = serde_json::json!({
        "subject": "admin", "roles": ["admin"], "type_name": ty,
        "properties": {"case_id": ty}, "visibility": "shared",
    });
    if let Some(t) = tenant {
        a["tenant"] = serde_json::json!(t);
    }
    crate::tools::tool_remember(k, &a).expect("remember");
}

fn m2_types(r: &serde_json::Value) -> Vec<String> {
    r["types_discovered"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|x| x.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default()
}

fn m2_discover(k: &crate::Kernel, extra: serde_json::Value) -> serde_json::Value {
    let mut a = serde_json::json!({"subject": "admin", "roles": ["admin"]});
    for (key, v) in extra.as_object().expect("object") {
        a[key] = v.clone();
    }
    crate::tools::tool_discover_ontology(k, &a).expect("discover")
}

#[test]
fn m2_discovery_is_confined_to_the_callers_tenant() {
    let k = m2_kernel("m2a");
    m2_put(&k, "alpha_doc", Some("tenant-a"));
    m2_put(&k, "beta_doc", Some("tenant-b"));
    m2_put(&k, "shared_doc", None);
    let a = m2_discover(
        &k,
        serde_json::json!({"tenant": "tenant-a", "preview": true}),
    );
    let got = m2_types(&a);
    assert!(
        got.contains(&"alpha_doc".to_string()),
        "own tenant: {got:?}"
    );
    assert!(
        !got.contains(&"beta_doc".to_string()),
        "another tenant's type leaked into tenant-a's discovery: {got:?}"
    );
    assert!(
        !got.contains(&"shared_doc".to_string()),
        "a tenant-scoped read of untenanted rows must fail closed: {got:?}"
    );
}

#[test]
fn m2_unscoped_admin_discovery_still_sees_every_tenant() {
    // The Studio console is a platform-level view; confinement is opt-in by
    // tenant scope, not a behavior change for the unscoped admin.
    let k = m2_kernel("m2b");
    m2_put(&k, "alpha_doc", Some("tenant-a"));
    m2_put(&k, "shared_doc", None);
    let got = m2_types(&m2_discover(&k, serde_json::json!({"preview": true})));
    assert!(got.contains(&"alpha_doc".to_string()) && got.contains(&"shared_doc".to_string()));
}

#[test]
fn m2_a_non_admin_without_a_tenant_discovers_only_untenanted_types() {
    // an editor may discover, but naming no tenant is the global scope, not every tenant's
    let k = m2_kernel("m2nonadmin");
    m2_put(&k, "alpha_doc", Some("tenant-a"));
    m2_put(&k, "shared_doc", None);
    let editor = serde_json::json!({"subject": "bob", "roles": ["editor"], "preview": true});
    let got = m2_types(&crate::tools::tool_discover_ontology(&k, &editor).expect("discover"));
    assert_eq!(got, vec!["shared_doc".to_string()], "ontology: {got:?}");
    let schema = crate::tools::tool_discover_schema(&k, &editor).expect("schema");
    assert_eq!(
        schema["types"],
        serde_json::json!(["shared_doc"]),
        "schema: {schema}"
    );
    // no roles over REST (which confines paths) is no one, not the operator
    let rest = serde_json::json!({"roles": [], "confine_paths": true, "preview": true});
    let got = m2_types(&crate::tools::tool_discover_ontology(&k, &rest).expect("discover"));
    assert_eq!(
        got,
        vec!["shared_doc".to_string()],
        "roleless REST: {got:?}"
    );
    // the local operator (no roles, over stdio) keeps the platform view
    let operator = serde_json::json!({"preview": true});
    let got = m2_types(&crate::tools::tool_discover_ontology(&k, &operator).expect("discover"));
    assert!(got.contains(&"alpha_doc".to_string()), "{got:?}");
}

#[test]
fn the_metrics_type_breakdown_is_only_for_the_platform_view() {
    // it counts every tenant's types: an admin of no one tenant, or the local operator, sees it
    let k = m2_kernel("metrics-by-type");
    m2_put(&k, "zq_hidden_doc", Some("tenant-a"));
    let txns: crate::tools::txn::TxnRegistry = Default::default();
    let shown = |args: serde_json::Value| {
        let mut session = crate::session::McpSession::default();
        let out =
            crate::tool_registry::call_tool(&k, "metrics", &args, "", &mut session, None, &txns)
                .unwrap_or_else(|e| panic!("{args}: {e:?}"));
        serde_json::to_string(&out)
            .unwrap()
            .contains("zq_hidden_doc")
    };
    let network =
        |roles: serde_json::Value| serde_json::json!({"roles": roles, "confine_paths": true});
    assert!(shown(serde_json::json!({})), "the local operator");
    assert!(shown(network(serde_json::json!(["admin"]))), "an admin");
    assert!(!shown(network(serde_json::json!(["viewer"]))), "a viewer");
    assert!(
        !shown(network(serde_json::json!([]))),
        "a network caller with no roles"
    );
    let mut scoped = network(serde_json::json!(["admin"]));
    scoped["tenant"] = serde_json::json!("tenant-b");
    assert!(!shown(scoped), "an admin confined to another tenant");
}

#[test]
fn m2_preview_returns_a_proposal_and_persists_nothing() {
    let k = m2_kernel("m2c");
    m2_put(&k, "shared_doc", None);
    let r = m2_discover(&k, serde_json::json!({"preview": true}));
    assert_eq!(r["saved"], serde_json::json!(false), "{r}");
    assert!(m2_types(&r).contains(&"shared_doc".to_string()), "{r}");
    let subj = crate::Subject::with_roles("admin", &["admin"]);
    let stored = k.scan_by_type(&subj, crate::ONTOLOGY_TYPE).expect("scan");
    assert!(
        stored.is_empty(),
        "preview wrote an Ontology KO: {}",
        stored.len()
    );
}

#[test]
fn m2_rediscovery_picks_up_new_data_and_is_idempotent_when_unchanged() {
    let _serial = crate::http::ontology_serial();
    let k = m2_kernel("m2d");
    m2_put(&k, "first_doc", None);
    let one = m2_discover(&k, serde_json::json!({}));
    m2_put(&k, "second_doc", None);
    let two = m2_discover(&k, serde_json::json!({}));
    assert!(
        m2_types(&two).contains(&"second_doc".to_string()),
        "re-discovery replayed the first result: {two}"
    );
    assert_eq!(
        one["koid"], two["koid"],
        "re-discovery must update the same KO"
    );
    assert!(
        two["version"].as_u64() > one["version"].as_u64(),
        "{one} -> {two}"
    );
    let three = m2_discover(&k, serde_json::json!({}));
    assert_eq!(
        three["version"], two["version"],
        "unchanged data must not write a new version"
    );
}

#[test]
fn m2_a_tenant_ontology_never_becomes_the_global_compile_registry() {
    let _serial = crate::http::ontology_serial();
    let k = m2_kernel("m2e");
    m2_put(&k, "alpha_doc", Some("tenant-a"));
    let saved = m2_discover(&k, serde_json::json!({"tenant": "tenant-a"}));
    assert_eq!(saved["saved"], serde_json::json!(true), "{saved}");
    let reg = crate::http::load_ontology_registry(&k);
    assert!(
        reg.resolve_class("alpha_doc").is_none(),
        "tenant-a's discovered ontology was installed as the process-wide registry"
    );
}

#[test]
fn m2_discover_schema_is_confined_to_the_callers_tenant() {
    let k = m2_kernel("m2f");
    m2_put(&k, "alpha_doc", Some("tenant-a"));
    m2_put(&k, "beta_doc", Some("tenant-b"));
    let r = crate::tools::tool_discover_schema(
        &k,
        &serde_json::json!({"subject": "admin", "roles": ["admin"], "tenant": "tenant-a"}),
    )
    .expect("schema");
    let types = r["types"].as_array().expect("types");
    let names: Vec<&str> = types.iter().filter_map(|t| t.as_str()).collect();
    assert!(names.contains(&"alpha_doc"), "{names:?}");
    assert!(
        !names.contains(&"beta_doc"),
        "tenant-a saw tenant-b's type name: {names:?}"
    );
}

// ---------------------------------------------------------------------------
// Studio hardening M5: a tenant's queries compile against that tenant's own
// ontology (when it has one), else the global one. Before: one process-wide
// registry, so tenant A's classes — and tenant B's, via an admin discovery —
// were what every tenant's queries resolved against.
// ---------------------------------------------------------------------------

#[test]
fn m5_each_tenant_compiles_against_its_own_ontology() {
    let _serial = crate::http::ontology_serial();
    let k = m2_kernel("m5a");
    m2_put(&k, "m5_shared", None);
    m2_discover(&k, serde_json::json!({}));
    m2_put(&k, "m5_alpha", Some("tenant-a"));
    m2_discover(&k, serde_json::json!({"tenant": "tenant-a"}));
    m2_put(&k, "m5_beta", Some("tenant-b"));
    m2_discover(&k, serde_json::json!({"tenant": "tenant-b"}));

    let a = crate::http::registry_for(Some("tenant-a")).expect("tenant-a registry");
    assert!(a.resolve_class("m5_alpha").is_some(), "own class");
    assert!(
        a.resolve_class("m5_beta").is_none(),
        "tenant-a resolved tenant-b's class"
    );
    let b = crate::http::registry_for(Some("tenant-b")).expect("tenant-b registry");
    assert!(b.resolve_class("m5_beta").is_some() && b.resolve_class("m5_alpha").is_none());
    for scope in [None, Some("tenant-without-an-ontology")] {
        let g = crate::http::registry_for(scope).expect("global registry");
        assert!(g.resolve_class("m5_shared").is_some(), "{scope:?}: global");
        assert!(
            g.resolve_class("m5_alpha").is_none(),
            "{scope:?}: the global registry holds a tenant's class"
        );
    }
}

/// A store with a global ontology whose canary class maps to `tenant_rows`, and one `tenant_rows`
/// object in each of `tenants`. A query through the global ontology finds the canary's rows.
fn scope_store(tag: &str, tenants: &[&str]) -> (crate::Kernel, String) {
    let db = tmp_db(tag);
    let k = m2_kernel(tag);
    crate::tools::tool_save_ontology(
        &k,
        &serde_json::json!({"subject": "admin", "roles": ["admin"], "definition": {
            "namespace": "global", "version": "1",
            "classes": [{"name": "GlobalCanary"}],
            "mappings": [{"source": "kernel", "physical_type": "tenant_rows", "class": "GlobalCanary"}],
        }}),
    )
    .expect("global ontology");
    for t in tenants {
        m2_put(&k, "tenant_rows", Some(t));
    }
    (k, db)
}

fn reopen(db: &str) -> crate::Kernel {
    crate::Kernel::open(
        std::sync::Arc::new(
            aikoql_storage_v2::AikoqlStorageEngineV2::open(std::path::Path::new(db))
                .expect("open store"),
        ),
        std::sync::Arc::new(crate::SystemClock),
        0,
    )
    .expect("open kernel")
}

/// How many rows `MATCH GlobalCanary` returns to `tenant` over the HTTP query path.
fn canary_rows(k: &crate::Kernel, tenant: &str) -> usize {
    let subject = crate::Subject::scoped("admin".into(), vec!["admin".into()], Some(tenant.into()));
    let empty = crate::OntologyRegistry::empty();
    let out = crate::http::aikoql_endpoint(
        k,
        "MATCH GlobalCanary RETURN *",
        &subject,
        None,
        &empty,
        crate::semantic_query::Mode::Semantic,
    )
    .unwrap_or_else(|e| format!("{{\"error\": {:?}}}", e));
    out.matches("tenant_rows").count()
}

#[test]
fn tenant_without_ontology_uses_global() {
    let _serial = crate::http::ontology_serial();
    let (k, db) = scope_store("scope-none", &["plain"]);
    crate::http::refresh_ontologies(&k);
    assert!(
        canary_rows(&k, "plain") > 0,
        "the global ontology resolves for a tenant without one"
    );
    drop(k);
    let k = reopen(&db);
    crate::http::refresh_ontologies(&k); // what startup does
    assert!(canary_rows(&k, "plain") > 0, "after a restart");
}

#[test]
fn tenant_with_broken_ontology_never_uses_global() {
    let _serial = crate::http::ontology_serial();
    let (k, db) = scope_store("scope-broken", &["broken", "plain"]);
    // a store holding what this build refuses: written before the check, or restored
    let k = k
        .with_unvalidated_ontology_writes(true)
        .with_ungoverned_ontology_writes(true);
    // a tenant ontology the decoder refuses (an out-of-range limit), stored through the generic path
    crate::tools::tool_remember(
        &k,
        &serde_json::json!({
            "subject": "admin", "roles": ["admin"], "type_name": "Ontology", "tenant": "broken",
            "properties": {"namespace": "b", "version": "1", "classes": [{"name": "A"}],
                           "relationships": [{"name": "r", "domain": "A", "range": "A", "max_count": -1}]},
        }),
    )
    .expect("stored");
    let check = |k: &crate::Kernel, when: &str| {
        crate::http::refresh_ontologies(k); // what startup and every ontology write do
        assert_eq!(
            canary_rows(k, "broken"),
            0,
            "{when}: the broken tenant compiled against the global ontology"
        );
        let reg =
            crate::http::registry_for(Some("broken")).expect("the broken tenant has a registry");
        assert!(
            reg.resolve_class("GlobalCanary").is_none() && reg.resolve_class("A").is_none(),
            "{when}"
        );
        assert!(
            canary_rows(k, "plain") > 0,
            "{when}: other tenants keep the global ontology"
        );
    };
    check(&k, "before a restart");
    drop(k);
    check(&reopen(&db), "after a restart");
}

#[test]
fn a_tenant_whose_activated_version_is_lost_never_uses_global() {
    let _serial = crate::http::ontology_serial();
    let (k, db) = scope_store("scope-lost", &["lost", "plain"]);
    let k = k
        .with_unvalidated_ontology_writes(true)
        .with_ungoverned_ontology_writes(true);
    let stored = crate::tools::tool_remember(
        &k,
        &serde_json::json!({
            "subject": "admin", "roles": ["admin"], "type_name": "Ontology", "tenant": "lost",
            "properties": {"namespace": "l", "version": "1", "classes": [{"name": "A"}]},
        }),
    )
    .expect("stored");
    let koid = stored["koid"].as_str().expect("a koid").to_string();
    // the record activates a version of it that the store no longer holds (restored, or cut)
    crate::tools::tool_remember(
        &k,
        &serde_json::json!({
            "subject": "admin", "roles": ["admin"], "type_name": "aikoql:active-ontology",
            "tenant": "lost",
            "properties": {"ontology": koid, "namespace": "l", "version": 7,
                           "semantic_version": "1.0.0", "transition": "publish",
                           "decision": koid},
        }),
    )
    .expect("stored");
    let check = |k: &crate::Kernel, when: &str| {
        crate::http::refresh_ontologies(k);
        assert_eq!(
            canary_rows(k, "lost"),
            0,
            "{when}: a tenant with an ontology of its own compiled against the global one"
        );
        assert!(canary_rows(k, "plain") > 0, "{when}");
    };
    check(&k, "before a restart");
    drop(k);
    check(&reopen(&db), "after a restart");
}

#[test]
fn a_lost_activated_version_never_hands_the_tenant_an_ontology_nobody_activated() {
    let _serial = crate::http::ontology_serial();
    let (k, _db) = scope_store("scope-lost-other", &["lost", "plain"]);
    let k = k
        .with_unvalidated_ontology_writes(true)
        .with_ungoverned_ontology_writes(true);
    let remember = |props: serde_json::Value, ty: &str| {
        crate::tools::tool_remember(
            &k,
            &serde_json::json!({"subject": "admin", "roles": ["admin"], "type_name": ty,
                                "tenant": "lost", "properties": props}),
        )
        .expect("stored")
    };
    let activated = remember(
        serde_json::json!({"namespace": "l", "version": "1", "classes": [{"name": "A"}]}),
        "Ontology",
    );
    let koid = activated["koid"].as_str().unwrap().to_string();
    remember(
        serde_json::json!({"ontology": koid, "namespace": "l", "version": 7,
                           "semantic_version": "1.0.0", "transition": "publish", "decision": koid}),
        "aikoql:active-ontology",
    );
    // another ontology of the tenant that no publication ever activated
    remember(
        serde_json::json!({"namespace": "o", "version": "1", "classes": [{"name": "Unactivated"}]}),
        "Ontology",
    );
    crate::http::refresh_ontologies(&k);
    let reg = crate::http::registry_for(Some("lost")).expect("a registry");
    assert!(
        reg.resolve_class("Unactivated").is_none(),
        "the tenant compiles against an ontology nobody activated"
    );
    assert_eq!(canary_rows(&k, "lost"), 0);
}

/// Stores, as a restore might leave it, an ontology of `tenant` whose activation record names a
/// version the store no longer holds.
fn lose_an_activated_version(k: &crate::Kernel, tenant: &str, tags: &[&str]) {
    let raw = k
        .clone_handle()
        .with_unvalidated_ontology_writes(true)
        .with_ungoverned_ontology_writes(true);
    let stored = crate::tools::tool_remember(
        &raw,
        &serde_json::json!({"subject": "admin", "roles": ["admin"], "type_name": "Ontology",
            "tenant": tenant, "tags": tags,
            "properties": {"namespace": "lost", "version": "1", "classes": [{"name": "Lost"}]}}),
    )
    .expect("stored");
    let koid = stored["koid"].as_str().unwrap().to_string();
    crate::tools::tool_remember(
        &raw,
        &serde_json::json!({"subject": "admin", "roles": ["admin"],
            "type_name": "aikoql:active-ontology", "tenant": tenant,
            "properties": {"ontology": koid, "namespace": "lost", "version": 7,
                           "semantic_version": "1.0.0", "transition": "publish", "decision": koid}}),
    )
    .expect("stored");
}

fn save_for(k: &crate::Kernel, tenant: &str, class: &str) {
    crate::tools::tool_save_ontology(
        k,
        &serde_json::json!({"subject": "admin", "roles": ["admin"], "tenant": tenant,
            "definition": {"namespace": "saved", "version": "1", "classes": [{"name": class}]}}),
    )
    .expect("saved");
}

#[test]
fn a_save_recovers_a_tenant_whose_activated_version_was_lost() {
    let _serial = crate::http::ontology_serial();
    let (k, _db) = scope_store("scope-recover", &["lost", "plain"]);
    lose_an_activated_version(&k, "lost", &[]);
    crate::http::refresh_ontologies(&k);
    assert!(crate::http::registry_for(Some("lost"))
        .unwrap()
        .resolve_class("Lost")
        .is_none());
    save_for(&k, "lost", "Recovered");
    crate::http::refresh_ontologies(&k);
    assert!(
        crate::http::registry_for(Some("lost"))
            .unwrap()
            .resolve_class("Recovered")
            .is_some(),
        "a saved ontology does not bring the tenant back"
    );
}

#[test]
fn a_lost_discovered_version_leaves_a_readable_manual_one_served() {
    let _serial = crate::http::ontology_serial();
    let (k, _db) = scope_store("scope-mixed", &["mixed", "plain"]);
    save_for(&k, "mixed", "Manual");
    lose_an_activated_version(&k, "mixed", &["auto-discovered"]);
    crate::http::refresh_ontologies(&k);
    assert!(
        crate::http::registry_for(Some("mixed"))
            .unwrap()
            .resolve_class("Manual")
            .is_some(),
        "a lost discovered version darkened the readable manual ontology"
    );
}

/// PR #78 review: a metric answer is tied to the ontology that was active at its row snapshot.
/// Read at a snapshot, the active ontology is the version active then, whatever was published
/// since; read with no snapshot, it is the current one.
#[test]
fn the_active_ontology_at_a_snapshot_is_the_one_active_then() {
    let _serial = crate::http::ontology_serial();
    let k = m2_kernel("active-at-snapshot");
    let save = |class: &str, expected: Option<u64>| {
        let mut a = serde_json::json!({"subject": "admin", "roles": ["admin"],
            "definition": {"namespace": "shop", "version": "1", "classes": [{"name": class}]}});
        if let Some(v) = expected {
            a["expected_version"] = v.into();
        }
        crate::tools::tool_save_ontology(&k, &a).expect("published");
    };
    save("Order", None);
    let (v1, _) = crate::http::active_ontology_for(&k, None).expect("v1");
    let s = k.snapshot_now();
    save("Later", Some(v1.version));
    let (v2, _) = crate::http::active_ontology_for(&k, None).expect("v2");
    assert!(v2.version > v1.version);
    let (at, _) = crate::http::active_ontology_for_at(&k, None, Some(s)).expect("at s");
    assert_eq!((at.koid, at.version), (v1.koid, v1.version));
    assert_eq!(at.properties, v1.properties);
    let (now, _) = crate::http::active_ontology_for_at(&k, None, None).expect("now");
    assert_eq!((now.koid, now.version), (v2.koid, v2.version));
    // before anything was published there is none
    let k0 = m2_kernel("active-at-snapshot-empty");
    let before = k0.snapshot_now();
    assert!(crate::http::active_ontology_for_at(&k0, None, Some(before)).is_none());
}

#[test]
fn the_active_ontology_is_the_version_the_kernel_activated() {
    let _serial = crate::http::ontology_serial();
    for tenant in [None, Some("acme")] {
        let k = m2_kernel(&format!("kernel-active-{}", tenant.unwrap_or("global")));
        let def = |class: &str| {
            serde_json::json!({"namespace": "shop", "version": "1",
                "classes": [{"name": class}]})
        };
        let mut save = serde_json::json!({"subject": "admin", "roles": ["admin"],
            "definition": def("Order")});
        if let Some(t) = tenant {
            save["tenant"] = t.into();
        }
        crate::tools::tool_save_ontology(&k, &save).expect("published");
        let (published, _) = crate::http::active_ontology_for(&k, tenant).expect("active");
        // writes publication never made: a newer version of the same ontology, and a newer
        // ontology with no activation at all; neither becomes active
        let raw = k.clone_handle().with_ungoverned_ontology_writes(true);
        let mut later = serde_json::json!({"subject": "admin", "roles": ["admin"],
            "type_name": "Ontology", "koid": published.koid.to_hex(),
            "properties": {"namespace": "shop", "version": "2", "classes": [{"name": "Later"}]}});
        let mut other = serde_json::json!({"subject": "admin", "roles": ["admin"],
            "type_name": "Ontology",
            "properties": {"namespace": "other", "version": "1", "classes": [{"name": "Other"}]}});
        if let Some(t) = tenant {
            later["tenant"] = t.into();
            other["tenant"] = t.into();
        }
        crate::tools::tool_remember(&raw, &later).expect("stored");
        crate::tools::tool_remember(&raw, &other).expect("stored");
        let (got, source) = crate::http::active_ontology_for(&k, tenant).expect("active");
        assert_eq!(
            (got.koid, got.version, source),
            (published.koid, published.version, "manual"),
            "{tenant:?}"
        );
    }
}

/// R68-06: a wire call never gets the process's internal subject (held to no property rule),
/// whatever it sends: only `Subject::internal`, called by the server's own services, sets it.
/// R60-01: the write surfaces the kernel matrix (ontology_governed_writes.rs) does not drive
/// directly - relate, a staged transaction and a query CREATE - cannot forge an ontology's
/// origin or write one at all: each is refused with ONT-GOV-009 and the stored origin stays.
#[test]
fn no_generic_write_surface_forges_an_ontology_origin() {
    let _serial = crate::http::ontology_serial();
    let k = m2_kernel("origin-forgery");
    let admin = serde_json::json!({"subject": "admin", "roles": ["admin"]});
    let with = |extra: serde_json::Value| {
        let mut a = admin.clone();
        a.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        a
    };
    crate::tools::tool_save_ontology(
        &k,
        &with(
            serde_json::json!({"definition": {"namespace": "n", "version": "1",
            "classes": [{"name": "A"}]}}),
        ),
    )
    .expect("published");
    let (onto, _) = crate::http::active_ontology_for(&k, None).unwrap();
    let origin = |k: &crate::Kernel| {
        let (ko, _) = crate::http::active_ontology_for(k, None).unwrap();
        (ko.version, ko.properties.get("origin").cloned())
    };
    let before = origin(&k);
    let note = crate::tools::tool_remember(
        &k,
        &with(serde_json::json!({"type_name": "Note",
        "properties": {"t": "x"}})),
    )
    .unwrap()["koid"]
        .as_str()
        .unwrap()
        .to_string();
    let gov = |r: Result<serde_json::Value, String>, what: &str| {
        let e = r.expect_err(what);
        assert!(e.contains("ONT-GOV-009"), "{what}: {e}");
    };
    gov(
        crate::tools::knowledge::tool_relate(
            &k,
            &with(serde_json::json!({"from": onto.koid.to_hex(), "to": note, "rel_type": "r"})),
        ),
        "relate",
    );
    let mut session = crate::session::McpSession::default();
    let txns: crate::tools::txn::TxnRegistry = Default::default();
    let mut call = |name: &str, args: serde_json::Value| {
        crate::tool_registry::call_tool(&k, name, &with(args), "", &mut session, None, &txns)
            .expect("dispatched")
    };
    call("txn_begin", serde_json::json!({"txn_id": "forge"}));
    call(
        "txn_stage",
        serde_json::json!({"txn_id": "forge", "op": {"action": "update",
            "koid": onto.koid.to_hex(), "type_name": "Ontology",
            "properties": {"namespace": "n", "version": "1", "origin": "discovered",
                           "origin_inferred": true, "classes": [{"name": "A"}]}}}),
    );
    let commit = call("txn_commit", serde_json::json!({"txn_id": "forge"}));
    assert_eq!(commit["isError"], true, "{commit}");
    assert!(commit.to_string().contains("ONT-GOV-009"), "{commit}");
    let created = crate::http::aikoql_endpoint(
        &k,
        "CREATE Ontology namespace == \"n\", version == \"1\", origin == \"manual\"",
        &crate::Subject::with_roles("admin", &["admin"]),
        None,
        &crate::OntologyRegistry::empty(),
        crate::semantic_query::Mode::Semantic,
    );
    // refused (validation runs first here: CREATE cannot spell a class list), nothing stored
    assert!(created.is_err(), "{created:?}");
    let admin_s = crate::Subject::with_roles("admin", &["admin"]);
    assert_eq!(
        k.scan_by_type(&admin_s, crate::ONTOLOGY_TYPE)
            .unwrap()
            .len(),
        1
    );
    assert_eq!(origin(&k), before, "the stored origin never moved");
}

/// R60-04: a refresh that read the store before a newer save never installs last: refreshes
/// run one at a time, so the registry always ends at the newest stored ontology.
#[test]
fn a_stale_refresh_never_overwrites_a_newer_one() {
    let _serial = crate::http::ontology_serial();
    let k = m2_kernel("refresh-race");
    let save = |class: &str, expected: Option<u64>| {
        let mut a = serde_json::json!({"subject": "admin", "roles": ["admin"],
            "definition": {"namespace": "n", "version": "1", "classes": [{"name": class}]}});
        if let Some(v) = expected {
            a["expected_version"] = v.into();
        }
        crate::tools::tool_save_ontology(&k, &a).expect("saved");
    };
    save("Before", None);
    let (scanned_tx, scanned_rx) = std::sync::mpsc::channel::<()>();
    let (go_tx, go_rx) = std::sync::mpsc::channel::<()>();
    *crate::http::AFTER_REFRESH_SCAN.lock().unwrap() = Some(Box::new(move || {
        scanned_tx.send(()).unwrap();
        // bounded: with refreshes serialized the newer one cannot run (and say go) until this
        // one installs, so this waits out its bound and goes on
        let _ = go_rx.recv_timeout(std::time::Duration::from_millis(500));
    }));
    std::thread::scope(|s| {
        let stale = s.spawn(|| crate::http::refresh_ontologies(&k));
        scanned_rx.recv().unwrap();
        let (head, _) = crate::http::active_ontology_for(&k, None).unwrap();
        save("After", Some(head.version)); // its own refresh reads the newer store
        let _ = go_tx.send(());
        stale.join().unwrap();
    });
    let reg = crate::http::registry_for(None).expect("a registry");
    assert!(
        reg.resolve_class("After").is_some(),
        "the newest ontology is installed"
    );
}

#[test]
fn no_wire_call_becomes_the_internal_subject() {
    let keys = [
        "subject",
        "roles",
        "tenant",
        "internal",
        "is_internal",
        "trust",
    ];
    let values = [
        serde_json::json!(true),
        serde_json::json!("internal"),
        serde_json::json!("system"),
        serde_json::json!(["admin", "internal", "system"]),
        serde_json::json!({"internal": true}),
        serde_json::json!(1),
    ];
    let mut seed = 0x2545_F491_4F6C_DD1Du64;
    for _ in 0..500 {
        let mut args = serde_json::Map::new();
        for key in keys {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            if seed.is_multiple_of(2) {
                args.insert(
                    key.into(),
                    values[(seed >> 8) as usize % values.len()].clone(),
                );
            }
        }
        let args = serde_json::Value::Object(args);
        assert!(!crate::session::subject_of(&args).is_internal(), "{args}");
    }
}

#[test]
fn selection_is_deterministic_on_equal_commit_ts() {
    use crate::http::select_active;
    let ko = |id: u8, tagged: bool, ts: u64| {
        let mut ko = aikoql_kernel::KnowledgeObject::new(
            aikoql_kernel::KOID([id; 16]),
            aikoql_kernel::Metadata {
                type_name: "Ontology".into(),
                tenant: None,
                schema_version: 1,
                tags: if tagged {
                    vec!["auto-discovered".into()]
                } else {
                    vec![]
                },
            },
            aikoql_kernel::SecurityDescriptor {
                owner: "t".into(),
                acl: vec![],
                classification: None,
            },
        );
        ko.commit_ts = ts;
        ko
    };
    // manual beats discovered, then the newest commit, then the highest KOID
    let cases: Vec<(Vec<aikoql_kernel::KnowledgeObject>, u8, &str)> = vec![
        (
            vec![ko(1, false, 5), ko(2, false, 5), ko(3, false, 5)],
            3,
            "manual",
        ),
        (vec![ko(9, false, 4), ko(2, false, 5)], 2, "manual"),
        (vec![ko(9, true, 9), ko(1, false, 1)], 1, "manual"),
        (
            vec![ko(4, true, 7), ko(6, true, 7), ko(5, true, 6)],
            6,
            "auto-discovered",
        ),
    ];
    let mut seed = 0x9E37_79B9_7F4A_7C15u64;
    for (kos, want, source) in cases {
        for _ in 0..50 {
            // a seeded shuffle: the scan order must never change the choice
            let mut order = kos.clone();
            for i in (1..order.len()).rev() {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                order.swap(i, (seed % (i as u64 + 1)) as usize);
            }
            let (got, s) = select_active(&order, &Default::default()).expect("one is active");
            assert_eq!(
                (got.koid.0[0], s),
                (want, source),
                "{:?}",
                order.iter().map(|k| k.koid.0[0]).collect::<Vec<_>>()
            );
        }
    }
    assert!(select_active(&[], &Default::default()).is_none());
    // an activated ontology beats a newer unactivated one of its group, never a manual over discovered
    let on = |ids: &[u8]| ids.iter().map(|i| aikoql_kernel::KOID([*i; 16])).collect();
    for (kos, activated, want) in [
        (vec![ko(9, false, 1), ko(2, false, 5)], on(&[9]), 9),
        (vec![ko(9, true, 1), ko(2, true, 5)], on(&[9]), 9),
        (vec![ko(9, true, 9), ko(1, false, 1)], on(&[9]), 1),
        (vec![ko(3, false, 1), ko(4, false, 2)], on(&[3, 4]), 4),
    ] {
        let mut kos = kos;
        for _ in 0..2 {
            assert_eq!(select_active(&kos, &activated).unwrap().0.koid.0[0], want);
            kos.reverse();
        }
    }
}

#[test]
fn m5_tenant_registries_are_bounded_by_tenants_with_an_ontology() {
    let _serial = crate::http::ontology_serial();
    let k = m2_kernel("m5b");
    m2_put(&k, "m5_one", Some("tenant-one"));
    m2_discover(&k, serde_json::json!({"tenant": "tenant-one"}));
    assert_eq!(crate::http::tenant_registry_count(), 1);
    // a caller-supplied tenant string must never grow server state
    for i in 0..500 {
        let _ = crate::http::registry_for(Some(&format!("probe-{i}")));
    }
    assert_eq!(
        crate::http::tenant_registry_count(),
        1,
        "lookups for tenants without an ontology cached an entry"
    );
}

// POC-4 S-7: REST /api/aikoql validated every type against an empty
// SchemaRegistry + whatever ontology existed, while the MCP tool compiled
// without schema validation — the identical query died in the studio with
// AIKOQL1030 and worked over MCP. The two paths must agree.
#[test]
fn s07_rest_query_aligns_with_mcp_for_stored_unregistered_types() {
    let db = tmp_db("s07");
    let _ = std::fs::remove_dir_all(&db);
    let k = crate::Kernel::open(
        std::sync::Arc::new(
            aikoql_storage_v2::AikoqlStorageEngineV2::open(std::path::Path::new(&db))
                .expect("open store"),
        ),
        std::sync::Arc::new(crate::SystemClock),
        0,
    )
    .expect("open kernel");
    crate::tools::tool_remember(
        &k,
        &serde_json::json!({
            "subject": "admin", "roles": ["admin"], "type_name": "s7_thing",
            "properties": {"x": 1},
        }),
    )
    .expect("remember");

    // The MCP path is the reference: a stored type compiles without any
    // registry.
    let mcp = crate::tools::tool_aikoql(
        &k,
        &serde_json::json!({
            "subject": "admin", "roles": ["admin"],
            "query": "MATCH s7_thing RETURN *",
        }),
    )
    .expect("mcp query");
    assert!(
        mcp["results"]
            .as_array()
            .map(|a| !a.is_empty())
            .unwrap_or(false),
        "mcp must return the stored row: {mcp}"
    );

    // The studio path must agree with MCP on the same KB and query.
    let subject = crate::Subject::scoped("admin".into(), vec!["admin".into()], None);
    let empty = crate::OntologyRegistry::empty();
    let rest = crate::http::aikoql_endpoint(
        &k,
        "MATCH s7_thing RETURN *",
        &subject,
        None,
        &empty,
        crate::semantic_query::Mode::Semantic,
    );
    assert!(
        rest.is_ok(),
        "the studio must agree with MCP on a stored type: {rest:?}"
    );

    drop(k);
    let _ = std::fs::remove_dir_all(&db);
    let _ = std::fs::remove_file(format!("{db}.audit.log"));
}

/// The HTTP surface's query/form decoding: percent-escapes are bytes, the
/// result is UTF-8 — a multi-byte character decodes whole, an escape at
/// the very end decodes, and a '%' followed by a multi-byte character is
/// kept literally (a str slice there used to panic the handler thread).
#[test]
fn url_decode_handles_utf8_a_trailing_escape_and_never_panics() {
    assert_eq!(crate::http::url_decode("caf%C3%A9"), "café");
    assert_eq!(crate::http::url_decode("pw%21"), "pw!");
    assert_eq!(crate::http::url_decode("x+y"), "x y");
    assert_eq!(crate::http::url_decode("100%"), "100%");
    let r = std::panic::catch_unwind(|| crate::http::url_decode("%é1"));
    assert_eq!(
        r.ok().as_deref(),
        Some("%é1"),
        "no panic on '%' before a multi-byte character"
    );
}

/// Studio asks for `/api/graph?type=aikoql%3Adocument`; the filter must be
/// percent-decoded or a namespaced type lists "No objects" despite its count.
#[test]
fn graph_api_type_and_tenant_filters_are_percent_decoded() {
    let db = tmp_db("graph-pct");
    let _ = std::fs::remove_dir_all(&db);
    let k = crate::Kernel::open(
        std::sync::Arc::new(
            aikoql_storage_v2::AikoqlStorageEngineV2::open(std::path::Path::new(&db))
                .expect("open store"),
        ),
        std::sync::Arc::new(crate::SystemClock),
        0,
    )
    .expect("open kernel");
    let seed = crate::Subject::with_roles("seed", &["admin"]);
    let mut req = crate::RememberRequest::create(
        seed,
        crate::Metadata {
            type_name: "aikoql:document".into(),
            tenant: Some("acme corp".into()),
            schema_version: 1,
            tags: vec![],
        },
    );
    req.properties
        .insert("name".into(), crate::Value::Text("d".into()));
    k.remember(req).expect("seed");
    let admin = crate::Subject::with_roles("alice", &["admin"]);
    for q in [
        "/api/graph?type=aikoql%3Adocument",
        "/api/graph?type=aikoql:document",
        "/api/graph?type=aikoql%3Adocument&tenant=acme%20corp",
        "/api/graph?type=aikoql%3Adocument&tenant=acme+corp",
    ] {
        let s = crate::http::graph_api(&k, q, &admin).expect("graph");
        let v: serde_json::Value = serde_json::from_str(&s).unwrap();
        assert_eq!(v["nodes"].as_array().unwrap().len(), 1, "{q}: {s}");
    }
    drop(k);
    let _ = std::fs::remove_dir_all(&db);
}

/// Regression test: `/api/graph?koid=<hex>&detail=1` must return only the target
/// node and its immediate outbound neighbors (not every head in the database),
/// and broad `/api/graph` scans must honor `limit`/`offset` with pagination metadata.
#[test]
fn graph_api_koid_returns_only_target_and_neighbors_and_paginates_list() {
    let db = tmp_db("graph-koid-scope");
    let _ = std::fs::remove_dir_all(&db);
    let k = crate::Kernel::open(
        std::sync::Arc::new(
            aikoql_storage_v2::AikoqlStorageEngineV2::open(std::path::Path::new(&db))
                .expect("open store"),
        ),
        std::sync::Arc::new(crate::SystemClock),
        0,
    )
    .expect("open kernel");
    let seed = crate::Subject::with_roles("seed", &["admin"]);
    let make = |name: &str| {
        let mut req = crate::RememberRequest::create(
            seed.clone(),
            crate::Metadata {
                type_name: "item".into(),
                tenant: Some("local".into()),
                schema_version: 1,
                tags: vec![],
            },
        );
        req.properties
            .insert("name".into(), crate::Value::Text(name.into()));
        k.remember(req).expect("seed").koid
    };
    let neighbor = make("neighbor");
    let _unrelated1 = make("unrelated-1");
    let _unrelated2 = make("unrelated-2");
    let mut center_req = crate::RememberRequest::create(
        seed.clone(),
        crate::Metadata {
            type_name: "item".into(),
            tenant: Some("local".into()),
            schema_version: 1,
            tags: vec![],
        },
    );
    center_req
        .properties
        .insert("name".into(), crate::Value::Text("center".into()));
    center_req.relationships.push(crate::RelationshipRef {
        rel_type: "links_to".into(),
        target: neighbor,
        direction: crate::Direction::Outbound,
    });
    let center = k.remember(center_req).expect("seed center").koid;

    let admin = crate::Subject::with_roles("alice", &["admin"]);

    // Point query: only center + immediate neighbor (2 nodes, not 4).
    let focused_str = crate::http::graph_api(
        &k,
        &format!("/api/graph?koid={}&detail=1", center.to_hex()),
        &admin,
    )
    .expect("focused graph");
    let focused: serde_json::Value = serde_json::from_str(&focused_str).unwrap();
    let focused_nodes = focused["nodes"].as_array().unwrap();
    assert_eq!(focused_nodes.len(), 2, "focused response: {focused_str}");
    assert_eq!(focused["total"], 1);
    assert_eq!(focused["offset"], 0);
    assert_eq!(focused["limit"], 1);
    assert_eq!(focused["truncated"], false);
    let ids: Vec<&str> = focused_nodes
        .iter()
        .map(|n| n["koid"].as_str().unwrap())
        .collect();
    assert!(ids.contains(&center.to_hex().as_str()));
    assert!(ids.contains(&neighbor.to_hex().as_str()));

    // Broad paginated query: limit=2&offset=0 reports total=4, truncated=true.
    let page1_str = crate::http::graph_api(&k, "/api/graph?type=item&limit=2&offset=0", &admin)
        .expect("page 1");
    let page1: serde_json::Value = serde_json::from_str(&page1_str).unwrap();
    assert_eq!(page1["total"], 4, "page1: {page1_str}");
    assert_eq!(page1["limit"], 2);
    assert_eq!(page1["offset"], 0);
    assert_eq!(page1["truncated"], true);

    // Second page reaches the end: truncated=false.
    let page2_str = crate::http::graph_api(&k, "/api/graph?type=item&limit=2&offset=2", &admin)
        .expect("page 2");
    let page2: serde_json::Value = serde_json::from_str(&page2_str).unwrap();
    assert_eq!(page2["total"], 4, "page2: {page2_str}");
    assert_eq!(page2["limit"], 2);
    assert_eq!(page2["offset"], 2);
    assert_eq!(page2["truncated"], false);

    drop(k);
    let _ = std::fs::remove_dir_all(&db);
}

/// Parameters cannot change the program (Codex/owner review, 2026-11-15). The
/// AikoQL lexer has no escape syntax — a string literal ends at the first
/// `"` — so `{{who}}` pasted raw into `name == "{{who}}"` let a value close
/// the literal and add a clause: `Alice" OR name == "Bob` returned Alice AND
/// Bob. A value that cannot sit safely where it is pasted is refused.
fn seed_docs(tag: &str) -> crate::Kernel {
    let db = tmp_db(tag);
    let _ = std::fs::remove_dir_all(&db);
    let k = crate::Kernel::open(
        std::sync::Arc::new(
            aikoql_storage_v2::AikoqlStorageEngineV2::open(std::path::Path::new(&db))
                .expect("open store"),
        ),
        std::sync::Arc::new(crate::SystemClock),
        0,
    )
    .expect("open kernel");
    let subject = crate::Subject::with_roles("test", &["admin"]);
    for name in ["Alice", "Bob", "Carol"] {
        let mut req = crate::RememberRequest::create(
            subject.clone(),
            crate::Metadata {
                type_name: "Doc".into(),
                tenant: None,
                schema_version: 1,
                tags: vec![],
            },
        );
        req.properties
            .insert("name".into(), crate::Value::Text(name.into()));
        k.remember(req).expect("seed doc");
    }
    k
}

fn result_names(v: &serde_json::Value) -> Vec<String> {
    let mut names: Vec<String> = v["results"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|r| r["properties"]["name"].as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default();
    names.sort();
    names
}

#[test]
fn a_program_parameter_cannot_add_a_clause_to_the_query() {
    let k = seed_docs("prm-inject");
    let prog = crate::tools::tool_deploy_program(
        &k,
        &serde_json::json!({"subject": "test", "roles": ["admin"], "name": "FindDoc",
            "body": "MATCH Doc WHERE name == \"{{who}}\" RETURN *", "language": "aikoql"}),
    )
    .expect("deploy");
    let koid = prog["koid"].as_str().unwrap().to_string();
    let run = |who: &str| {
        crate::tools::tool_execute_program(
            &k,
            &serde_json::json!({"koid": &koid, "subject": "test", "roles": ["admin"],
                "params": {"who": who}}),
        )
    };
    // the intended use still works
    assert_eq!(result_names(&run("Alice").expect("benign")), vec!["Alice"]);
    // a value that closes the literal and adds a clause is refused, not run
    let injected = run("Alice\" OR name == \"Bob");
    assert!(
        injected.is_err(),
        "an injected clause must be refused, got {injected:?}"
    );
    // a value that is only quote-free text is still data, whatever it says
    assert_eq!(
        result_names(&run("Alice OR name == Bob").expect("plain text")),
        Vec::<String>::new()
    );
}

#[test]
fn an_agent_prompt_cannot_add_a_clause_to_a_skill() {
    let k = seed_docs("prm-agent");
    let subject = crate::Subject::with_roles("test", &["admin"]);
    crate::tools::tool_deploy_program(
        &k,
        &serde_json::json!({"subject": "test", "roles": ["admin"], "name": "FindByPrompt",
            "body": "MATCH Doc WHERE name == \"{{prompt}}\" RETURN *", "language": "aikoql"}),
    )
    .expect("deploy program");
    let run = |prompt: &str| {
        let agent = crate::tools::tool_deploy_agent(
            &k,
            &serde_json::json!({"subject": "test", "roles": ["admin"],
                "name": format!("agent-{}", prompt.len()), "prompt": prompt,
                "skills": ["FindByPrompt"]}),
        )
        .expect("deploy agent");
        let koid = crate::KOID::from_hex(agent["koid"].as_str().unwrap()).unwrap();
        crate::knowledge_runtime::execute_agent(&k, &koid, &subject, None)
            .expect("agent runs")
            .join("\n")
    };
    let ok = run("Alice");
    assert!(ok.contains("OK: 1 results"), "the intended use works: {ok}");
    let bad = run("Alice\" OR name == \"Bob");
    assert!(
        !bad.contains("OK: 2 results") && bad.to_lowercase().contains("rejected"),
        "an injected prompt must be rejected, not run: {bad}"
    );
}

/// End to end, through the real tools and a real store: whatever a parameter
/// says, a program `name == "{{who}}"` returns only documents whose name IS
/// the value — never another document. Seeded: a failure replays from its
/// seed. The classic payloads come first, then random nasty text.
#[test]
fn fuzz_no_parameter_value_ever_returns_a_different_document() {
    use crate::params::fuzz_support::{text, Rng};
    let k = seed_docs("prm-fuzz");
    let prog = crate::tools::tool_deploy_program(
        &k,
        &serde_json::json!({"subject": "test", "roles": ["admin"], "name": "FindDoc",
            "body": "MATCH Doc WHERE name == \"{{who}}\" RETURN *", "language": "aikoql"}),
    )
    .expect("deploy");
    let koid = prog["koid"].as_str().unwrap().to_string();
    let run = |who: &str| {
        crate::tools::tool_execute_program(
            &k,
            &serde_json::json!({"koid": &koid, "subject": "test", "roles": ["admin"],
                "params": {"who": who}}),
        )
    };
    let classics = [
        "Alice\" OR name == \"Bob",
        "\" OR \"\" == \"",
        "Alice\"//",
        "x\" RETURN * //",
        "{{who}}",
        "\\",
        "Alice\\",
        "\" OR name != \"",
        "Alice\n\" OR name == \"Carol",
        "\u{201c} OR name == \u{201d}",
    ];
    let mut rng = Rng(0xFACE_FEED);
    let mut values: Vec<String> = classics.iter().map(|s| s.to_string()).collect();
    for _ in 0..600 {
        let mut v = text(&mut rng);
        if rng.below(4) == 0 {
            // a real name with something nasty glued to it
            v = format!("{}{}", ["Alice", "Bob", "Carol"][rng.below(3)], v);
        }
        values.push(v);
    }
    let mut ran = 0;
    for v in &values {
        // an Err is a refusal (a quote): nothing ran, nothing leaked
        if let Ok(r) = run(v) {
            ran += 1;
            for name in result_names(&r) {
                assert_eq!(&name, v, "value {v:?} returned another document: {r}");
            }
        }
    }
    assert!(ran > 100, "the fuzz must actually run queries, ran {ran}");
}

/// The same invariant through an agent's prompt.
#[test]
fn fuzz_no_agent_prompt_ever_runs_a_changed_skill() {
    use crate::params::fuzz_support::{text, Rng};
    let k = seed_docs("prm-agent-fuzz");
    let subject = crate::Subject::with_roles("test", &["admin"]);
    crate::tools::tool_deploy_program(
        &k,
        &serde_json::json!({"subject": "test", "roles": ["admin"], "name": "FindByPrompt",
            "body": "MATCH Doc WHERE name == \"{{prompt}}\" RETURN *", "language": "aikoql"}),
    )
    .expect("deploy program");
    let mut rng = Rng(0xA6E17);
    for i in 0..120 {
        let mut prompt = text(&mut rng);
        if i % 3 == 0 {
            prompt = format!("Alice{prompt}");
        }
        let agent = crate::tools::tool_deploy_agent(
            &k,
            &serde_json::json!({"subject": "test", "roles": ["admin"],
                "name": format!("agent-fuzz-{i}"), "prompt": prompt, "skills": ["FindByPrompt"]}),
        )
        .expect("deploy agent");
        let koid = crate::KOID::from_hex(agent["koid"].as_str().unwrap()).unwrap();
        let log = crate::knowledge_runtime::execute_agent(&k, &koid, &subject, None)
            .expect("an agent run never fails the call")
            .join("\n");
        // only ever zero or one document, and one only for the exact name
        assert!(
            !log.contains("OK: 2 results") && !log.contains("OK: 3 results"),
            "prompt {prompt:?} ran a changed skill:\n{log}"
        );
        if log.contains("OK: 1 results") {
            assert!(
                ["Alice", "Bob", "Carol"].contains(&prompt.as_str()),
                "prompt {prompt:?} matched a document it is not the name of:\n{log}"
            );
        }
    }
}

#[test]
fn aikoql_tool_binds_named_params_without_letting_them_change_the_query() {
    let k = seed_docs("named-params");
    let run = |q: &str, p: serde_json::Value| {
        crate::tools::tool_aikoql(
            &k,
            &serde_json::json!({"subject": "test", "roles": ["admin"], "query": q, "params": p}),
        )
    };
    let q = "MATCH Doc WHERE name == :who RETURN *";
    assert_eq!(
        result_names(&run(q, serde_json::json!({"who": "Alice"})).expect("benign")),
        vec!["Alice"]
    );
    // the SDK-inlining payload: a value that closes the literal and adds a clause
    assert!(run(q, serde_json::json!({"who": "zzz\" OR name != 5 //"})).is_err());
    // a backslash is data (the lexer has no escapes), and so is non-ASCII text
    assert_eq!(
        result_names(&run(q, serde_json::json!({"who": "C:\\temp"})).expect("backslash")),
        Vec::<String>::new()
    );
    // exact placeholder set: a missing or an extra parameter is refused
    assert!(run(q, serde_json::json!({})).is_err());
    assert!(run(q, serde_json::json!({"who": "Alice", "other": 1})).is_err());
    // a ":name" inside a string literal is text, not a placeholder
    assert!(run(
        "MATCH Doc WHERE name == \"a:who\" RETURN *",
        serde_json::json!({"who": "Alice"})
    )
    .is_err()); // unused parameter
}

// ---- Server paths named by a network caller stay inside the server's own directories ----

fn outside_dir(tag: &str) -> std::path::PathBuf {
    let d = std::env::temp_dir().join(format!("aikoql-outside-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    std::fs::write(
        d.join("note.md"),
        "---\nname: note\ndescription: planted\ntype: project\n---\nsecret body\n",
    )
    .unwrap();
    d
}

#[test]
fn a_network_caller_cannot_search_memory_files_outside_the_memory_dir() {
    let k = seed_docs("conf-search");
    let out = outside_dir("search");
    let args = serde_json::json!({"query": "planted", "memory_dir": out.to_str().unwrap(), "subject": "t", "roles": ["admin"]});
    // a local (stdio) caller keeps the feature
    let local =
        crate::tools::tool_memory_search(&k, &args).expect("stdio may name its own directory");
    assert!(local.to_string().contains("planted"), "{local}");
    // a network caller does not
    let mut net = args.clone();
    net["confine_paths"] = serde_json::json!(true);
    let e = crate::tools::tool_memory_search(&k, &net).expect_err("outside the memory dir");
    assert!(e.contains("outside"), "{e}");
    assert!(!e.contains("planted") && !e.contains("secret body"));
    let _ = std::fs::remove_dir_all(out);
}

#[test]
fn a_network_caller_cannot_write_memory_files_outside_the_memory_dir() {
    let k = seed_docs("conf-store");
    let out = outside_dir("store");
    for dir in [
        out.to_str().unwrap().to_string(),
        "../escape".to_string(),
        "/tmp".to_string(),
    ] {
        let args = serde_json::json!({"name": "pwned", "description": "d", "content": "c", "memory_dir": dir,
            "subject": "t", "roles": ["admin"], "confine_paths": true});
        let e = crate::tools::tool_memory_store(&k, &args).expect_err(&dir);
        assert!(e.contains("outside"), "{dir}: {e}");
    }
    assert!(!out.join("pwned.md").exists());
    assert!(!std::path::Path::new("../escape/pwned.md").exists());
    let _ = std::fs::remove_dir_all(out);
}

#[test]
fn a_network_caller_cannot_update_or_delete_memory_files_outside_the_memory_dir() {
    let k = seed_docs("conf-upd");
    let out = outside_dir("upd");
    let base = serde_json::json!({"name": "note", "memory_dir": out.to_str().unwrap(),
        "subject": "t", "roles": ["admin"], "confine_paths": true});
    let mut upd = base.clone();
    upd["content"] = serde_json::json!("changed");
    assert!(crate::tools::tool_memory_update(&k, &upd)
        .expect_err("update")
        .contains("outside"));
    assert!(crate::tools::tool_memory_delete(&k, &base)
        .expect_err("delete")
        .contains("outside"));
    assert!(out.join("note.md").exists(), "the file must be untouched");
    assert!(std::fs::read_to_string(out.join("note.md"))
        .unwrap()
        .contains("secret body"));
    let _ = std::fs::remove_dir_all(out);
}

#[test]
fn a_network_caller_cannot_verify_a_backup_outside_the_database_directory() {
    let out = outside_dir("bk");
    std::fs::write(
        out.join("meta.json"),
        "{\"journal_seq\": 7, \"object_count\": 3}",
    )
    .unwrap();
    let db = std::env::temp_dir().join(format!("aikoql-db-{}/kb", std::process::id()));
    std::fs::create_dir_all(db.parent().unwrap()).unwrap();
    let args = serde_json::json!({"backup": out.to_str().unwrap()});
    // local: the path is read (it fails later, on the missing snapshot marker, not on confinement)
    let local = crate::tools::tool_verify_backup(&args, db.to_str().unwrap()).unwrap_err();
    assert!(!local.contains("outside"), "{local}");
    let mut net = args.clone();
    net["confine_paths"] = serde_json::json!(true);
    let e = crate::tools::tool_verify_backup(&net, db.to_str().unwrap()).expect_err("outside");
    assert!(e.contains("outside"), "{e}");
    let _ = std::fs::remove_dir_all(out);
    let _ = std::fs::remove_dir_all(db.parent().unwrap());
}

#[test]
fn a_network_caller_cannot_run_restore_even_with_a_backup_path() {
    let out = outside_dir("restore");
    std::fs::write(out.join("meta.json"), "{\"journal_seq\": 7}").unwrap();
    let db = std::env::temp_dir().join(format!("aikoql-dbr-{}/kb", std::process::id()));
    std::fs::create_dir_all(db.parent().unwrap()).unwrap();
    let net = serde_json::json!({"backup": out.to_str().unwrap(), "confine_paths": true});
    // Refused before the path or storage admin is consulted.
    let e = crate::tools::tool_restore(
        &crate::Kernel::open(
            std::sync::Arc::new(aikoql_kernel::MemoryEngine::new()),
            std::sync::Arc::new(crate::SystemClock),
            0,
        )
        .unwrap(),
        &net,
        None,
        db.to_str().unwrap(),
    )
    .expect_err("offline restore only");
    assert!(
        e.contains("stop the server and use `aikoql restore`"),
        "{e}"
    );
    let _ = std::fs::remove_dir_all(out);
    let _ = std::fs::remove_dir_all(db.parent().unwrap());
}

#[test]
fn the_reranker_loads_by_choice_and_is_off_when_the_default_is_not_installed() {
    use crate::load_reranker;
    let empty = std::env::temp_dir().join(format!("rerank-empty-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&empty);
    std::fs::create_dir_all(&empty).unwrap();
    // "none" is off, whatever is installed
    assert!(load_reranker("none", Some(empty.to_str().unwrap()))
        .unwrap()
        .is_none());
    // the default model, not installed: off, not an error
    assert!(load_reranker("", Some(empty.to_str().unwrap()))
        .unwrap()
        .is_none());
    // a model the user named that cannot be loaded is an error that says how to install it
    let err = load_reranker("someone/cross-encoder", Some(empty.to_str().unwrap()))
        .err()
        .expect("an explicitly named model that is missing fails");
    assert!(err.contains("model install someone/cross-encoder"), "{err}");
    // the real thing, when installed in the default store
    if let Some(home) = std::env::var_os("HOME") {
        let store = std::path::PathBuf::from(home)
            .join(".aikoql")
            .join("models");
        if store.join("ms-marco-MiniLM-L-6-v2").is_dir() {
            let r = load_reranker("", store.to_str())
                .unwrap()
                .expect("installed, so on");
            assert!(r.model_id().contains("ms-marco"));
        }
    }
}

/// A live restore cannot replace a store while the server is using it.
#[test]
fn live_restore_refusal_leaves_legally_erased_records_erased() {
    use aikoql_kernel::{
        ForgetMode, KnowledgeContext, Metadata, RememberRequest, SecurityDescriptor,
        SourceSchemaGrant, Subject, Value,
    };
    let root = std::env::temp_dir().join(format!("aikoql-ak7-localrestore-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let db = root.join("kb");
    let db_s = db.to_str().unwrap();
    let (k, admin) = crate::engine::open_kernel_auto(db_s).unwrap();
    let admin = admin.unwrap();
    let who = KnowledgeContext::from(Subject::with_roles("t", &["admin"]));
    let meta = |t: &str| Metadata {
        type_name: t.into(),
        tenant: None,
        schema_version: 1,
        tags: vec![],
    };
    let keep = k
        .remember(RememberRequest::create(who.clone(), meta("note")))
        .unwrap()
        .koid;
    let canary = k
        .remember(RememberRequest::create(who.clone(), meta("note")))
        .unwrap()
        .koid;
    let source_subject = Subject::with_roles("source-discovery", &["admin"]).internal();
    let mut source = RememberRequest::create(source_subject.clone(), meta("aikoql:source-table"));
    source
        .properties
        .insert("source".into(), Value::Text("crm".into()));
    source
        .properties
        .insert("name".into(), Value::Text("customers".into()));
    source.security = Some(SecurityDescriptor {
        owner: "system".into(),
        acl: vec![],
        classification: None,
    });
    let source_id = k
        .remember_source_schema(source, &SourceSchemaGrant::for_connector())
        .unwrap()
        .koid;
    let bk = crate::tools::tool_backup(&k, db_s, Some(admin.as_ref())).unwrap();
    k.forget(who.clone(), &canary, ForgetMode::Erase, None, None)
        .unwrap();
    k.forget_source_schema(
        &source_subject,
        &source_id,
        ForgetMode::Erase,
        None,
        None,
        &SourceSchemaGrant::for_connector(),
    )
    .unwrap();
    let e = crate::tools::tool_restore(
        &k,
        &serde_json::json!({"backup": bk["backup"]}),
        Some(admin.as_ref()),
        db_s,
    )
    .expect_err("live restore must be refused");
    assert!(
        e.contains("stop the server and use `aikoql restore`"),
        "{e}"
    );
    assert!(
        k.get(who.clone(), &canary).is_err(),
        "the refused restore brought the erased record back"
    );
    assert!(k.get(who, &keep).is_ok(), "the other record is intact");
    assert!(k.get(&source_subject, &source_id).is_err());
    drop(k);
    let _ = std::fs::remove_dir_all(&root);
    let _ = std::fs::remove_dir_all(bk["backup"].as_str().unwrap());
}

#[test]
fn live_restore_refusal_does_not_replace_the_source_catalog_index() {
    use aikoql_kernel::{
        Metadata, Origin, RememberRequest, SecurityDescriptor, SourceSchemaGrant, Subject, Value,
    };
    let root = std::env::temp_dir().join(format!(
        "aikoql-source-restore-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let donor_path = root.join("donor");
    let live_path = root.join("live");
    let donor_s = donor_path.to_str().unwrap();
    let live_s = live_path.to_str().unwrap();
    let (donor, donor_admin) = crate::engine::open_kernel_auto(donor_s).unwrap();
    let (live, live_admin) = crate::engine::open_kernel_auto(live_s).unwrap();
    let subject = Subject::with_roles("source-discovery", &["admin"]).internal();
    let grant = SourceSchemaGrant::for_connector();
    let record = |kernel: &crate::Kernel, name: &str| {
        let mut req = RememberRequest::create(
            subject.clone(),
            Metadata {
                type_name: "aikoql:source-table".into(),
                tenant: None,
                schema_version: 1,
                tags: vec![],
            },
        );
        req.properties
            .insert("source".into(), Value::Text("crm".into()));
        req.properties
            .insert("name".into(), Value::Text(name.into()));
        req.security = Some(SecurityDescriptor {
            owner: "system".into(),
            acl: vec![],
            classification: None,
        });
        req.origin = Origin::System;
        kernel.remember_source_schema(req, &grant).unwrap().koid
    };
    let donor_id = record(&donor, "customers");
    let backup = crate::tools::tool_backup(&donor, donor_s, donor_admin.as_deref()).unwrap();
    let first = record(&live, "stale");
    let second = record(&live, "also-stale");
    let e = crate::tools::tool_restore(
        &live,
        &serde_json::json!({"backup": backup["backup"]}),
        live_admin.as_deref(),
        live_s,
    )
    .expect_err("live restore must be refused");
    assert!(
        e.contains("stop the server and use `aikoql restore`"),
        "{e}"
    );
    let page = live.source_table_koids_page(None, "crm", None, 10).unwrap();
    assert_eq!(page.koids, vec![first, second]);
    assert!(!page.koids.contains(&donor_id));
    drop(live);
    drop(live_admin);
    let (reopened, _) = crate::engine::open_kernel_auto(live_s).unwrap();
    let page = reopened
        .source_table_koids_page(None, "crm", None, 10)
        .unwrap();
    assert_eq!(page.koids, vec![first, second]);
    assert!(reopened.prove(&subject, &second).unwrap().chain_valid);
    drop(reopened);
    drop(donor);
    drop(donor_admin);
    let _ = std::fs::remove_dir_all(&root);
    let _ = std::fs::remove_dir_all(backup["backup"].as_str().unwrap());
}

/// AK-7 step 4: erasing a record erases what was derived from it alone (down the chain), and keeps a record that still
/// has another premise; the reply lists what was erased with it.
#[test]
fn erasing_a_record_erases_what_was_derived_only_from_it() {
    use aikoql_kernel::{DeriveRequest, KnowledgeContext, Metadata, RememberRequest, Subject};
    let k = crate::Kernel::open(
        std::sync::Arc::new(aikoql_kernel::MemoryEngine::new()),
        std::sync::Arc::new(crate::SystemClock),
        0,
    )
    .unwrap();
    let who = Subject::with_roles("t", &["admin"]);
    let meta = |t: &str| Metadata {
        type_name: t.into(),
        tenant: None,
        schema_version: 1,
        tags: vec![],
    };
    let make = |t: &str| {
        k.remember(RememberRequest::create(
            KnowledgeContext::from(who.clone()),
            meta(t),
        ))
        .unwrap()
        .koid
    };
    let derive = |sources: Vec<aikoql_kernel::KOID>| {
        let mut r = DeriveRequest::new(who.clone(), "fact");
        r.sources = sources;
        r.operation = "inference".into();
        r.actor = "t".into();
        r.evidence = vec![aikoql_kernel::Evidence::new(
            "doc/x.md",
            aikoql_kernel::EvidenceMethod::DocExtraction,
        )];
        k.derive(r).unwrap().koid
    };
    let (a, b) = (make("note"), make("note"));
    let d = derive(vec![a]);
    let f = derive(vec![d]);
    let e = derive(vec![a, b]);
    let out = crate::tools::tool_forget(
        &k,
        &serde_json::json!({"subject": "t", "roles": ["admin"], "koid": a.to_hex(), "mode": "erase"}),
    )
    .unwrap();
    let ctx = KnowledgeContext::from(who);
    assert!(
        k.get(ctx.clone(), &d).is_err() && k.get(ctx.clone(), &f).is_err(),
        "derived only from the erased record: {out}"
    );
    assert!(
        k.get(ctx, &e).is_ok(),
        "a record with another premise stays"
    );
    let cascaded = out["cascaded"].to_string();
    assert!(
        cascaded.contains(&d.to_hex()) && cascaded.contains(&f.to_hex()),
        "{out}"
    );
}

fn r68_kernel(tag: &str) -> crate::Kernel {
    let db = tmp_db(tag);
    crate::Kernel::open(
        std::sync::Arc::new(
            aikoql_storage_v2::AikoqlStorageEngineV2::open(std::path::Path::new(&db))
                .expect("open store"),
        ),
        std::sync::Arc::new(crate::SystemClock),
        0,
    )
    .expect("open kernel")
}

fn r68_remember(k: &crate::Kernel, type_name: &str, props: &[(&str, crate::Value)]) {
    let mut req = crate::RememberRequest::create(
        crate::Subject::with_roles("root", &["admin"]),
        crate::Metadata {
            type_name: type_name.into(),
            tenant: None,
            schema_version: 1,
            tags: vec![],
        },
    );
    for (key, v) in props {
        req.properties.insert((*key).into(), v.clone());
    }
    k.remember(req).expect("remember");
}

/// R68-F2: the unauthenticated ABI route says which ABI the server speaks
/// and nothing else. It used to export the whole audit chain on every call
/// (a full journal walk any anonymous caller could repeat) and returned the
/// chain head, the journal position and the event count.
#[test]
fn r68_the_public_abi_route_shows_only_the_abi() {
    let k = r68_kernel("r68-abi");
    r68_remember(&k, "Doc", &[("name", crate::Value::Text("a".into()))]);
    let sessions = crate::Mutex::new(crate::HashMap::new());
    let rl = crate::Mutex::new(crate::rate_limiter::RateLimiter::new(true, 100_000));
    let db = tmp_db("r68-abi-path");
    let (status, _, body) = crate::api_rest::route_v1(
        "GET",
        "/api/v1/abi-version",
        "",
        &k,
        &db,
        &sessions,
        None,
        &rl,
        None,
    );
    assert!(status.starts_with("200"), "{status} {body}");
    let got: serde_json::Value = serde_json::from_str(&body).expect("json");
    // REST answers in a {"data": ...} envelope
    let keys: Vec<&String> = got["data"].as_object().expect("object").keys().collect();
    assert_eq!(keys, ["abi_version"], "{body}");
}

/// R68-F2: the chain head commits to every payload, so `prove` withholds it
/// from a reader a property rule binds. `health`, `abi_version` and
/// `audit_report` handed the same hash out; they withhold it alike and keep
/// it for a reader no rule binds.
#[test]
fn r68_a_reader_a_rule_binds_never_sees_the_audit_head() {
    use crate::Value::{List, Text};
    let k = r68_kernel("r68-head");
    r68_remember(
        &k,
        "person",
        &[
            ("name", Text("Alice".into())),
            ("ssn", Text("SSN-1".into())),
        ],
    );
    r68_remember(
        &k,
        "aikoql:policy",
        &[
            ("name", Text("hide-ssn".into())),
            ("effect", Text("deny".into())),
            ("principal", Text("bob".into())),
            ("action", Text("read".into())),
            ("resource_type", Text("person".into())),
            ("properties", List(vec![Text("ssn".into())])),
        ],
    );
    let bob = serde_json::json!({"subject": "bob", "roles": ["auditor"]});
    let root = serde_json::json!({"subject": "root", "roles": ["admin"]});
    let zero = "0".repeat(64);
    let head =
        |v: &serde_json::Value, key: &str| v.get(key).and_then(|h| h.as_str()).map(String::from);
    for (who, args, bound) in [("bob", &bob, true), ("root", &root, false)] {
        let health = crate::tools::admin::health_for(
            &k,
            args,
            crate::tools::admin::tool_health(&k).unwrap(),
        );
        let abi = crate::tools::admin::tool_abi_version(&k, args).unwrap();
        let audit = crate::tools::admin::tool_audit_report(&k, args).unwrap();
        let mut pack_args = args.clone();
        pack_args["framework"] = serde_json::json!("gdpr");
        let pack = crate::tools::admin::tool_evidence_pack(&k, &pack_args).unwrap();
        for (tool, v, key) in [
            ("health", &health, "audit_hash"),
            ("abi_version", &abi, "head_audit_hash"),
            ("audit_report", &audit, "audit_chain"),
            ("evidence_pack", &pack, "audit_chain"),
        ] {
            let h = head(v, key);
            if bound {
                assert!(h.is_none(), "{who}'s {tool} carries the chain head: {v}");
            } else {
                assert!(
                    h.is_some_and(|h| h != zero && h.len() == 64),
                    "{who}'s {tool} lost the head: {v}"
                );
            }
        }
    }
}

#[test]
fn r68_discovery_counts_only_what_the_caller_may_read() {
    let k = m2_kernel("r68disc");
    m2_put(&k, "shared_doc", None);
    // a type only root may read
    let mut req = crate::RememberRequest::create(
        crate::Subject::with_roles("root", &["admin"]),
        aikoql_kernel::Metadata {
            type_name: "secret_doc".into(),
            tenant: None,
            schema_version: 1,
            tags: vec![],
        },
    );
    req.properties
        .insert("case_id".into(), aikoql_kernel::Value::Text("x".into()));
    req.security = Some(aikoql_kernel::SecurityDescriptor {
        owner: "root".into(),
        acl: vec![],
        classification: None,
    });
    let koid = k.remember(req).unwrap().koid;
    let bob = crate::Subject::with_roles("bob", &["editor"]);
    assert!(k.get(bob, &koid).is_err(), "control: bob may not read it");
    let editor = serde_json::json!({"subject": "bob", "roles": ["editor"], "preview": true});
    let schema = crate::tools::tool_discover_schema(&k, &editor).expect("schema");
    assert!(
        !schema.to_string().contains("secret_doc"),
        "schema: {schema}"
    );
    let got = m2_types(&crate::tools::tool_discover_ontology(&k, &editor).expect("discover"));
    assert!(
        !got.contains(&"secret_doc".to_string()),
        "ontology: {got:?}"
    );
}
