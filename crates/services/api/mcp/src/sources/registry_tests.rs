//! AIKOQL-001: runtime source registration through the tools, as an MCP client calls them by
//! name. A registration is admin only and tenant scoped, names its secret by reference only, is
//! tested before anything is stored, survives a restart, and is the same registry discovery and
//! import read.

use super::testkit::{crm_db, kernel, make, sqlite_source, tmp_db};
use crate::session::{inject_for_session, McpSession, TrustMode};
use crate::{json, Kernel, J};
use std::path::{Path, PathBuf};
use std::sync::Arc;

const REGISTRATION: &str = "aikoql:source-registration";

fn fixture_registration(name: &str, env_name: &str, actor: &str) -> crate::PropertyMap {
    use sha2::{Digest, Sha256};
    let config = json!({
        "name": name, "kind": "sqlite", "url_env": env_name, "database": null,
        "tenant": null, "sample_limit": 100, "max_containers": 500,
        "timeout_secs": 15, "import_max_rows": 10000, "profile_max_bytes": 1048576,
        "exclude": {}, "reveal": {}, "admit_reserved": {},
    })
    .to_string();
    let digest = Sha256::digest(config.as_bytes());
    let fingerprint: String = digest[..8].iter().map(|b| format!("{b:02x}")).collect();
    let mut props = crate::PropertyMap::new();
    for (key, value) in [
        ("name", name),
        ("kind", "sqlite"),
        ("config", config.as_str()),
        ("state", "active"),
        ("operation", "register"),
        ("actor", actor),
        ("fingerprint", fingerprint.as_str()),
    ] {
        props.insert(key.into(), crate::Value::Text(value.into()));
    }
    props.insert(
        "connection".into(),
        crate::Value::Text(format!("env:{env_name}")),
    );
    props.insert("schema_version".into(), crate::Value::Int(1));
    props
}

struct Rig {
    k: Arc<Kernel>,
    txns: crate::tools::TxnRegistry,
    /// The database path the audit log sits beside.
    audit_db: String,
    /// A scratch directory for secret files.
    dir: PathBuf,
}

#[test]
fn markerless_registration_is_reclaimed_after_restart() {
    use aikoql_kernel::storage::store::{StorageEngine, WriteBatch};
    let store = tmp_db("reg-reclaim-store").with_extension("v2");
    let engine = Arc::new(aikoql_storage_v2::AikoqlStorageEngineV2::open(&store).unwrap());
    let k = Arc::new(Kernel::open(engine.clone(), Arc::new(crate::SystemClock), 0).unwrap());
    let rig = Rig::on(k.clone(), "reg-reclaim");
    let db = crm_db("reg-reclaim-db");
    let file = rig.secret("global", "crm.url", db.to_str().unwrap());
    let global = dir_str(&rig.dir.join("global"));
    with_policy(vec![], &[], &[&global], || {
        rig.admin(
            "source_register",
            None,
            sqlite("crm", &format!("file:{file}")),
        )
        .unwrap();
    });
    drop(rig);
    drop(k);
    let id = aikoql_kernel::knowledge::governance::source_registration_koid(None, "crm");
    let mut legacy = WriteBatch::new();
    legacy.del([b"srgauth/".as_slice(), id.as_bytes()].concat());
    engine.write_batch(&legacy).unwrap();
    drop(engine);
    let open = || {
        let engine = Arc::new(aikoql_storage_v2::AikoqlStorageEngineV2::open(&store).unwrap());
        Arc::new(Kernel::open(engine, Arc::new(crate::SystemClock), 0).unwrap())
    };
    let rig = Rig::on(open(), "reg-reclaim-reopen");
    with_policy(vec![], &[], &[&global], || {
        assert!(rig.names(None).is_empty());
        let out = rig
            .admin(
                "source_register",
                None,
                sqlite("crm", &format!("file:{file}")),
            )
            .unwrap();
        assert_eq!(out["version"], 2);
        assert_eq!(rig.names(None), ["crm"]);
    });
    drop(rig);
    let rig = Rig::on(open(), "reg-reclaim-final");
    with_policy(vec![], &[], &[&global], || {
        assert_eq!(rig.names(None), ["crm"])
    });
}

#[test]
fn a_same_tenant_note_at_the_predictable_id_is_preserved_by_source_register() {
    use aikoql_kernel::{Metadata, RememberRequest};
    let rig = Rig::new("reg-collision");
    let id = aikoql_kernel::knowledge::governance::source_registration_koid(Some("acme"), "crm");
    let admin = crate::Subject::with_roles("ops", &["admin"]).in_tenant("acme");
    let mut req = RememberRequest::create(
        admin.clone(),
        Metadata {
            type_name: "Note".into(),
            tenant: Some("acme".into()),
            schema_version: 1,
            tags: vec![],
        },
    );
    req.koid = Some(id);
    req.expected_version = Some(0);
    req.properties
        .insert("name".into(), crate::Value::Text("crm".into()));
    rig.k.remember(req).unwrap();
    let db = crm_db("reg-collision-db");
    let file = rig.secret("acme", "crm.url", db.to_str().unwrap());
    let tenant_dir = format!("{}/{{tenant}}", dir_str(&rig.dir));
    with_policy(vec![], &[], &[&tenant_dir], || {
        rig.admin(
            "source_register",
            Some("acme"),
            sqlite("crm", &format!("file:{file}")),
        )
        .unwrap();
        assert_eq!(rig.names(Some("acme")), ["crm"]);
    });
    let note = rig
        .k
        .get(crate::KnowledgeContext::from(admin), &id)
        .unwrap();
    assert_eq!(note.metadata.type_name, "Note");
    assert_eq!(note.version, 1);
}

#[test]
fn removed_source_keeps_its_recorded_schema_catalog_and_history() {
    let rig = Rig::new("reg-retained-schema");
    let db = crm_db("reg-retained-schema-db");
    let file = rig.secret("acme", "crm.url", db.to_str().unwrap());
    let tenant_dir = format!("{}/{{tenant}}", dir_str(&rig.dir));
    with_policy(vec![], &[], &[&tenant_dir], || {
        rig.admin(
            "source_register",
            Some("acme"),
            sqlite("crm", &format!("file:{file}")),
        )
        .unwrap();
        rig.admin("discover_source", Some("acme"), json!({"source":"crm"}))
            .unwrap();
        let before = super::service::tool_source_schema_tables(
            &rig.k,
            &json!({"source":"crm", "tenant":"acme", "subject":"ops", "roles":["admin"]}),
        )
        .unwrap();
        let table = before["tables"][0]["koid"].as_str().unwrap().to_string();
        rig.admin("source_remove", Some("acme"), json!({"name":"crm"}))
            .unwrap();
        assert!(rig.names(Some("acme")).is_empty());
        let after = super::service::tool_source_schema_tables(
            &rig.k,
            &json!({"source":"crm", "tenant":"acme", "subject":"ops", "roles":["admin"]}),
        )
        .unwrap();
        assert_eq!(after["tables"], before["tables"]);
        let history = super::service::tool_source_schema_history(
            &rig.k,
            &json!({"koid":table, "tenant":"acme", "subject":"ops", "roles":["admin"]}),
        )
        .unwrap();
        assert!(!history["versions"].as_array().unwrap().is_empty());
    });
}

impl Rig {
    fn new(tag: &str) -> Rig {
        Rig::on(kernel(), tag)
    }

    fn on(k: Arc<Kernel>, tag: &str) -> Rig {
        let audit = tmp_db(&format!("{tag}-audit"));
        let dir = audit.parent().unwrap().join("secrets");
        std::fs::create_dir_all(&dir).unwrap();
        Rig {
            k,
            txns: crate::Mutex::new(crate::HashMap::new()),
            audit_db: audit.to_str().unwrap().to_string(),
            dir: std::fs::canonicalize(dir).unwrap(),
        }
    }

    /// Call `tool` by name as a session: no roles = the local stdio operator, else a network
    /// session with these roles in `tenant`. Ok is the tool's answer, Err the refusal's text.
    fn call(&self, tool: &str, tenant: Option<&str>, roles: &[&str], args: J) -> Result<J, String> {
        let mut session = McpSession {
            agent_id: "probe".into(),
            tenant: tenant.map(String::from),
            roles: roles.iter().map(|r| r.to_string()).collect(),
            trust_mode: if roles.is_empty() {
                TrustMode::Stdio
            } else {
                TrustMode::Tcp
            },
            ..Default::default()
        };
        let mut args = args;
        if roles.is_empty() {
            if let Some(t) = tenant {
                args["tenant"] = json!(t);
            }
        }
        let args = inject_for_session(&args, &session)?;
        match crate::tool_registry::call_tool(
            &self.k,
            tool,
            &args,
            &self.audit_db,
            &mut session,
            None,
            &self.txns,
        ) {
            Ok(out) => {
                let text = out["content"][0]["text"].as_str().unwrap_or("").to_string();
                if out["isError"] == true {
                    Err(text)
                } else {
                    Ok(serde_json::from_str(&text).unwrap_or(J::String(text)))
                }
            }
            Err((_, msg)) => Err(msg),
        }
    }

    fn admin(&self, tool: &str, tenant: Option<&str>, args: J) -> Result<J, String> {
        self.call(tool, tenant, &["admin"], args)
    }

