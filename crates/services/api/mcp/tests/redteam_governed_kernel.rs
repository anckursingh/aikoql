//! Red team (PR #77, b61b0f24): attacks on "background jobs never version a governed record" and
//! the governed-encryption upgrade path, through the kernel's public API only.
//!
//! A legacy (v0.5.2-shaped) store is stood in for the way the PR's own tests do it: a kernel with
//! an ordinary encryption policy on a governed type and `with_ungoverned_ontology_writes(true)`,
//! which lets `remember` store a governed type as v0.5.2 did. The upgraded kernel is then reopened
//! on the same store with the configuration the new loader accepts (no policy on governed types;
//! decrypt-only under `legacy_decrypt`).
//!
//! Each test states the claim it attacks. A test that fails is a broken claim; see
//! `evidence/governed-embeddings/redteam-b61b0f24.md` in the private repo.

use aikoql_kernel::knowledge::governance::{
    is_governed_type, policy_koid, DecisionInput, Publication, Published, DECISION_TYPE,
};
use aikoql_kernel::knowledge::ontology::ONTOLOGY_TYPE;
use aikoql_kernel::security::crypto::{Aes256Gcm, Crypto};
use aikoql_kernel::security::envelope::Envelope;
use aikoql_kernel::security::field_crypto::{EncryptionPolicy, FieldCrypto};
use aikoql_kernel::security::kms::LocalKms;
use aikoql_kernel::storage::store::{MemoryEngine, StorageEngine};
use aikoql_kernel::*;
use std::collections::BTreeMap;
use std::sync::Arc;

struct Db {
    store: Arc<MemoryEngine>,
    key: String,
}

impl Db {
    fn new(label: &str) -> Db {
        let key = std::env::temp_dir()
            .join(format!(
                "aikoql-redteam-{label}-{}-{}.key",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ))
            .to_string_lossy()
            .into_owned();
        Db {
            store: Arc::new(MemoryEngine::new()),
            key,
        }
    }

    /// Open the kernel on this store with field encryption, as the server does after a restart.
    fn open(&self) -> Kernel {
        self.open_with_crypto().0
    }

    /// The kernel and a `FieldCrypto` over the same envelope (the DEK generations it loaded).
    fn open_with_crypto(&self) -> (Kernel, FieldCrypto) {
        let crypto = Arc::new(Crypto::new(Box::new(Aes256Gcm::new())));
        let kms = LocalKms::new(&self.key);
        let envelope = Arc::new(Envelope::init(&kms, "pw", crypto.clone()).unwrap());
        let store: Arc<dyn StorageEngine> = self.store.clone();
        let k = Kernel::open(store, Arc::new(ManualClock::new(10_000)), 0xA9C9)
            .unwrap()
            .with_field_encryption(crypto.clone(), envelope.clone())
            .unwrap();
        (k, FieldCrypto::new(crypto, envelope))
    }

    /// The v0.5.2 shape: an ordinary policy on the governed type, plain writes allowed.
    fn legacy(&self, ty: &str, fields: &[&str]) -> Kernel {
        let k = self.open();
        k.set_pre_governance_policy(ty, EncryptionPolicy::new(fields.iter().copied()));
        k.set_pre_governance_policy("Secret", EncryptionPolicy::new(["pin"]));
        k.with_ungoverned_ontology_writes(true)
    }

    /// The upgraded server: ordinary policies only, decrypt-only for the governed type.
    fn upgraded(&self, legacy: &[(&str, &[&str])]) -> Kernel {
        let k = self.open();
        k.set_encryption_policy("Secret", EncryptionPolicy::new(["pin"]))
            .unwrap();
        for (ty, fields) in legacy {
            k.set_legacy_decrypt_policy(ty, EncryptionPolicy::new(fields.iter().copied()))
                .unwrap();
        }
        k
    }
}

impl Drop for Db {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.key);
    }
}

fn who(name: &str, roles: &[&str], tenant: Option<&str>) -> Subject {
    let s = Subject::with_roles(name, roles);
    match tenant {
        Some(t) => s.in_tenant(t),
        None => s,
    }
}

fn ctx_of(s: Subject) -> KnowledgeContext {
    let mut c = KnowledgeContext::new(s.clone());
    c.tenant = s.tenant.clone();
    c
}

fn def(ns: &str) -> OntologyDef {
    let mut d = OntologyDef {
        namespace: ns.into(),
        version: "7".into(),
        ..Default::default()
    };
    d.classes.insert(
        "Thing".into(),
        ClassDef {
            name: "Thing".into(),
            ..Default::default()
        },
    );
    d
}

fn meta(ty: &str, tenant: Option<&str>) -> Metadata {
    Metadata {
        type_name: ty.into(),
        tenant: tenant.map(String::from),
        schema_version: 1,
        tags: vec![],
    }
}

/// v0.5.2 `remember` of an object of a (now) governed type, written through `ctx`.
fn legacy_put(
    k: &Kernel,
    ctx: KnowledgeContext,
    ty: &str,
    tenant: Option<&str>,
    props: PropertyMap,
) -> Remembered {
    let mut req = RememberRequest::create(ctx, meta(ty, tenant));
    req.properties = props;
    k.remember(req).expect("the legacy write")
}

fn legacy_ontology(k: &Kernel, tenant: Option<&str>, ns: &str) -> Remembered {
    let r = legacy_put(
        k,
        ctx_of(who("alice", &["admin"], tenant)),
        ONTOLOGY_TYPE,
        tenant,
        def(ns).to_property_map(),
    );
    let raw = k.raw_object_at(&r.koid, r.commit_ts).unwrap().unwrap();
    assert!(
        matches!(raw.properties.get("version"), Some(Value::Bytes(_))),
        "setup: the legacy ontology holds ciphertext at rest"
    );
    r
}

fn put_secret(k: &Kernel, tenant: Option<&str>, pin: &str) -> KOID {
    let mut req = RememberRequest::create(
        ctx_of(who("alice", &["admin"], tenant)),
        meta("Secret", tenant),
    );
    req.properties.insert("pin".into(), Value::Text(pin.into()));
    k.remember(req).expect("secret").koid
}

fn publication(
    subject: Subject,
    koid: Option<KOID>,
    expected: u64,
    props: PropertyMap,
) -> Publication {
    let tenant = subject.tenant.clone();
    Publication {
        context: ctx_of(subject),
        koid,
        expected_version: expected,
        metadata: meta(ONTOLOGY_TYPE, tenant.as_deref()),
        properties: props,
        security: None,
        note: None,
        decision: DecisionInput {
            kind: "publish".into(),
            policy: "direct".into(),
            policy_version: 1,
            rationale: None,
            evidence: vec![],
            evidence_versions: BTreeMap::new(),
            expected_policy_generation: None,
            proposal: None,
        },
        dependents: vec![],
        dependents_truncated: false,
        rolled_back_from: None,
        idempotency_key: None,
    }
}

fn publish(k: &Kernel, tenant: Option<&str>, ns: &str) -> Published {
    k.publish_ontology(publication(
        who("ed", &["admin"], tenant),
        None,
        0,
        def(ns).to_property_map(),
    ))
    .expect("published")
}

fn head_version(k: &Kernel, koid: &KOID) -> u64 {
    k.scan_heads()
        .unwrap()
        .into_iter()
        .find(|(id, ..)| id == koid)
        .map(|(_, v, ..)| v)
        .expect("a head")
}

// ---------------------------------------------------------------------------------------------
// Class 1 (forgery) / 5 (bounded): a value nothing validated blocks key rotation
// ---------------------------------------------------------------------------------------------