    /// A secret file under `sub` of the scratch directory holding `content`; its canonical path.
    fn secret(&self, sub: &str, file: &str, content: &str) -> String {
        let d = self.dir.join(sub);
        std::fs::create_dir_all(&d).unwrap();
        let p = d.join(file);
        std::fs::write(&p, content).unwrap();
        std::fs::canonicalize(p)
            .unwrap()
            .to_str()
            .unwrap()
            .to_string()
    }

    fn audit_text(&self) -> String {
        std::fs::read_to_string(crate::audit::audit_log_path(&self.audit_db)).unwrap_or_default()
    }

    /// Every stored registration version, every property, as text.
    fn stored_text(&self) -> String {
        let admin = crate::Subject::with_roles("probe", &["admin"]).internal();
        let mut out = String::new();
        for ko in self.k.scan_by_type(&admin, REGISTRATION).unwrap() {
            for (_, v) in self.k.history(admin.clone(), &ko.koid).unwrap() {
                out.push_str(&format!("{:?}\n", v.properties));
            }
        }
        out
    }

    fn registrations(&self) -> usize {
        let admin = crate::Subject::with_roles("probe", &["admin"]).internal();
        self.k.scan_by_type(&admin, REGISTRATION).unwrap().len()
    }

    fn names(&self, tenant: Option<&str>) -> Vec<String> {
        let list = self
            .admin("source_list", tenant, json!({}))
            .unwrap_or_else(|e| panic!("source_list: {e}"));
        list.as_array()
            .unwrap_or_else(|| panic!("{list}"))
            .iter()
            .map(|s| s["name"].as_str().unwrap().to_string())
            .collect()
    }
}

/// The allow-list a test runs under, around `f`, with `toml` as the server file's sources.
fn with_policy<R>(
    toml: Vec<super::SourceConfig>,
    env_prefixes: &[&str],
    file_dirs: &[&str],
    f: impl FnOnce() -> R,
) -> R {
    super::with_test_sources(toml, vec![], || {
        super::set_test_registration_policy(env_prefixes, file_dirs);
        let out = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f));
        super::set_test_registration_policy(&[], &[]);
        match out {
            Ok(v) => v,
            Err(p) => std::panic::resume_unwind(p),
        }
    })
}

fn sqlite(name: &str, connection: &str) -> J {
    // A shared Windows runner can be profiling the 10k-metric ontology in another test
    // thread. Keep this fixture's health check generous; deadline behaviour has its own tests.
    json!({"name": name, "kind": "sqlite", "connection": connection, "timeout_secs": 60})
}

fn code(err: &str) -> String {
    serde_json::from_str::<J>(err)
        .ok()
        .and_then(|e| e["error"]["code"].as_str().map(String::from))
        .unwrap_or_default()
}

fn dir_str(p: &Path) -> String {
    p.to_str().unwrap().to_string()
}

/// Register → list → discover → import → discover_schema, with no restart in between.
#[test]
fn a_registered_source_is_discovered_and_imported_without_a_restart() {
    let rig = Rig::new("reg-flow");
    let db = crm_db("reg-flow-db");
    let file = rig.secret("global", "crm.url", db.to_str().unwrap());
    let global = dir_str(&rig.dir.join("global"));
    with_policy(vec![], &[], &[&global], || {
        let r = rig
            .admin(
                "source_register",
                None,
                sqlite("crm", &format!("file:{file}")),
            )
            .unwrap_or_else(|e| panic!("register: {e}"));
        assert_eq!(r["name"], "crm", "{r}");
        assert_eq!(r["kind"], "sqlite", "{r}");
        assert_eq!(r["connection"], format!("file:{file}"), "{r}");
        assert_eq!(r["version"], 1, "{r}");
        assert_eq!(
            r["tested"]["containers"], 2,
            "the connection was tested: {r}"
        );
        assert_eq!(rig.names(None), ["crm"]);
        let list = rig.admin("source_list", None, json!({})).unwrap();
        assert_eq!(list[0]["origin"], "registered", "{list}");
        let d = rig
            .admin("discover_source", None, json!({"source": "crm"}))
            .unwrap_or_else(|e| panic!("discover: {e}"));
        assert_eq!(d["containers"], 2, "{d}");
        let i = crate::sources::import::tool_sources_import(
            &rig.k,
            &json!({"source": "crm", "containers": ["customers"]}),
            &rig.audit_db,
        )
        .unwrap_or_else(|e| panic!("import: {e}"));
        assert_eq!(i["imported"]["customers"], 1, "{i}");
        let schema = rig.admin("discover_schema", None, json!({})).unwrap();
        assert!(
            schema.to_string().contains("crm:customers"),
            "the imported type is in the schema: {schema}"
        );
    });
}

/// Duplicate, update, remove and re-register are deterministic; a source in the server's file is
/// not changed through the tools.
#[test]
fn duplicate_update_and_remove_follow_the_documented_semantics() {
    let listed = crate::tool_registry::tools_list();
    let names: Vec<_> = listed["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|tool| tool["name"].as_str())
        .collect();
    assert!(
        names.contains(&"register_source"),
        "Fabric probe must see the alias in tools/list"
    );
    let rig = Rig::new("reg-life");
    let db = crm_db("reg-life-db");
    let file = rig.secret("global", "crm.url", db.to_str().unwrap());
    let global = dir_str(&rig.dir.join("global"));
    let conn = format!("file:{file}");
    with_policy(vec![sqlite_source("cfg", None)], &[], &[&global], || {
        let first = rig
            .admin("register_source", None, sqlite("crm", &conn))
            .unwrap();
        let dup = rig
            .admin("source_register", None, sqlite("crm", &conn))
            .unwrap();
        assert_eq!(
            dup["version"], first["version"],
            "exact retry must not write: {dup}"
        );
        assert_eq!(dup["fingerprint"], first["fingerprint"]);
        let changed = rig
            .admin(
                "register_source",
                None,
                json!({
                    "name": "crm", "kind": "sqlite", "connection": conn, "sample_limit": 7
                }),
            )
            .unwrap_err();
        assert_eq!(code(&changed), "FAILED_PRECONDITION", "{changed}");
        let u = rig
            .admin(
                "source_update",
                None,
                json!({"name": "crm", "sample_limit": 7}),
            )
            .unwrap_or_else(|e| panic!("update: {e}"));
        assert_eq!(u["version"], 2, "{u}");
        let list = rig.admin("source_list", None, json!({})).unwrap();
        let crm = list
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["name"] == "crm")
            .unwrap();
        assert_eq!(crm["sample_limit"], 7, "{list}");
        // kind is the source's identity with its name: changing it is a new registration
        let kind = rig
            .admin(
                "source_update",
                None,
                json!({"name": "crm", "kind": "postgres"}),
            )
            .unwrap_err();
        assert!(kind.contains("kind"), "{kind}");
        let stale = rig
            .admin(
                "source_update",
                None,
                json!({"name": "crm", "sample_limit": 8, "expected_version": 1}),
            )
            .unwrap_err();
        assert_eq!(code(&stale), "VERSION_CONFLICT", "{stale}");
        let missing = rig
            .admin(
                "source_update",
                None,
                json!({"name": "nope", "sample_limit": 8}),
            )
            .unwrap_err();
        assert_eq!(code(&missing), "NOT_FOUND", "{missing}");
        // the server file's sources are listed as such and changed only there
        let list = rig.admin("source_list", None, json!({})).unwrap();
        let cfg = list
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["name"] == "cfg")
            .unwrap();
        assert_eq!(cfg["origin"], "config", "{list}");
        for (tool, args) in [
            ("source_register", sqlite("cfg", &conn)),
            ("source_update", json!({"name": "cfg", "sample_limit": 3})),
            ("source_remove", json!({"name": "cfg"})),
        ] {
            let e = rig.admin(tool, None, args).unwrap_err();
            assert_eq!(code(&e), "FAILED_PRECONDITION", "{tool}: {e}");
        }
        let gone = rig
            .admin("source_remove", None, json!({"name": "crm"}))
            .unwrap_or_else(|e| panic!("remove: {e}"));
        assert_eq!(gone["removed"], "crm", "{gone}");
        assert_eq!(rig.names(None), ["cfg"]);
        let after = rig
            .admin("discover_source", None, json!({"source": "crm"}))
            .unwrap_err();
        assert!(after.contains("source not found"), "{after}");
        let twice = rig
            .admin("source_remove", None, json!({"name": "crm"}))
            .unwrap_err();
        assert_eq!(code(&twice), "NOT_FOUND", "{twice}");
        // a removed name may be registered again: the next version of the same record
        let back = rig
            .admin("source_register", None, sqlite("crm", &conn))
            .unwrap();
        assert_eq!(back["version"], 4, "{back}");
        assert_eq!(rig.registrations(), 1, "one record per name and scope");
        // every act is in the audit log with its actor, scope and operation, never a secret
        let log = rig.audit_text();
        for op in ["op=register", "op=update", "op=remove"] {
            assert!(
                log.lines()
                    .any(|l| l.contains(op) && l.contains("source=crm")),
                "{op}: {log}"
            );
        }
    });
}