/// Claim: "roll-deks refuses while governed ciphertext remains" — i.e. only *legacy field
/// ciphertext* blocks the roll, and `migrate-governed` clears it.
///
/// Attack: a tenant's editor publishes an ontology (the normal, governed write path) carrying a
/// top-level `Bytes` value whose first byte is 0x01. Nothing was encrypted; the detector only looks
/// at the first byte. The roll then refuses for the WHOLE database (every tenant), and the
/// migration cannot clear it (it does not decrypt), so DEK rotation is blocked for good.
#[test]
fn rt01_a_published_bytes_value_does_not_block_the_dek_roll() {
    let db = Db::new("rt01");
    let k = db.upgraded(&[(ONTOLOGY_TYPE, &["version"])]);
    put_secret(&k, Some("victim"), "1234");
    let mut props = def("evil").to_property_map();
    props.insert(
        "attachment".into(),
        Value::Bytes(vec![0x01, 0xde, 0xad, 0xbe, 0xef]),
    );
    let published = k.publish_ontology(publication(
        who("mallory", &["editor"], Some("evil")),
        None,
        0,
        props,
    ));
    let Ok(p) = published else {
        // publication refused the value: the forgery is not reachable this way
        eprintln!("publication refused a Bytes property: {published:?}");
        return;
    };
    assert!(
        k.governed_ciphertext().unwrap().is_empty(),
        "a plaintext publication by tenant `evil` counts as legacy governed ciphertext: {:?} \
         (ontology {})",
        k.governed_ciphertext().unwrap(),
        p.koid.to_hex()
    );
}

/// Same attack, end to end: roll refused, migration refused, so the database can never roll.
#[test]
fn rt02_a_published_bytes_value_leaves_the_roll_reachable_after_migration() {
    let db = Db::new("rt02");
    let k = db.upgraded(&[(ONTOLOGY_TYPE, &["version"])]);
    put_secret(&k, Some("victim"), "1234");
    let mut props = def("evil").to_property_map();
    props.insert("attachment".into(), Value::Bytes(vec![0x01; 40]));
    if k.publish_ontology(publication(
        who("mallory", &["editor"], Some("evil")),
        None,
        0,
        props,
    ))
    .is_err()
    {
        return;
    }
    let migrated = k.migrate_governed_ciphertext();
    let rolled = k.roll_field_deks();
    assert!(
        rolled.is_ok(),
        "one tenant's published value blocks the DEK roll of every tenant: migrate = {migrated:?}, \
         roll = {rolled:?}"
    );
}

/// Same detector, through a tenant admin's governance policy deploy: the definition is a `Value`
/// nothing restricts to non-`Bytes`. If it lands as a top-level property starting 0x01, the roll
/// refuses and the migration refuses with "is not an ontology": no workaround at all.
#[test]
fn rt15_a_governance_policy_bytes_definition_does_not_block_the_dek_roll() {
    let db = Db::new("rt15");
    let k = db.upgraded(&[(ONTOLOGY_TYPE, &["version"])]);
    put_secret(&k, Some("victim"), "1234");
    let admin = who("root", &["admin"], Some("evil"));
    let deployed = k.deploy_governance_policy(&admin, "blob", Value::Bytes(vec![0x01; 40]));
    let Ok(_) = deployed else {
        eprintln!("the deploy refused a Bytes definition: {deployed:?}");
        return;
    };
    let migrated = k.migrate_governed_ciphertext();
    let rolled = k.roll_field_deks();
    assert!(
        rolled.is_ok(),
        "a tenant admin's policy deploy blocks every tenant's DEK roll: migrate = {migrated:?}, \
         roll = {rolled:?}"
    );
}

// ---------------------------------------------------------------------------------------------
// Class 4 (upgrade and restart)
// ---------------------------------------------------------------------------------------------

/// Claim: the upgrade path (legacy_decrypt -> migrate-governed -> roll-deks) works for data the
/// previous release persisted. Attack: v0.5.2 let any type name be remembered, including the
/// now-governed `aikoql:decision`, and applied a configured field policy to it. After the upgrade
/// the config accepts `legacy_decrypt` for that type, but the migration refuses anything that is
/// not an ontology, and the roll refuses while it remains: no path forward.
#[test]
fn rt03_a_legacy_encrypted_decision_has_an_upgrade_path() {
    let db = Db::new("rt03");
    let legacy = db.legacy(DECISION_TYPE, &["rationale"]);
    let mut props = PropertyMap::new();
    props.insert("rationale".into(), Value::Text("approved in 2025".into()));
    legacy_put(
        &legacy,
        ctx_of(who("alice", &["admin"], None)),
        DECISION_TYPE,
        None,
        props,
    );
    put_secret(&legacy, None, "1234");
    drop(legacy);

    let k = db.upgraded(&[(DECISION_TYPE, &["rationale"])]);
    let migrated = k.migrate_governed_ciphertext();
    let rolled = k.roll_field_deks();
    assert!(
        rolled.is_ok(),
        "no upgrade path for a legacy encrypted {DECISION_TYPE}: migrate = {migrated:?}, roll = \
         {rolled:?}"
    );
}

/// Attack: in v0.5.2 `remember` encrypted with the *caller's* context tenant, independent of the
/// record's `metadata.tenant`; the new decrypt-only read and the migration decrypt with the
/// *record's* tenant. An unscoped admin who stored a tenant's ontology (context tenant None ->
/// "default" DEK, metadata.tenant "acme") gets a record nothing can migrate.
#[test]
fn rt04_a_legacy_ontology_written_by_an_unscoped_admin_for_a_tenant_migrates() {
    let db = Db::new("rt04");
    let legacy = db.legacy(ONTOLOGY_TYPE, &["version"]);
    let mut ctx = KnowledgeContext::new(who("root", &["admin"], None));
    ctx.tenant = None;
    let mut req = RememberRequest::create(ctx, meta(ONTOLOGY_TYPE, Some("acme")));
    req.properties = def("acme-shop").to_property_map();
    let Ok(r) = legacy.remember(req) else {
        eprintln!("this kernel refuses a write whose context and metadata tenants differ");
        return;
    };
    let raw = legacy.raw_object_at(&r.koid, r.commit_ts).unwrap().unwrap();
    if !matches!(raw.properties.get("version"), Some(Value::Bytes(_))) {
        return;
    }
    put_secret(&legacy, None, "1234");
    drop(legacy);

    let k = db.upgraded(&[(ONTOLOGY_TYPE, &["version"])]);
    let migrated = k.migrate_governed_ciphertext();
    assert!(
        migrated.is_ok(),
        "a legacy ontology encrypted under the writer's tenant cannot migrate: {migrated:?}"
    );
    k.roll_field_deks().expect("the roll after the migration");
}

/// Claim: migrate twice is idempotent; roll afterwards; restart; the migrated ontology reads as
/// plaintext by id and the active record points at it. Regression (expected to pass).
#[test]
fn rt05_migrate_twice_roll_restart_read() {
    let db = Db::new("rt05");
    let legacy = db.legacy(ONTOLOGY_TYPE, &["version"]);
    let ont = legacy_ontology(&legacy, None, "shop");
    let secret = put_secret(&legacy, None, "1234");
    drop(legacy);

    let k = db.upgraded(&[(ONTOLOGY_TYPE, &["version"])]);
    let roll = k.roll_field_deks();
    assert!(roll.is_err(), "the roll refuses before the migration");
    let msg = roll.unwrap_err().to_string();
    assert!(msg.contains("migrate-governed"), "{msg}");
    assert_eq!(k.migrate_governed_ciphertext().unwrap(), 1);
    let v = head_version(&k, &ont.koid);
    assert_eq!(
        k.migrate_governed_ciphertext().unwrap(),
        0,
        "a re-run moves nothing"
    );
    assert_eq!(head_version(&k, &ont.koid), v);
    k.roll_field_deks().expect("the roll after the migration");
    drop(k);

    let k = db.upgraded(&[(ONTOLOGY_TYPE, &["version"])]);
    let admin = who("alice", &["admin"], None);
    let got = k.get(admin.clone(), &ont.koid).unwrap();
    assert_eq!(
        got.properties.get("version"),
        Some(&Value::Text("7".into()))
    );
    assert_eq!(
        k.get(admin.clone(), &secret).unwrap().properties.get("pin"),
        Some(&Value::Text("1234".into()))
    );
    // the head at rest is plaintext
    let raw = k
        .raw_object_at(&ont.koid, k.snapshot_now())
        .unwrap()
        .unwrap();
    assert_eq!(
        raw.properties.get("version"),
        Some(&Value::Text("7".into()))
    );
    // without legacy_decrypt (a config that dropped it after the migration) the head still reads
    drop(k);
    let k = db.upgraded(&[]);
    assert_eq!(
        k.get(admin, &ont.koid).unwrap().properties.get("version"),
        Some(&Value::Text("7".into()))
    );
}