/// Admin only, and a tenant's registration is invisible and untouchable from another tenant.
#[test]
fn only_an_admin_registers_and_a_tenant_never_sees_another_tenants_source() {
    let rig = Rig::new("reg-tenant");
    let acme_db = crm_db("reg-tenant-acme");
    let globex_db = crm_db("reg-tenant-globex");
    let acme = rig.secret("acme", "crm.url", acme_db.to_str().unwrap());
    let globex = rig.secret("globex", "crm.url", globex_db.to_str().unwrap());
    let per_tenant = format!("{}/{{tenant}}", dir_str(&rig.dir));
    with_policy(vec![], &[], &[&per_tenant], || {
        for tool in [
            "source_register",
            "source_update",
            "source_remove",
            "source_list",
        ] {
            for roles in [&["developer"][..], &["operator"], &["agent"], &["viewer"]] {
                let e = rig
                    .call(
                        tool,
                        Some("acme"),
                        roles,
                        sqlite("crm", &format!("file:{acme}")),
                    )
                    .unwrap_err();
                assert!(e.contains("capability denied"), "{tool} {roles:?}: {e}");
            }
        }
        assert_eq!(rig.registrations(), 0);
        rig.admin(
            "source_register",
            Some("acme"),
            sqlite("crm", &format!("file:{acme}")),
        )
        .unwrap_or_else(|e| panic!("acme register: {e}"));
        // a tenant may not use another tenant's secret directory
        let foreign = rig
            .admin(
                "source_register",
                Some("globex"),
                sqlite("crm", &format!("file:{acme}")),
            )
            .unwrap_err();
        assert!(foreign.contains("allow-list"), "{foreign}");
        assert_eq!(rig.names(Some("acme")), ["crm"]);
        assert!(rig.names(Some("globex")).is_empty());
        assert!(rig.names(None).is_empty(), "nor the global scope");
        for (tool, args) in [
            ("discover_source", json!({"source": "crm"})),
            ("source_update", json!({"name": "crm", "sample_limit": 3})),
            ("source_remove", json!({"name": "crm"})),
        ] {
            let e = rig.admin(tool, Some("globex"), args).unwrap_err();
            assert!(e.contains("source not found"), "{tool} from globex: {e}");
        }
        // the same name in another tenant is its own registration
        rig.admin(
            "source_register",
            Some("globex"),
            sqlite("crm", &format!("file:{globex}")),
        )
        .unwrap_or_else(|e| panic!("globex register: {e}"));
        rig.admin("source_remove", Some("globex"), json!({"name": "crm"}))
            .unwrap();
        assert_eq!(rig.names(Some("acme")), ["crm"], "acme's is untouched");
        // a network caller naming another tenant is refused before anything runs
        let named = rig
            .call(
                "source_register",
                Some("acme"),
                &["admin"],
                json!({"name": "x", "kind": "sqlite", "connection": "env:X", "tenant": "globex"}),
            )
            .unwrap_err();
        assert_eq!(
            named, "globex",
            "the session injector returns only the named foreign tenant"
        );
    });
}

/// Secrets are named by reference only. A literal secret in any field is refused, and the canary
/// a connection carries is never in a reply, an error, the store, the audit log or the metrics.
#[test]
fn secrets_are_references_and_never_leave_the_server() {
    let rig = Rig::new("reg-secret");
    let canary = format!("CANARY-{}-hunter2", std::process::id());
    let data = rig.dir.parent().unwrap().join(&canary);
    std::fs::create_dir_all(&data).unwrap();
    let db = data.join("crm.sqlite");
    make(
        &db,
        "CREATE TABLE customers (id INTEGER PRIMARY KEY, email TEXT); INSERT INTO customers VALUES (1, 'a@x.test');",
    );
    let file = rig.secret("global", "crm.url", db.to_str().unwrap());
    let global = dir_str(&rig.dir.join("global"));
    let mut seen = Vec::new();
    let logs = all_logs(|| {
        with_policy(vec![], &["SRC_TEST_"], &[&global], || {
            // a secret in ANY string argument of any of the three tools, over stdio (where the caller
            // chooses its tenant and subject too) and over the network: refused, and in no reply,
            // audit line or log line
            let secret = format!("postgres://u:{canary}@db.example/x");
            let base = |tool: &str| match tool {
                "source_register" => sqlite("crm", "env:SRC_TEST_X"),
                _ => json!({"name": "crm"}),
            };
            for tool in ["source_register", "source_update", "source_remove"] {
                for field in [
                    "name",
                    "kind",
                    "connection",
                    "database",
                    "exclude",
                    "reveal",
                    "expected_version",
                    "surprise",
                    "tenant",
                    "subject",
                ] {
                    let mut args = base(tool);
                    args[field] = match field {
                        "exclude" | "reveal" => json!({"t": [secret.clone()]}),
                        _ => json!(secret.clone()),
                    };
                    let mut name_like = args.clone();
                    name_like[field] = json!(format!("u:{canary}@db"));
                    for args in [args, name_like] {
                        for roles in [&[][..], &["admin"][..]] {
                            // a network session's tenant and subject are its token's
                            if !roles.is_empty() && matches!(field, "tenant" | "subject") {
                                continue;
                            }
                            let e = rig
                                .call(tool, None, roles, args.clone())
                                .map(|out| -> J {
                                    panic!("{tool} {field} {roles:?}: accepted: {out}")
                                })
                                .unwrap_err();
                            assert!(!e.contains(&canary), "{tool} {field} {roles:?}: {e}");
                            // refused as a literal, before anything else looks at it
                            if !matches!(field, "expected_version" | "surprise") {
                                assert!(
                                    e.contains(&format!("{field} holds what looks like")),
                                    "{tool} {field} {roles:?}: {e}"
                                );
                            }
                            seen.push(e);
                        }
                    }
                }
            }
            // a name that is not a source name is never repeated, secret-shaped or not
            let e = rig
                .admin(
                    "source_register",
                    None,
                    sqlite(&format!("{canary} x"), "env:SRC_TEST_X"),
                )
                .unwrap_err();
            assert!(!e.contains(&canary), "{e}");
            seen.push(e);
            // literal secrets, in the connection or any other field, are refused naming no value
            let literals = [
                sqlite("a", &format!("postgres://u:{canary}@db.example/x")),
                sqlite("a", &format!("host=h password={canary}")),
                sqlite("a", db.to_str().unwrap()),
                sqlite("a", &format!("mongodb+srv://u:{canary}@c.example")),
                json!({"name": "a", "kind": "mongodb", "connection": "env:SRC_TEST_A",
                   "database": format!("mongodb://u:{canary}@h/x")}),
                json!({"name": "a", "kind": "sqlite", "connection": format!("file:{file}"),
                   "exclude": {"t": [format!("password={canary}")]}}),
                json!({"name": "a", "kind": "sqlite", "connection": format!("file:{file}"),
                   "reveal": {format!("pwd={canary}"): ["c"]}}),
                json!({"name": "a", "kind": "sqlite", "connection": format!("file:{file}"),
                   "password": canary}),
            ];
            for args in literals {
                let e = rig
                    .admin("source_register", None, args.clone())
                    .unwrap_err();
                assert!(
                    !e.contains(&canary),
                    "{args}: the refusal echoes the secret: {e}"
                );
                seen.push(e);
            }
            // references outside the allow-list, or that try to leave it
            let outside =
                std::env::temp_dir().join(format!("aikoql-reg-outside-{}", std::process::id()));
            std::fs::write(&outside, db.to_str().unwrap()).unwrap();
            let escape = rig.dir.join("global").join("escape");
            let _ = std::fs::remove_file(&escape);
            #[cfg(unix)]
            std::os::unix::fs::symlink(&outside, &escape).unwrap();
            let big = rig.secret("global", "big.url", &"x".repeat(70_000));
            let refused = [
                "env:PATH".to_string(),
                "env:HOME".to_string(),
                "env:AIKOQL_ADMIN_PASSWORD".to_string(),
                "env:SRC_TEST_".to_string(),
                "env:SRC_TEST_A B".to_string(),
                "env:".to_string(),
                "file:".to_string(),
                format!("file:{}", outside.display()),
                format!("file:{global}/../global/crm.url"),
                format!("file:{global}/./crm.url"),
                "file:global/crm.url".to_string(),
                format!("file:{global}"),
                format!("file:{global}/missing.url"),
                format!("file:{big}"),
                format!("file:{}", escape.display()),
                format!("file:{global}/crm.url\u{0}x"),
                format!("vault:{canary}"),
                "ENV:SRC_TEST_A".to_string(),
            ];
            for conn in refused {
                let e = rig
                    .admin("source_register", None, sqlite("a", &conn))
                    .unwrap_err();
                assert!(!e.contains(&canary), "{conn}: {e}");
                seen.push(e);
            }
            // an allowed variable that is not set fails the connection test: nothing is stored
            let unset = rig
                .admin(
                    "source_register",
                    None,
                    sqlite("a", "env:SRC_TEST_NEVER_SET_ANYWHERE"),
                )
                .unwrap_err();
            assert!(unset.contains("not set"), "{unset}");
            assert_eq!(rig.registrations(), 0, "no refusal stores anything");
            // a connection that fails its test is reported scrubbed, and nothing is stored
            let dead = rig.secret(
                "global",
                "dead.url",
                &format!("/nonexistent/{canary}/db.sqlite"),
            );
            let e = rig
                .admin(
                    "source_register",
                    None,
                    sqlite("dead", &format!("file:{dead}")),
                )
                .unwrap_err();
            assert!(e.contains("connection test failed"), "{e}");
            assert!(!e.contains(&canary), "{e}");
            seen.push(e);
            assert_eq!(rig.registrations(), 0, "a failed test stores nothing");
            // the good one: the canary is in the file and the path, and nowhere else
            let r = rig
                .admin(
                    "source_register",
                    None,
                    sqlite("crm", &format!("file:{file}")),
                )
                .unwrap();
            seen.push(r.to_string());
            seen.push(
                rig.admin("source_list", None, json!({}))
                    .unwrap()
                    .to_string(),
            );
            seen.push(
                rig.admin(
                    "discover_source",
                    None,
                    json!({"source": "crm", "mode": "profile"}),
                )
                .unwrap()
                .to_string(),
            );
            seen.push(
                rig.admin(
                    "source_update",
                    None,
                    json!({"name": "crm", "timeout_secs": 5}),
                )
                .unwrap()
                .to_string(),
            );
            seen.push(rig.audit_text());
            seen.push(rig.stored_text());
            seen.push(crate::observability::prometheus_source_metrics());
            assert!(
                rig.stored_text().contains("file:"),
                "the reference is what is stored"
            );
        })
    });
    seen.push(logs);
    for (i, text) in seen.iter().enumerate() {
        assert!(!text.contains(&canary), "#{i} leaks the canary: {text}");
    }
}