/// Claim: the migration republishes each tenant's ontology in its own tenant; another tenant
/// does not see it. Regression.
#[test]
fn rt06_migrated_tenant_ontologies_stay_in_their_tenant() {
    let db = Db::new("rt06");
    let legacy = db.legacy(ONTOLOGY_TYPE, &["version"]);
    let a = legacy_ontology(&legacy, Some("acme"), "acme-shop");
    let b = legacy_ontology(&legacy, Some("beta"), "beta-shop");
    drop(legacy);
    let k = db.upgraded(&[(ONTOLOGY_TYPE, &["version"])]);
    assert_eq!(k.migrate_governed_ciphertext().unwrap(), 2);
    let acme = who("u", &["admin"], Some("acme"));
    let beta = who("u", &["admin"], Some("beta"));
    assert_eq!(
        k.get(acme.clone(), &a.koid)
            .unwrap()
            .properties
            .get("version"),
        Some(&Value::Text("7".into()))
    );
    assert!(matches!(
        k.get(beta.clone(), &a.koid),
        Err(KError::NotFound(_))
    ));
    assert!(matches!(k.get(acme, &b.koid), Err(KError::NotFound(_))));
    for ty in k.list_types().unwrap() {
        if !is_governed_type(&ty) {
            continue;
        }
        for ko in k.scan_by_type(&beta, &ty).unwrap() {
            assert_ne!(ko.metadata.tenant.as_deref(), Some("acme"), "{ty} leaked");
        }
    }
}

/// Claim: a legacy ontology forgotten before the upgrade is left as it is by the migration; the
/// roll proceeds; "its fields stay readable under the key generation the roll keeps", and earlier
/// versions of a migrated ontology "stay recoverable". Attack: after migrate, roll and a restart,
/// actually decrypt the tombstoned ontology's ciphertext and v1 of a migrated ontology, under the
/// record's tenant, with the DEK generations the reopened kernel loaded.
#[test]
fn rt07_forgotten_and_superseded_legacy_ciphertext_stays_recoverable_after_roll_restart() {
    let db = Db::new("rt07");
    let legacy = db.legacy(ONTOLOGY_TYPE, &["version"]);
    let gone = legacy_ontology(&legacy, Some("acme"), "gone");
    let kept = legacy_ontology(&legacy, Some("acme"), "kept");
    let admin = who("alice", &["admin"], Some("acme"));
    legacy
        .forget(
            ctx_of(admin.clone()),
            &gone.koid,
            ForgetMode::Tombstone,
            None,
            None,
        )
        .expect("v0.5.2 could forget an ontology");
    put_secret(&legacy, Some("acme"), "1234");
    drop(legacy);

    let k = db.upgraded(&[(ONTOLOGY_TYPE, &["version"])]);
    let v = head_version(&k, &gone.koid);
    assert_eq!(
        k.migrate_governed_ciphertext().unwrap(),
        1,
        "only the live one migrates"
    );
    assert_eq!(
        head_version(&k, &gone.koid),
        v,
        "the tombstone was re-versioned"
    );
    k.roll_field_deks()
        .expect("only a tombstone holds ciphertext now");
    assert_eq!(
        head_version(&k, &gone.koid),
        v,
        "the roll re-versioned a tombstone"
    );
    drop(k);

    let (k, fc) = db.open_with_crypto();
    let policy = EncryptionPolicy::new(["version"]);
    for (label, koid, ts) in [
        ("the forgotten ontology", gone.koid, gone.commit_ts),
        ("v1 of the migrated ontology", kept.koid, kept.commit_ts),
    ] {
        let mut props = k
            .raw_object_at(&koid, ts)
            .unwrap()
            .expect("the legacy version")
            .properties;
        assert!(
            matches!(props.get("version"), Some(Value::Bytes(_))),
            "{label}: setup"
        );
        let n = fc.decrypt_fields("acme", ONTOLOGY_TYPE, &mut props, &policy);
        assert!(
            matches!(n, Ok(1)) && props.get("version") == Some(&Value::Text("7".into())),
            "{label} is not recoverable after migrate + roll + restart: {n:?} {:?}",
            props.get("version")
        );
    }
}