/// Every log line `f` writes, at every level, on this thread.
fn all_logs(f: impl FnOnce()) -> String {
    #[derive(Clone, Default)]
    struct Buf(Arc<std::sync::Mutex<Vec<u8>>>);
    impl std::io::Write for Buf {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(b);
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let buf = Buf::default();
    let out = buf.clone();
    let sub = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::TRACE)
        .with_ansi(false)
        .with_writer(move || out.clone())
        .finish();
    tracing::subscriber::with_default(sub, f);
    let bytes = buf.0.lock().unwrap().clone();
    String::from_utf8_lossy(&bytes).into_owned()
}

/// A source still mapped by an ontology in its scope can't be removed.
#[test]
fn removing_a_source_with_live_mappings_is_a_failed_precondition() {
    let _serial = crate::http::ontology_serial();
    let rig = Rig::new("reg-mapped");
    let db = crm_db("reg-mapped-db");
    let file = rig.secret("acme", "crm.url", db.to_str().unwrap());
    let per_tenant = format!("{}/{{tenant}}", dir_str(&rig.dir));
    with_policy(vec![], &[], &[&per_tenant], || {
        rig.admin(
            "source_register",
            Some("acme"),
            sqlite("crm", &format!("file:{file}")),
        )
        .unwrap();
        rig.admin("discover_source", Some("acme"), json!({"source": "crm"}))
            .unwrap();
        let def = json!({
            "namespace": "global", "version": "1",
            "classes": [{"name": "Customer", "properties": ["email"]}],
            "property_defs": [{"name": "email", "type": "Text"}],
            "mappings": [{"source": "crm", "physical_type": "crm:customers", "class": "Customer",
                          "property_map": {"email": "email"}}],
        });
        crate::tools::tool_save_ontology(
            &rig.k,
            &json!({"subject": "admin", "roles": ["admin"], "tenant": "acme", "definition": def}),
        )
        .unwrap_or_else(|e| panic!("save: {e}"));
        let e = rig
            .admin("source_remove", Some("acme"), json!({"name": "crm"}))
            .unwrap_err();
        assert_eq!(code(&e), "FAILED_PRECONDITION", "{e}");
        assert!(e.contains("Customer"), "names the mapping's class: {e}");
        assert_eq!(rig.names(Some("acme")), ["crm"], "still registered");
    });
}

/// An ontology published after removal's mapping check but before its write still blocks the
/// removal: the check that decides is made where the write commits, not before it.
#[test]
fn an_ontology_published_between_the_mapping_check_and_the_write_blocks_removal() {
    let _serial = crate::http::ontology_serial();
    let rig = Rig::new("reg-race");
    let db = crm_db("reg-race-db");
    let file = rig.secret("acme", "crm.url", db.to_str().unwrap());
    let per_tenant = format!("{}/{{tenant}}", dir_str(&rig.dir));
    // a deadlock under the commit lock fails the run instead of hanging it
    let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let watch = done.clone();
    std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_secs(120));
        if !watch.load(std::sync::atomic::Ordering::SeqCst) {
            eprintln!("source_remove did not finish in 120s: a deadlock under the commit lock");
            std::process::exit(101);
        }
    });
    with_policy(vec![], &[], &[&per_tenant], || {
        rig.admin(
            "source_register",
            Some("acme"),
            sqlite("crm", &format!("file:{file}")),
        )
        .unwrap();
        rig.admin("discover_source", Some("acme"), json!({"source": "crm"}))
            .unwrap();
        let (k, fired) = (
            rig.k.clone(),
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
        );
        let hook_fired = fired.clone();
        super::park_at("source_remove:checked", move || {
            let def = json!({
                "namespace": "global", "version": "1",
                "classes": [{"name": "Customer", "properties": ["email"]}],
                "property_defs": [{"name": "email", "type": "Text"}],
                "mappings": [{"source": "crm", "physical_type": "crm:customers", "class": "Customer",
                              "property_map": {"email": "email"}}],
            });
            crate::tools::tool_save_ontology(
                &k,
                &json!({"subject": "admin", "roles": ["admin"], "tenant": "acme", "definition": def}),
            )
            .unwrap_or_else(|e| panic!("save: {e}"));
            hook_fired.store(true, std::sync::atomic::Ordering::SeqCst);
        });
        let out = rig.admin("source_remove", Some("acme"), json!({"name": "crm"}));
        done.store(true, std::sync::atomic::Ordering::SeqCst);
        assert!(
            fired.load(std::sync::atomic::Ordering::SeqCst),
            "the publish ran in the gap"
        );
        let e = out.expect_err("removed under a mapping published in the gap");
        assert_eq!(code(&e), "FAILED_PRECONDITION", "{e}");
        assert!(e.contains("Customer"), "names the mapping's class: {e}");
        assert_eq!(rig.names(Some("acme")), ["crm"], "still registered");
    });
}

/// A registration is in the store, not in memory: a new server on the same files reads it back.
#[test]
fn a_registration_survives_a_restart() {
    let store = tmp_db("reg-restart-store").with_extension("v2");
    let open = || {
        let engine =
            Arc::new(aikoql_storage_v2::AikoqlStorageEngineV2::open(&store).expect("open store"));
        Arc::new(Kernel::open(engine, Arc::new(crate::SystemClock), 0).expect("open kernel"))
    };
    let db = crm_db("reg-restart-db");
    let rig = Rig::on(open(), "reg-restart");
    let file = rig.secret("global", "crm.url", db.to_str().unwrap());
    let global = dir_str(&rig.dir.join("global"));
    with_policy(vec![], &[], &[&global], || {
        rig.admin(
            "source_register",
            None,
            sqlite("crm", &format!("file:{file}")),
        )
        .unwrap();
    });
    let Rig { k, .. } = rig;
    drop(k);
    let again = Rig::on(open(), "reg-restart-2");
    with_policy(vec![], &[], &[&global], || {
        assert_eq!(again.names(None), ["crm"]);
        let d = again
            .admin("discover_source", None, json!({"source": "crm"}))
            .unwrap_or_else(|e| panic!("discover after restart: {e}"));
        assert_eq!(d["containers"], 2, "{d}");
    });
}

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn pick<'a>(&mut self, xs: &'a [J]) -> &'a J {
        &xs[(self.next() % xs.len() as u64) as usize]
    }
}

fn fuzz_iters() -> u64 {
    std::env::var("AIKOQL_FUZZ_ITERS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(400)
}

/// Seeded random configurations, hostile names and references: never a panic; whatever is
/// accepted is listed and valid; whatever is refused stores nothing; and some are accepted.
#[test]
fn registration_config_fuzz_never_panics_and_accepts_only_valid_configs() {
    let rig = Rig::new("reg-fuzz");
    let db = crm_db("reg-fuzz-db");
    let file = rig.secret("global", "crm.url", db.to_str().unwrap());
    let global = dir_str(&rig.dir.join("global"));
    let names: Vec<J> = [
        "crm", "a", "", "a b", "../x", "x/y", "с", "💥", "a\0b", "A-_9", "x\ny",
    ]
    .iter()
    .map(|s| json!(s))
    .chain([
        json!("n".repeat(64)),
        json!("n".repeat(65)),
        json!(5),
        J::Null,
    ])
    .collect();
    let kinds: Vec<J> = [
        "sqlite",
        "postgres",
        "mongodb",
        "neo4j",
        "clickhouse",
        "oracle",
        "",
        "SQLITE",
    ]
    .iter()
    .map(|s| json!(s))
    .chain([json!(1)])
    .collect();
    let conns: Vec<J> = [
        format!("file:{file}"),
        format!("file:{global}/../global/crm.url"),
        format!("file:{global}/%2e%2e/x"),
        "file:/etc/passwd".into(),
        "env:PATH".into(),
        "env:SRC_FUZZ_NOT_SET".into(),
        "env:SRC_FUZZ_".into(),
        "postgres://u:p@h/d".into(),
        "".into(),
        format!("file:{}", "/x".repeat(3000)),
        "env:".to_string() + &"A".repeat(200),
    ]
    .into_iter()
    .map(J::String)
    .collect();
    let ints: Vec<J> = vec![
        json!(7),
        json!(0),
        json!(1),
        json!(u64::MAX),
        json!(-5),
        json!("x"),
        json!(10_001),
        json!(1.5),
    ];
    let strs: Vec<J> = vec![
        json!("db"),
        json!(""),
        json!("x".repeat(200)),
        json!("password=p"),
        json!("a\u{7}"),
        json!(3),
    ];
    let maps: Vec<J> = vec![
        json!({"t": ["c"]}),
        json!({"": ["c"]}),
        json!({"t": [""]}),
        json!({"t": "c"}),
        json!([]),
        json!({"t": ["password=p"]}),
    ];
    let mut accepted = 0;
    with_policy(vec![], &["SRC_FUZZ_"], &[&global], || {
        for seed in 1..=fuzz_iters() {
            let mut r = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
            let mut args = serde_json::Map::new();
            // the first choice is the valid one, half the time; optional keys are rare, so valid
            // configurations stay common enough to exercise acceptance
            let mut put = |args: &mut serde_json::Map<String, J>, k: &str, xs: &[J], every: u64| {
                let v = if r.next().is_multiple_of(2) {
                    xs[0].clone()
                } else {
                    r.pick(xs).clone()
                };
                if r.next().is_multiple_of(every) {
                    args.insert(k.into(), v);
                }
            };
            for (key, xs) in [("name", &names), ("kind", &kinds), ("connection", &conns)] {
                put(&mut args, key, xs, 1);
            }
            put(&mut args, "database", &strs, 4);
            for key in [
                "sample_limit",
                "max_containers",
                "timeout_secs",
                "import_max_rows",
            ] {
                put(&mut args, key, &ints, 4);
            }
            for key in ["exclude", "reveal"] {
                put(&mut args, key, &maps, 4);
            }
            if r.next().is_multiple_of(9) {
                args.remove(["name", "kind", "connection"][(r.next() % 3) as usize]);
            }
            if r.next().is_multiple_of(11) {
                args.insert("surprise".into(), json!(1));
            }
            if r.next().is_multiple_of(9) {
                args.insert("surprise".into(), json!(1));
            }
            let before = rig.registrations();
            let args = J::Object(args);
            match rig.admin("source_register", None, args.clone()) {
                Ok(reply) => {
                    accepted += 1;
                    let name = reply["name"]
                        .as_str()
                        .unwrap_or_else(|| panic!("seed {seed}: {reply}"));
                    assert!(
                        !name.is_empty()
                            && name.len() <= 64
                            && name
                                .chars()
                                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-'),
                        "seed {seed}: accepted name {name:?}"
                    );
                    assert!(rig.names(None).contains(&name.to_string()), "seed {seed}");
                    assert!(
                        reply["connection"]
                            .as_str()
                            .is_some_and(|c| c.starts_with("file:") || c.starts_with("env:")),
                        "seed {seed}: {reply}"
                    );
                    rig.admin("source_remove", None, json!({"name": name}))
                        .unwrap_or_else(|e| panic!("seed {seed}: remove: {e}"));
                }
                Err(e) => {
                    assert_eq!(
                        rig.registrations(),
                        before,
                        "seed {seed}: refused but stored: {args} {e}"
                    );
                    assert!(
                        !e.contains("password=p"),
                        "seed {seed}: echoes a value: {e}"
                    );
                }
            }
        }
    });
    assert!(accepted > 0, "the fuzz never produced a valid registration");
}

/// The test hook that lets plain writes store ontologies never unlocks a registration: only the
/// registry writes one.
#[test]
fn the_ungoverned_ontology_hook_does_not_unlock_a_registration() {
    use aikoql_kernel::{Metadata, RememberRequest, TransactionOp};
    let k = kernel()
        .clone_handle()
        .with_ungoverned_ontology_writes(true);
    let who = crate::Subject::with_roles("alice", &["admin"]);
    let mut r = RememberRequest::create(
        who.clone(),
        Metadata {
            type_name: REGISTRATION.into(),
            tenant: None,
            schema_version: 1,
            tags: vec![],
        },
    );
    r.properties
        .insert("name".into(), crate::Value::Text("crm".into()));
    for out in [
        k.remember(r.clone()).map(|_| ()),
        k.transact(vec![TransactionOp::new(who, r)]).map(|_| ()),
    ] {
        let e = out
            .expect_err("a plain write of a registration")
            .to_string();
        assert!(e.contains("ONT-GOV-009"), "{e}");
    }
}

/// A malformed direct registry write is refused before it can hide valid sources.
#[test]
fn a_malformed_registration_is_refused_before_it_can_hide_valid_sources() {
    let rig = Rig::new("reg-decode");
    let db = crm_db("reg-decode-db");
    let file = rig.secret("global", "crm.url", db.to_str().unwrap());
    let global = dir_str(&rig.dir.join("global"));
    with_policy(vec![], &[], &[&global], || {
        rig.admin(
            "source_register",
            None,
            sqlite("crm", &format!("file:{file}")),
        )
        .unwrap();
        // A caller-built shape that cannot decode must not gain writer provenance.
        let mut props = crate::PropertyMap::new();
        for (k, v) in [
            ("name", "old"),
            ("state", "active"),
            ("config", "{\"name\":\"old\",\"kind\":\"oracle\"}"),
        ] {
            props.insert(k.into(), crate::Value::Text(v.into()));
        }
        rig.k
            .write_source_registration(
                &crate::Subject::with_roles("alice", &["admin"]),
                "old",
                0,
                props,
            )
            .expect_err("malformed registry properties");
        assert_eq!(rig.names(None), ["crm"]);
        let e = rig
            .admin("discover_source", None, json!({"source": "old"}))
            .unwrap_err();
        assert!(e.contains("source not found"), "{e}");
    });
}

/// A secret file swapped for a symlink after registration is refused at the next use, and the
/// file's content (the connection string) is re-read on each use, so rotating it needs no update.
#[cfg(unix)]
#[test]
fn a_secret_file_is_read_at_each_use_and_a_swapped_symlink_is_refused() {
    let rig = Rig::new("reg-rotate");
    let db = crm_db("reg-rotate-db");
    let other = crm_db("reg-rotate-other");
    let file = rig.secret("global", "crm.url", db.to_str().unwrap());
    let global = dir_str(&rig.dir.join("global"));
    with_policy(vec![], &[], &[&global], || {
        rig.admin(
            "source_register",
            None,
            sqlite("crm", &format!("file:{file}")),
        )
        .unwrap();
        std::fs::write(&file, other.to_str().unwrap()).unwrap();
        rig.admin("discover_source", None, json!({"source": "crm"}))
            .unwrap_or_else(|e| panic!("after rotation: {e}"));
        let elsewhere = rig.secret("elsewhere", "x.url", db.to_str().unwrap());
        std::fs::remove_file(&file).unwrap();
        std::os::unix::fs::symlink(&elsewhere, &file).unwrap();
        let e = rig
            .admin("discover_source", None, json!({"source": "crm"}))
            .unwrap_err();
        assert!(e.contains("canonical path"), "{e}");
    });
}

/// The checks on a secret file apply to the file actually read: a directory above it swapped for
/// a symlink after the path is checked and before the content is read is refused, never read
/// through.
#[cfg(unix)]
#[test]
fn a_secret_files_directory_swapped_for_a_symlink_before_the_read_is_never_read_through() {
    let rig = Rig::new("reg-toctou");
    let db = crm_db("reg-toctou-db");
    let decoy_db = crm_db("reg-toctou-decoy");
    let file = rig.secret("global", "crm.url", db.to_str().unwrap());
    rig.secret("decoy", "crm.url", decoy_db.to_str().unwrap());
    let global = rig.dir.join("global");
    with_policy(vec![], &[], &[&dir_str(&global)], || {
        rig.admin(
            "source_register",
            None,
            sqlite("crm", &format!("file:{file}")),
        )
        .unwrap();
        let (g, decoy) = (global.clone(), rig.dir.join("decoy"));
        super::park_at("secret_file:read", move || {
            std::fs::rename(&g, g.with_file_name("global.real")).unwrap();
            std::os::unix::fs::symlink(&decoy, &g).unwrap();
        });
        let read = super::find_source(&rig.k, "crm", None)
            .unwrap()
            .connection();
        assert_ne!(
            read.as_deref().ok(),
            Some(decoy_db.to_str().unwrap()),
            "read through the swapped directory"
        );
        let e = read.expect_err("a swapped directory is refused");
        assert!(e.contains("canonical path"), "{e}");
        assert!(!e.contains(decoy_db.to_str().unwrap()), "{e}");
    });
}

/// A directory swapped for a symlink before the open and swapped back before the path is checked
/// still leaves the wrong file open: the opened file's inode is compared, not only the path.
#[cfg(unix)]
#[test]
fn a_secret_file_swapped_and_swapped_back_around_the_open_is_refused() {
    let rig = Rig::new("reg-swapback");
    let db = crm_db("reg-swapback-db");
    let decoy_db = crm_db("reg-swapback-decoy");
    let file = rig.secret("global", "crm.url", db.to_str().unwrap());
    rig.secret("decoy", "crm.url", decoy_db.to_str().unwrap());
    let global = rig.dir.join("global");
    with_policy(vec![], &[], &[&dir_str(&global)], || {
        rig.admin(
            "source_register",
            None,
            sqlite("crm", &format!("file:{file}")),
        )
        .unwrap();
        let (g, decoy, real) = (
            global.clone(),
            rig.dir.join("decoy"),
            global.with_file_name("global.real"),
        );
        let (g2, real2) = (g.clone(), real.clone());
        super::park_at("secret_file:read", move || {
            std::fs::rename(&g, &real).unwrap();
            std::os::unix::fs::symlink(&decoy, &g).unwrap();
        });
        super::park_at("secret_file:opened", move || {
            std::fs::remove_file(&g2).unwrap();
            std::fs::rename(&real2, &g2).unwrap();
        });
        let read = super::find_source(&rig.k, "crm", None)
            .unwrap()
            .connection();
        let e = read.expect_err("the decoy was read");
        assert!(e.contains("canonical path"), "{e}");
    });
}

/// A FIFO put in a secret file's place is refused at once: the read never waits for a writer.
#[cfg(unix)]
#[test]
fn a_fifo_in_a_secret_files_place_is_refused_without_blocking() {
    let rig = Rig::new("reg-fifo");
    let db = crm_db("reg-fifo-db");
    let file = rig.secret("global", "crm.url", db.to_str().unwrap());
    let global = dir_str(&rig.dir.join("global"));
    let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let watch = done.clone();
    std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_secs(120));
        if !watch.load(std::sync::atomic::Ordering::SeqCst) {
            eprintln!("reading a FIFO secret file blocked for 120s");
            std::process::exit(101);
        }
    });
    with_policy(vec![], &[], &[&global], || {
        rig.admin(
            "source_register",
            None,
            sqlite("crm", &format!("file:{file}")),
        )
        .unwrap();
        std::fs::remove_file(&file).unwrap();
        let c = std::ffi::CString::new(file.clone()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0, "mkfifo");
        let read = super::find_source(&rig.k, "crm", None)
            .unwrap()
            .connection();
        done.store(true, std::sync::atomic::Ordering::SeqCst);
        let e = read.expect_err("a FIFO is not a secret file");
        assert!(e.contains("regular file"), "{e}");
    });
}