// ---------------------------------------------------------------------------------------------
// Class 2 (enforcement layer)
// ---------------------------------------------------------------------------------------------

/// Claim: "Loading [encryption.policies] that names a governed type is refused." The refusal is in
/// the config loader only. Attack: the kernel's own `set_encryption_policy` accepts a governed
/// type, and with it the DEK roll's walk re-versions a forgotten legacy ontology (the governed-
/// ciphertext guard skips tombstones; the walk does not). Below the claimed layer, so this is a
/// defence-in-depth finding.
#[test]
fn rt08_the_kernel_refuses_or_ignores_a_policy_on_a_governed_type() {
    let db = Db::new("rt08");
    let legacy = db.legacy(ONTOLOGY_TYPE, &["version"]);
    let ont = legacy_ontology(&legacy, None, "gone");
    legacy
        .forget(
            ctx_of(who("alice", &["admin"], None)),
            &ont.koid,
            ForgetMode::Tombstone,
            None,
            None,
        )
        .unwrap();
    put_secret(&legacy, None, "1234");
    drop(legacy);
    // a kernel embedder installs the policy the loader refuses
    let k = db.upgraded(&[]);
    assert!(
        k.set_encryption_policy(ONTOLOGY_TYPE, EncryptionPolicy::new(["version"]))
            .is_err(),
        "the kernel refuses a policy on a governed type"
    );
    // and were one installed anyway, the walk still leaves the governed tombstone alone
    k.set_pre_governance_policy(ONTOLOGY_TYPE, EncryptionPolicy::new(["version"]));
    let v = head_version(&k, &ont.koid);
    let rolled = k.roll_field_deks();
    assert_eq!(
        head_version(&k, &ont.koid),
        v,
        "the DEK roll versioned a governed record (roll = {rolled:?})"
    );
}

/// Claim: governed records carry no field encryption — publication never encrypts, even when a
/// kernel policy names the type. Regression.
#[test]
fn rt09_publication_never_encrypts_even_with_a_kernel_policy() {
    let db = Db::new("rt09");
    let k = db.upgraded(&[(ONTOLOGY_TYPE, &["version"])]);
    k.set_pre_governance_policy(ONTOLOGY_TYPE, EncryptionPolicy::new(["version"]));
    let p = publish(&k, Some("acme"), "shop");
    let raw = k.raw_object_at(&p.koid, k.snapshot_now()).unwrap().unwrap();
    assert_eq!(
        raw.properties.get("version"),
        Some(&Value::Text("7".into()))
    );
    assert!(k.governed_ciphertext().unwrap().is_empty());
}

// ---------------------------------------------------------------------------------------------
// Enrichment, consolidation, decay
// ---------------------------------------------------------------------------------------------

fn sem() -> SemanticBlock {
    SemanticBlock {
        embedding_model: Some("m".into()),
        embedding: Some(vec![0.1, 0.2]),
        confidence: None,
        source: None,
        summary: None,
    }
}

/// Claim: attach_semantic and refresh_salience are refused on every governed record (ONT-GOV-009),
/// for any caller including an admin, also on a legacy ontology stored by a plain write, and a
/// caller outside the tenant gets NotFound. Regression.
#[test]
fn rt10_enrichment_is_refused_on_every_governed_record() {
    let db = Db::new("rt10");
    let legacy = db.legacy(ONTOLOGY_TYPE, &["version"]);
    let old = legacy_ontology(&legacy, Some("acme"), "old");
    drop(legacy);
    let k = db.upgraded(&[(ONTOLOGY_TYPE, &["version"])]);
    let p = publish(&k, Some("acme"), "shop");
    let admin = who("root", &["admin"], Some("acme"));
    k.deploy_governance_policy(&admin, "two-person", Value::Text("2".into()))
        .expect("policy deployed");
    let ids = [
        old.koid,
        p.koid,
        p.impact,
        p.decision,
        p.active,
        policy_koid(Some("acme"), "two-person"),
    ];
    for id in ids {
        let v = head_version(&k, &id);
        let e = k
            .attach_semantic(ctx_of(admin.clone()), id, sem(), None)
            .expect_err("attach on a governed record");
        assert!(e.to_string().contains("ONT-GOV-009"), "{e}");
        let e = k
            .refresh_salience(ctx_of(admin.clone()), &id, 5, 1)
            .expect_err("salience on a governed record");
        assert!(e.to_string().contains("ONT-GOV-009"), "{e}");
        let foreign = who("root", &["admin"], Some("other"));
        assert!(matches!(
            k.attach_semantic(ctx_of(foreign.clone()), id, sem(), None),
            Err(KError::NotFound(_))
        ));
        assert!(matches!(
            k.refresh_salience(ctx_of(foreign), &id, 5, 1),
            Err(KError::NotFound(_))
        ));
        assert_eq!(head_version(&k, &id), v);
    }
}