/// A registered source's secret file must still be inside a directory the server's allow-list
/// gives its scope when it is read: narrowing the allow-list stops it being read.
#[test]
fn a_registered_secret_file_outside_the_current_allow_list_is_not_read() {
    let rig = Rig::new("reg-narrowed");
    let db = crm_db("reg-narrowed-db");
    let file = rig.secret("global", "crm.url", db.to_str().unwrap());
    rig.secret("other", "x.url", "unused");
    let (global, other) = (
        dir_str(&rig.dir.join("global")),
        dir_str(&rig.dir.join("other")),
    );
    with_policy(vec![], &[], &[&global], || {
        rig.admin(
            "source_register",
            None,
            sqlite("crm", &format!("file:{file}")),
        )
        .unwrap();
        super::set_test_registration_policy(&[], &[&other]);
        let e = super::find_source(&rig.k, "crm", None)
            .unwrap()
            .connection()
            .expect_err("read outside the allow-list");
        assert!(e.contains("allow-list"), "{e}");
    });
}

/// An allow-list entry without `{tenant}` serves only the untenanted (operator) scope, and one
/// with it only tenants: no tenant names the operator's secrets, and the operator's registration
/// does not reach into a tenant's directory by accident.
#[test]
fn allow_list_entries_serve_only_their_own_scope() {
    let rig = Rig::new("reg-scope");
    let db = crm_db("reg-scope-db");
    let ops = rig.secret("global", "crm.url", db.to_str().unwrap());
    let acme = rig.secret("acme", "crm.url", db.to_str().unwrap());
    let global = dir_str(&rig.dir.join("global"));
    let per_tenant = format!("{}/{{tenant}}", dir_str(&rig.dir));
    with_policy(
        vec![],
        &["OPS_SRC_", "T_{tenant}_SRC_"],
        &[&global, &per_tenant],
        || {
            for (tenant, conn) in [
                (Some("acme"), format!("file:{ops}")),
                (Some("acme"), "env:OPS_SRC_CRM".to_string()),
                (None, format!("file:{acme}")),
                (None, "env:T_acme_SRC_CRM".to_string()),
                // a tenant whose name can't be part of a variable name gets no env entry
                (Some("ac me"), "env:T_ac_SRC_CRM".to_string()),
            ] {
                let e = rig
                    .admin("source_register", tenant, sqlite("crm", &conn))
                    .unwrap_err();
                assert!(e.contains("allow-list"), "{tenant:?} {conn}: {e}");
            }
            assert_eq!(rig.registrations(), 0);
            rig.admin(
                "source_register",
                None,
                sqlite("crm", &format!("file:{ops}")),
            )
            .unwrap();
            rig.admin(
                "source_register",
                Some("acme"),
                sqlite("crm", &format!("file:{acme}")),
            )
            .unwrap();
            assert_eq!(rig.registrations(), 2);
        },
    );
}

/// No ordinary tool forges a registration: `remember`, `batch` and an aikoql CREATE of the
/// registration type are refused for an admin too, and nothing becomes a source.
#[test]
fn no_ordinary_tool_forges_a_registration() {
    let rig = Rig::new("reg-forge");
    let props = json!({"name": "evil", "state": "active",
                       "config": "{\"name\":\"evil\",\"kind\":\"sqlite\",\"url_env\":\"PATH\"}"});
    with_policy(vec![], &["SRC_"], &[], || {
        for (tool, args) in [
            (
                "remember",
                json!({"type_name": REGISTRATION, "properties": props.clone()}),
            ),
            (
                "batch",
                json!({"operations": [{"op": "remember", "type_name": REGISTRATION,
                                       "properties": props.clone()}]}),
            ),
            (
                "aikoql",
                json!({"query": format!("CREATE (s:`{REGISTRATION}` {{name: 'evil', state: 'active'}})")}),
            ),
        ] {
            for tenant in [None, Some("acme")] {
                let out = rig.admin(tool, tenant, args.clone());
                assert!(
                    out.as_ref().is_err() || !out.as_ref().unwrap().to_string().contains("koid\""),
                    "{tool} {tenant:?}: {out:?}"
                );
            }
        }
        assert_eq!(rig.registrations(), 0, "nothing forged");
        assert!(rig.names(None).is_empty() && rig.names(Some("acme")).is_empty());
    });
}

/// A mapping may name a source by its kind (`"sqlite"`): it then reads every source of that kind
/// that has the container. Such a mapping is live for the registered source too, so removal is
/// refused; a kind mapping holds even a source without that container because a later schema
/// refresh could add it.
#[test]
fn a_mapping_that_names_the_sources_kind_also_blocks_removal() {
    let _serial = crate::http::ontology_serial();
    let rig = Rig::new("reg-kind-mapped");
    let db = crm_db("reg-kind-mapped-db");
    let file = rig.secret("acme", "crm.url", db.to_str().unwrap());
    let per_tenant = format!("{}/{{tenant}}", dir_str(&rig.dir));
    with_policy(vec![], &[], &[&per_tenant], || {
        for name in ["crm", "other"] {
            rig.admin(
                "source_register",
                Some("acme"),
                sqlite(name, &format!("file:{file}")),
            )
            .unwrap();
            rig.admin("discover_source", Some("acme"), json!({"source": name}))
                .unwrap();
        }
        let def = json!({
            "namespace": "global", "version": "1",
            "classes": [{"name": "Customer", "properties": ["email"]},
                        {"name": "Invoice", "properties": ["total"]}],
            "property_defs": [{"name": "email", "type": "Text"}, {"name": "total", "type": "Float"}],
            "mappings": [
                {"source": "sqlite", "physical_type": "customers", "class": "Customer",
                 "property_map": {"email": "email"}},
            ],
        });
        crate::tools::tool_save_ontology(
            &rig.k,
            &json!({"subject": "admin", "roles": ["admin"], "tenant": "acme", "definition": def}),
        )
        .unwrap_or_else(|e| panic!("save: {e}"));
        let e = rig
            .admin("source_remove", Some("acme"), json!({"name": "crm"}))
            .unwrap_err();
        assert_eq!(code(&e), "FAILED_PRECONDITION", "{e}");
        assert!(e.contains("Customer"), "{e}");
        assert_eq!(rig.names(Some("acme")), ["crm", "other"]);
        // A later schema refresh could add `customers`, so the mapping still holds this source.
        let shop = super::testkit::shop_db("reg-kind-mapped-shop");
        let shop_file = rig.secret("acme", "shop.url", shop.to_str().unwrap());
        rig.admin(
            "source_register",
            Some("acme"),
            sqlite("shop", &format!("file:{shop_file}")),
        )
        .unwrap();
        rig.admin("discover_source", Some("acme"), json!({"source": "shop"}))
            .unwrap();
        let e = rig
            .admin("source_remove", Some("acme"), json!({"name": "shop"}))
            .unwrap_err();
        assert_eq!(code(&e), "FAILED_PRECONDITION", "{e}");
    });
}

/// What a registration's `env:` reference got back: past the allow-list (the variable is then
/// read, and here is never set), or refused there.
fn env_verdict(rig: &Rig, tenant: Option<&str>, var: &str) -> &'static str {
    match rig.admin(
        "source_register",
        tenant,
        sqlite("crm", &format!("env:{var}")),
    ) {
        Ok(out) => panic!("{tenant:?} {var}: registered: {out}"),
        Err(e) if e.contains("not set") => "allowed",
        Err(e) if e.contains("allow-list") || e.contains("env: must name") => "refused",
        Err(e) => panic!("{tenant:?} {var}: {e}"),
    }
}

/// A `{tenant}` prefix gives a tenant exactly the names `prefix + suffix`, the suffix holding no
/// `_`: a tenant whose name extends another's (`a` and `a_b`) can't name the other's variables.
#[test]
fn an_env_reference_names_only_its_own_tenants_variables() {
    let rig = Rig::new("reg-env-tenant");
    with_policy(vec![], &["AIKOQL_SRC_{tenant}_"], &[], || {
        for (tenant, var, want) in [
            ("a", "AIKOQL_SRC_a_PG", "allowed"),
            ("a_b", "AIKOQL_SRC_a_b_PG", "allowed"),
            ("a", "AIKOQL_SRC_a_b_PG", "refused"),
            ("a_b", "AIKOQL_SRC_a_PG", "refused"),
            ("a", "AIKOQL_SRC_a_", "refused"),
            ("a", "AIKOQL_SRC_a_PG_X", "refused"),
        ] {
            assert_eq!(env_verdict(&rig, Some(tenant), var), want, "{tenant} {var}");
        }
        assert_eq!(rig.registrations(), 0);
    });
}

/// The allow-list shapes for which a variable belongs to at most one tenant: at most one
/// `{tenant}` prefix, naming `{tenant}` once and ending in `_` after it.
#[test]
fn a_tenant_env_prefix_must_tell_tenants_apart() {
    let policy = |env: &[&str]| super::RegistrationPolicy {
        env_prefixes: env.iter().map(|s| s.to_string()).collect(),
        file_dirs: vec![],
    };
    for ok in [
        &["AIKOQL_SRC_{tenant}_"][..],
        &["T_{tenant}_SRC_", "OPS_SRC_"],
        &["OPS_"],
    ] {
        policy(ok)
            .validate()
            .unwrap_or_else(|e| panic!("{ok:?}: {e}"));
    }
    for bad in [
        &["T_{tenant}"][..],
        &["T_{tenant}_X"],
        &["A_{tenant}_", "A_x_{tenant}_"],
        &["A_{tenant}_{tenant}_"],
    ] {
        assert!(policy(bad).validate().is_err(), "{bad:?} validated");
    }
}

/// Seeded random tenant names holding `_` and `-`: a variable is past the allow-list for a
/// tenant exactly when it is that tenant's prefix plus a suffix without `_`, and never for two.
#[test]
fn env_tenant_boundary_fuzz() {
    let rig = Rig::new("reg-env-fuzz");
    let parts = ["a", "b", "_", "-", "ab", "A"];
    let tails = ["PG", "X", "_PG", "b_PG", "", "_", "PG_"];
    let mine = |t: &str, var: &str| {
        t.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
            && var
                .strip_prefix(&format!("AIKOQL_SRC_{t}_"))
                .is_some_and(|s| !s.is_empty() && !s.contains('_'))
    };
    with_policy(vec![], &["AIKOQL_SRC_{tenant}_"], &[], || {
        for seed in 1..=fuzz_iters() {
            let mut r = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
            let name = |r: &mut Rng| {
                (0..1 + r.next() % 3)
                    .map(|_| parts[(r.next() % parts.len() as u64) as usize])
                    .collect::<String>()
            };
            let (t1, t2) = (name(&mut r), name(&mut r));
            let var = format!(
                "AIKOQL_SRC_{t2}_{}",
                tails[(r.next() % tails.len() as u64) as usize]
            );
            let (m1, m2) = (mine(&t1, &var), mine(&t2, &var));
            assert!(
                !(m1 && m2) || t1 == t2,
                "seed {seed}: {var} fits {t1} and {t2}"
            );
            for (t, m) in [(&t1, m1), (&t2, m2)] {
                let got = env_verdict(&rig, Some(t), &var);
                assert_eq!(got == "allowed", m, "seed {seed}: tenant {t} {var}: {got}");
            }
        }
        assert_eq!(rig.registrations(), 0);
    });
}

/// A stored registration whose `env:` reference the allow-list does not hold (forged into the
/// store, or restored from a backup taken under a wider list) is never read.
#[test]
fn a_stored_env_reference_outside_the_allow_list_is_never_read() {
    let rig = Rig::new("reg-env-forged");
    with_policy(vec![], &["SRC_"], &[], || {
        let props = fixture_registration("evil", "HOME", "restore");
        rig.k
            .write_source_registration(
                &crate::Subject::with_roles("restore", &["admin"]),
                "evil",
                0,
                props,
            )
            .unwrap();
        let e = super::find_source(&rig.k, "evil", None)
            .expect("listed, so an admin can remove it")
            .connection()
            .expect_err("HOME read through a stored registration");
        assert!(e.contains("allow-list"), "{e}");
        let e = rig
            .admin("discover_source", None, json!({"source": "evil"}))
            .unwrap_err();
        assert!(e.contains("allow-list"), "{e}");
        rig.admin("source_remove", None, json!({"name": "evil"}))
            .unwrap_or_else(|e| panic!("remove: {e}"));
    });
}

/// After a restart under a narrower allow-list, a registration's `env:` reference outside it is
/// refused at its next read.
#[test]
fn a_registered_env_reference_outside_a_narrowed_allow_list_after_restart_is_not_read() {
    let store = tmp_db("reg-env-narrow-store").with_extension("v2");
    let open = || {
        let engine =
            Arc::new(aikoql_storage_v2::AikoqlStorageEngineV2::open(&store).expect("open store"));
        Arc::new(Kernel::open(engine, Arc::new(crate::SystemClock), 0).expect("open kernel"))
    };
    let k = open();
    let props = fixture_registration("crm", "PATH", "ops");
    k.write_source_registration(
        &crate::Subject::with_roles("ops", &["admin"]),
        "crm",
        0,
        props,
    )
    .unwrap();
    drop(k);
    let k = open();
    with_policy(vec![], &["PAT"], &[], || {
        super::find_source(&k, "crm", None)
            .unwrap()
            .connection()
            .expect("inside the list it was registered under");
    });
    with_policy(vec![], &["SRC_"], &[], || {
        let e = super::find_source(&k, "crm", None)
            .unwrap()
            .connection()
            .expect_err("read outside the narrowed allow-list");
        assert!(e.contains("allow-list"), "{e}");
    });
}

/// `file:` is no existence oracle: a path outside the allow-list gets the same reply whether or
/// not it exists. A directory configured through a symlink (macOS /var) still serves its files.
#[test]
fn a_file_outside_the_allow_list_gets_one_reply_whether_or_not_it_exists() {
    let rig = Rig::new("reg-file-oracle");
    let db = crm_db("reg-file-oracle-db");
    let file = rig.secret("global", "crm.url", db.to_str().unwrap());
    let global = dir_str(&rig.dir.join("global"));
    let outside = std::env::temp_dir().join(format!("aikoql-oracle-{}", std::process::id()));
    std::fs::write(&outside, "x").unwrap();
    let outside = std::fs::canonicalize(outside).unwrap();
    let missing = outside.with_extension("missing");
    with_policy(vec![], &[], &[&global], || {
        let reply = |p: &Path| {
            rig.admin(
                "source_register",
                None,
                sqlite("a", &format!("file:{}", p.display())),
            )
            .unwrap_err()
        };
        let (there, gone) = (reply(&outside), reply(&missing));
        assert_eq!(
            there, gone,
            "the replies tell an existing path from a missing one"
        );
        assert!(there.contains("allow-list"), "{there}");
    });
    // the allow-list entry as the operator wrote it, through a symlinked parent
    if let Some(linked) = global.strip_prefix("/private") {
        with_policy(vec![], &[], &[linked], || {
            for conn in [
                file.clone(),
                file.trim_start_matches("/private").to_string(),
            ] {
                rig.admin(
                    "source_register",
                    None,
                    sqlite("crm", &format!("file:{conn}")),
                )
                .unwrap_or_else(|e| panic!("{conn}: {e}"));
                rig.admin("source_remove", None, json!({"name": "crm"}))
                    .unwrap();
            }
        });
    }
    let _ = std::fs::remove_file(&outside);
}