/// Claim: consolidation never merges a governed record; the kernel refuses a merge of two
/// governed records outright. Regression.
#[test]
fn rt11_no_merge_of_governed_records() {
    let db = Db::new("rt11");
    let k = db.upgraded(&[]);
    let a = publish(&k, None, "shop");
    let b = publish(&k, None, "shop2");
    let admin = who("root", &["admin"], None);
    let mut req = MergeRequest::new(ctx_of(admin.clone()), ONTOLOGY_TYPE, vec![a.koid, b.koid]);
    req.strategy = MergeStrategy::NewestWins;
    assert!(k.merge(req).is_err(), "a merge of two ontologies");
    let mut req = MergeRequest::new(
        ctx_of(admin.clone()),
        DECISION_TYPE,
        vec![a.decision, b.decision],
    );
    req.strategy = MergeStrategy::NewestWins;
    assert!(k.merge(req).is_err(), "a merge of two decisions");
    let merged = aikoql_scheduler::consolidate(&k, &admin, 0.0).unwrap();
    for id in [a.koid, a.impact, a.decision, a.active, b.koid, b.decision] {
        assert_eq!(
            head_version(&k, &id),
            1,
            "consolidation versioned {}",
            id.to_hex()
        );
        assert!(!merged.contains(&id));
    }
}

/// Claim: decay skips an access count whose record is gone or denied, and still decays the rest
/// of the batch; a governed record is never versioned. Attack: one batch with counts for a
/// deleted object, an erased object, an id never stored, another tenant's object, a governed
/// record, a legacy ontology whose ciphertext no policy names, and an ordinary memory.
#[test]
fn rt12_decay_batch_with_hostile_counts_still_refreshes_the_ordinary_memory() {
    let db = Db::new("rt12");
    let legacy = db.legacy(ONTOLOGY_TYPE, &["version"]);
    let old = legacy_ontology(&legacy, None, "old");
    drop(legacy);
    // no legacy_decrypt: the old ontology's field does not decrypt
    let k = db.upgraded(&[]);
    let job = who("consolidation", &["admin"], None);
    let mk = |tenant: Option<&str>, ty: &str| {
        let mut req =
            RememberRequest::create(ctx_of(who("alice", &["admin"], tenant)), meta(ty, tenant));
        req.properties
            .insert("body".into(), Value::Text(format!("{ty} {tenant:?}")));
        k.remember(req).unwrap()
    };
    let deleted = mk(None, "Note");
    let erased = mk(None, "Note");
    let foreign = mk(Some("acme"), "Note");
    let memory = mk(None, "Note");
    // a record whose ACL denies the job's principal every read and write
    let mut req =
        RememberRequest::create(ctx_of(who("alice", &["admin"], None)), meta("Note", None));
    req.properties
        .insert("body".into(), Value::Text("denied".into()));
    req.security = Some(SecurityDescriptor {
        owner: "alice".into(),
        acl: vec![
            AclEntry {
                principal: "consolidation".into(),
                action: Action::Write,
                effect: Effect::Deny,
            },
            AclEntry {
                principal: "consolidation".into(),
                action: Action::Read,
                effect: Effect::Deny,
            },
        ],
        classification: None,
    });
    let denied = k.remember(req).unwrap();
    k.forget(
        ctx_of(job.clone()),
        &deleted.koid,
        ForgetMode::Tombstone,
        None,
        None,
    )
    .unwrap();
    k.forget(
        ctx_of(job.clone()),
        &erased.koid,
        ForgetMode::Erase,
        None,
        None,
    )
    .unwrap();
    let p = publish(&k, None, "shop");
    let never = KOID::from_bytes([7u8; aikoql_kernel::knowledge::kom::KOID_LEN]);
    k.record_access(&[
        deleted.koid,
        erased.koid,
        never,
        foreign.koid,
        denied.koid,
        p.koid,
        p.active,
        old.koid,
        memory.koid,
    ]);
    let before = head_version(&k, &memory.koid);
    let out = aikoql_scheduler::decay(&k, &job, 1, 0.0);
    assert!(out.is_ok(), "decay ended the pass: {out:?}");
    for id in [p.koid, p.active, old.koid] {
        assert_eq!(head_version(&k, &id), 1, "decay versioned {}", id.to_hex());
    }
    let after = head_version(&k, &memory.koid);
    assert!(
        after > before,
        "the ordinary memory after the hostile counts was not refreshed ({before} -> {after}); \
         {out:?}"
    );
}