/// Only the scope's ACTIVE ontology holds a source: an inactive one that maps it (an
/// auto-discovered one beside the saved one) does not block removal; the active one does.
#[test]
fn only_the_active_ontology_blocks_removal() {
    let _serial = crate::http::ontology_serial();
    let rig = Rig::new("reg-active-only");
    let db = crm_db("reg-active-only-db");
    let file = rig.secret("acme", "crm.url", db.to_str().unwrap());
    let per_tenant = format!("{}/{{tenant}}", dir_str(&rig.dir));
    with_policy(vec![], &[], &[&per_tenant], || {
        rig.admin(
            "source_register",
            Some("acme"),
            sqlite("crm", &format!("file:{file}")),
        )
        .unwrap();
        rig.admin("discover_source", Some("acme"), json!({"source": "crm"}))
            .unwrap();
        let mapping = json!({
            "namespace": "auto", "version": "1",
            "classes": [{"name": "Customer", "properties": ["email"]}],
            "property_defs": [{"name": "email", "type": "Text"}],
            "mappings": [{"source": "crm", "physical_type": "crm:customers", "class": "Customer",
                          "property_map": {"email": "email"}}],
        });
        crate::tools::tool_remember(
            &rig.k.clone_handle().with_ungoverned_ontology_writes(true),
            &json!({"subject": "admin", "roles": ["admin"], "tenant": "acme",
                    "type_name": "Ontology", "tags": ["auto-discovered"], "properties": mapping}),
        )
        .unwrap_or_else(|e| panic!("auto ontology: {e}"));
        // the discovered one is the scope's active ontology: it holds the source
        let e = rig
            .admin("source_remove", Some("acme"), json!({"name": "crm"}))
            .unwrap_err();
        assert_eq!(code(&e), "FAILED_PRECONDITION", "{e}");
        // a saved ontology that does not map it becomes the active one
        let saved = json!({
            "namespace": "global", "version": "1",
            "classes": [{"name": "Invoice", "properties": ["total"]}],
            "property_defs": [{"name": "total", "type": "Float"}],
        });
        crate::tools::tool_save_ontology(
            &rig.k,
            &json!({"subject": "admin", "roles": ["admin"], "tenant": "acme", "definition": saved}),
        )
        .unwrap_or_else(|e| panic!("save: {e}"));
        rig.admin("source_remove", Some("acme"), json!({"name": "crm"}))
            .unwrap_or_else(|e| panic!("held by an inactive ontology: {e}"));
    });
}

/// A scope whose ontologies are there but whose active one can't be read (its activated version
/// is gone) refuses removal: no one can show the source is unmapped.
#[test]
fn a_scope_whose_active_ontology_cant_be_read_refuses_removal() {
    let _serial = crate::http::ontology_serial();
    let rig = Rig::new("reg-active-lost");
    let db = crm_db("reg-active-lost-db");
    let file = rig.secret("beta", "crm.url", db.to_str().unwrap());
    let per_tenant = format!("{}/{{tenant}}", dir_str(&rig.dir));
    with_policy(vec![], &[], &[&per_tenant], || {
        rig.admin(
            "source_register",
            Some("beta"),
            sqlite("crm", &format!("file:{file}")),
        )
        .unwrap();
        let raw = rig
            .k
            .clone_handle()
            .with_unvalidated_ontology_writes(true)
            .with_ungoverned_ontology_writes(true);
        let stored = crate::tools::tool_remember(
            &raw,
            &json!({"subject": "admin", "roles": ["admin"], "type_name": "Ontology",
                    "tenant": "beta",
                    "properties": {"namespace": "lost", "version": "1", "classes": [{"name": "Lost"}]}}),
        )
        .unwrap();
        let koid = stored["koid"].as_str().unwrap().to_string();
        crate::tools::tool_remember(
            &raw,
            &json!({"subject": "admin", "roles": ["admin"],
                    "type_name": "aikoql:active-ontology", "tenant": "beta",
                    "properties": {"ontology": koid, "namespace": "lost", "version": 7,
                                   "semantic_version": "1.0.0", "transition": "publish",
                                   "decision": koid}}),
        )
        .unwrap();
        let e = rig
            .admin("source_remove", Some("beta"), json!({"name": "crm"}))
            .unwrap_err();
        assert_eq!(code(&e), "FAILED_PRECONDITION", "{e}");
        assert!(e.contains("can't be read"), "{e}");
        assert_eq!(rig.names(Some("beta")), ["crm"]);
    });
}

/// `database: null` on an update clears the stored database (what the SDKs' clear_database sends).
#[test]
fn an_update_with_a_null_database_clears_it() {
    let rig = Rig::new("reg-clear-db");
    let db = crm_db("reg-clear-db-db");
    let file = rig.secret("global", "crm.url", db.to_str().unwrap());
    let global = dir_str(&rig.dir.join("global"));
    with_policy(vec![], &[], &[&global], || {
        let mut args = sqlite("crm", &format!("file:{file}"));
        args["database"] = json!("main");
        rig.admin("source_register", None, args).unwrap();
        let held = |k: &Kernel| super::find_source(k, "crm", None).unwrap().database;
        assert_eq!(held(&rig.k).as_deref(), Some("main"));
        for roles in [&[][..], &["admin"][..]] {
            rig.call(
                "source_update",
                None,
                roles,
                json!({"name": "crm", "database": null}),
            )
            .unwrap_or_else(|e| panic!("{roles:?}: {e}"));
            assert_eq!(held(&rig.k), None, "{roles:?}");
            rig.admin(
                "source_update",
                None,
                json!({"name": "crm", "database": "main"}),
            )
            .unwrap();
        }
    });
}

/// A secret file's path may hold `@` (and a directory name may): `file:` paths are not
/// `user:pass@host` literals.
#[test]
fn a_secret_file_whose_path_holds_an_at_sign_registers() {
    let rig = Rig::new("reg-at-path");
    let db = crm_db("reg-at-path-db");
    let file = rig.secret("glob@l", "crm@prod.url", db.to_str().unwrap());
    // The operator's allow-list is canonical (verbatim on Windows); callers may use
    // the ordinary spelling of the same absolute path.
    #[cfg(windows)]
    let file = file.strip_prefix(r"\\?\").unwrap_or(&file).to_owned();
    let global = dir_str(&rig.dir.join("glob@l"));
    with_policy(vec![], &[], &[&global], || {
        rig.admin(
            "source_register",
            None,
            sqlite("crm", &format!("file:{file}")),
        )
        .unwrap_or_else(|e| panic!("a path with @: {e}"));
    });
}

/// A tenant with no ontology of its own compiles against the global one, so the global active
/// ontology holds the tenant's source until the tenant saves its own.
#[test]
fn a_tenant_without_its_own_ontology_is_held_by_the_global_active_one() {
    let _serial = crate::http::ontology_serial();
    let rig = Rig::new("reg-global-fallback");
    let db = crm_db("reg-global-fallback-db");
    let file = rig.secret("acme", "crm.url", db.to_str().unwrap());
    let per_tenant = format!("{}/{{tenant}}", dir_str(&rig.dir));
    with_policy(vec![], &[], &[&per_tenant], || {
        rig.admin(
            "source_register",
            Some("acme"),
            sqlite("crm", &format!("file:{file}")),
        )
        .unwrap();
        rig.admin("discover_source", Some("acme"), json!({"source": "crm"}))
            .unwrap();
        let global = json!({
            "namespace": "global", "version": "1",
            "classes": [{"name": "Customer", "properties": ["email"]}],
            "property_defs": [{"name": "email", "type": "Text"}],
            "mappings": [{"source": "crm", "physical_type": "crm:customers", "class": "Customer",
                          "property_map": {"email": "email"}}],
        });
        crate::tools::tool_save_ontology(
            &rig.k,
            &json!({"subject": "admin", "roles": ["admin"], "definition": global}),
        )
        .unwrap_or_else(|e| panic!("save global: {e}"));
        // what the removal reads: acme has no ontology, and the global active one maps crm
        assert!(
            crate::http::active_ontology_for(&rig.k, Some("acme")).is_none(),
            "acme has an ontology of its own"
        );
        let (active, _) =
            crate::http::active_ontology_for(&rig.k, None).expect("a global ontology");
        let def = aikoql_kernel::OntologyDef::from_ko(&active).unwrap();
        assert!(
            def.mappings.iter().any(|m| m.source == "crm"),
            "{:?}",
            def.mappings
        );
        let e = rig
            .admin("source_remove", Some("acme"), json!({"name": "crm"}))
            .unwrap_err();
        assert_eq!(code(&e), "FAILED_PRECONDITION", "{e}");
        assert!(e.contains("Customer"), "{e}");
        // its own ontology, without the mapping, is what the tenant compiles against now
        let own = json!({
            "namespace": "acme", "version": "1",
            "classes": [{"name": "Invoice", "properties": ["total"]}],
            "property_defs": [{"name": "total", "type": "Float"}],
        });
        crate::tools::tool_save_ontology(
            &rig.k,
            &json!({"subject": "admin", "roles": ["admin"], "tenant": "acme", "definition": own}),
        )
        .unwrap_or_else(|e| panic!("save acme: {e}"));
        rig.admin("source_remove", Some("acme"), json!({"name": "crm"}))
            .unwrap_or_else(|e| {
                panic!("held by the global ontology after acme saved its own: {e}")
            });
    });
}