// ---------------------------------------------------------------------------------------------
// Class 6 (signals): errors
// ---------------------------------------------------------------------------------------------

/// Claim: refusals name the record and the command, never ciphertext or key material. Attack: a
/// legacy ontology whose ciphertext does not decrypt (wrong field in legacy_decrypt) and a roll
/// refusal; neither error carries the ciphertext bytes or a key id.
#[test]
fn rt13_refusals_leak_no_ciphertext_or_key_ids() {
    let db = Db::new("rt13");
    let legacy = db.legacy(ONTOLOGY_TYPE, &["version", "namespace"]);
    let ont = legacy_ontology(&legacy, Some("acme"), "secret-namespace-xyz");
    drop(legacy);
    let raw = {
        let k = db.open();
        k.raw_object_at(&ont.koid, k.snapshot_now())
            .unwrap()
            .unwrap()
    };
    let Some(Value::Bytes(ct)) = raw.properties.get("version") else {
        panic!("setup")
    };
    let ct_hex: String = ct.iter().map(|b| format!("{b:02x}")).collect();
    let k = db.upgraded(&[(ONTOLOGY_TYPE, &["version"])]);
    let errs = [
        k.roll_field_deks().expect_err("roll refused").to_string(),
        k.migrate_governed_ciphertext()
            .expect_err("namespace is not named")
            .to_string(),
    ];
    for e in errs {
        assert!(!e.contains(&ct_hex[..24]), "ciphertext in: {e}");
        assert!(!e.contains("tenant-dek"), "key id in: {e}");
        assert!(!e.contains("acme"), "tenant id in: {e}");
        assert!(!e.contains("secret-namespace-xyz"), "plaintext in: {e}");
    }
}

/// Claim: decrypt-only never writes ciphertext. Attack: every governed write path with
/// legacy_decrypt installed (publication, certification-free policy deploy, migration) leaves
/// plaintext at rest, and `remember` of a governed type is refused. Regression.
#[test]
fn rt14_legacy_decrypt_never_encrypts_on_any_write_path() {
    let db = Db::new("rt14");
    let k = db.upgraded(&[
        (ONTOLOGY_TYPE, &["version", "namespace"]),
        (DECISION_TYPE, &["rationale"]),
    ]);
    let p = publish(&k, Some("acme"), "shop");
    let next = k
        .publish_ontology(publication(
            who("ed", &["admin"], Some("acme")),
            Some(p.koid),
            p.version,
            def("shop").to_property_map(),
        ))
        .expect("republish");
    for id in [p.koid, next.decision] {
        let raw = k.raw_object_at(&id, k.snapshot_now()).unwrap().unwrap();
        assert!(
            !raw.properties
                .values()
                .any(|v| matches!(v, Value::Bytes(b) if b.first() == Some(&0x01))),
            "ciphertext written on {}",
            id.to_hex()
        );
    }
    let mut req = RememberRequest::create(
        ctx_of(who("ed", &["admin"], Some("acme"))),
        meta(ONTOLOGY_TYPE, Some("acme")),
    );
    req.properties = def("x").to_property_map();
    assert!(k.remember(req).is_err(), "remember of a governed type");
}
