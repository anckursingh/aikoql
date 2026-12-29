//! Subcommand runners (PRR-7) + the ImportSink commit path (connector TDD
//! items 2+). The old runners used constant idempotency keys and warned
//! through commit failures — a failed row still exited 0 and a changed row
//! could never update (remember replays the original commit on a key hit).

use crate::{
    engine, fnv1a64, ExtensionMap, ForgetMode, HashMap, HashSet, KResult, Kernel, KnowledgeContext,
    KnowledgeObject, Lifecycle, LifecycleState, Metadata, Origin, ReferentialPolicy,
    RelationshipRef, RememberRequest, SecurityDescriptor, Subject, Value, KOID,
};
use aikoql_kernel::KError;
/// Fresh default for `--run-id`: unique per invocation. Deliberately
/// non-cryptographic — the key only scopes idempotency within one database.
pub(crate) fn fresh_run_id() -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("{}-{}", std::process::id(), nanos)
}

/// Mask credentials in a URI for printing: everything between "://" and the
/// first "@" becomes "***" (mongodb://user:pass@host → mongodb://***@host).
fn redact_uri(uri: &str) -> String {
    match (uri.find("://"), uri.find('@')) {
        (Some(s), Some(a)) if a > s => format!("{}***{}", &uri[..s + 3], &uri[a..]),
        _ => uri.to_string(),
    }
}

/// Replace every occurrence of each secret with [REDACTED], longest first so
/// overlapping secrets mask fully. Full-substring matching (CON-006): a
/// provider error echoing the URI loses its credential part even when the
/// whole URI isn't a listed secret.
fn redact_secrets(msg: &str, secrets: &[String]) -> String {
    let mut out = msg.to_string();
    let mut sorted: Vec<&String> = secrets.iter().filter(|s| !s.is_empty()).collect();
    sorted.sort_by_key(|s| std::cmp::Reverse(s.len()));
    for s in sorted {
        out = out.replace(s.as_str(), "[REDACTED]");
    }
    out
}

/// Per-run commit path for connector imports.
///
/// Idempotency keys include `run_id`: a fresh run (default `--run-id`) may
/// update existing KOs, while retrying the same `--run-id` replays the
/// original commits cleanly. Identical heads are skipped before `remember`
/// so unchanged re-imports churn no versions. `secrets` (conn strings,
/// passwords) are scrubbed from every failure message before it is printed
/// or stored.
pub(crate) struct ImportSink<'k> {
    kernel: &'k Kernel,
    run_id: String,
    subject: Subject,
    secrets: Vec<String>,
    /// Held only by a connector importer's sink (`ImportSink::importer`): its writes may set
    /// provenance tags. Any other sink's write is an ordinary one, refused if it adds them.
    grant: Option<aikoql_kernel::ImportGrant>,
    /// Rows refused because their id holds an object this import did not write (see `put`).
    held: std::sync::Mutex<Vec<KOID>>,
}

impl<'k> ImportSink<'k> {
    pub(crate) fn new(
        kernel: &'k Kernel,
        run_id: String,
        subject: Subject,
        secrets: Vec<String>,
    ) -> Self {
        ImportSink {
            kernel,
            run_id,
            subject,
            secrets,
            grant: None,
            held: Default::default(),
        }
    }

    /// A connector importer's sink: the CLI imports here and the configured-source import.
    /// `scripts/check-governance-bypass.sh` allow-lists its callers.
    pub(crate) fn importer(
        kernel: &'k Kernel,
        run_id: String,
        subject: Subject,
        secrets: Vec<String>,
    ) -> Self {
        ImportSink {
            grant: Some(aikoql_kernel::ImportGrant::for_importer()),
            ..Self::new(kernel, run_id, subject, secrets)
        }
    }

    /// Commit one imported KO. `Ok(false)` = head already identical (skipped), or the row is
    /// held (`held`). Other errors are loud on purpose — a failed put means a failed run.
    ///
    /// Import ids are computed from the source, so another writer may hold one first. The
    /// importer never writes over an object it did not import (the kernel refuses it): that row is
    /// refused alone, printed and listed in `held`, and the run goes on.
    pub(crate) fn put(&self, ko: KnowledgeObject, source: &str, note: &str) -> KResult<bool> {
        let ctx = KnowledgeContext::from(self.subject.clone());
        let head = self.kernel.get(ctx, &ko.koid).ok();
        let provenance = ko
            .metadata
            .tags
            .iter()
            .any(|t| aikoql_kernel::knowledge::system_columns::is_provenance_tag(t));
        let importing = self.grant.is_some() && provenance;
        let hold = |koid: KOID| {
            eprintln!(
                "  Warning: row {koid} not imported: {}",
                aikoql_kernel::knowledge::system_columns::IMPORT_TARGET_REFUSED
            );
            self.held.lock().unwrap().push(koid);
            Ok(false)
        };
        if importing
            && head
                .as_ref()
                .is_some_and(|h| !h.metadata.tags.iter().any(|t| t == "imported"))
        {
            return hold(ko.koid);
        }
        if let Some(h) = &head {
            // compares properties, relationships, and policy-relevant security fields
            // (acl, classification) so classification/ACL changes land on re-import.
            if h.properties == ko.properties
                && h.relationships == ko.relationships
                && h.security.acl == ko.security.acl
                && h.security.classification == ko.security.classification
            {
                return Ok(false);
            }
        }
        let expected_version = Some(head.map(|h| h.version).unwrap_or(0));
        let idem = format!(
            "{source}-{}-{}-{}",
            self.run_id,
            ko.metadata.type_name,
            ko.koid.to_hex()
        );
        let req = RememberRequest {
            context: self.subject.clone().into(),
            koid: Some(ko.koid),
            expected_version,
            idempotency_key: Some(idem),
            metadata: ko.metadata,
            properties: ko.properties,
            semantic: None,
            relationships: ko.relationships,
            security: Some(ko.security),
            extensions: ko.extensions,
            origin: Origin::Human,
            note: Some(note.into()),
            referential_policy: ReferentialPolicy::Permissive,
        };
        let written = match &self.grant {
            Some(grant) if provenance => self.kernel.remember_imported(req, grant),
            _ => self.kernel.remember(req),
        };
        match written {
            Ok(_) => Ok(true),
            // the kernel's answer for an id held by an object the importer cannot see (one it can
            // see is held above); any other refusal, at a free id too, fails the put
            Err(KError::InvalidObject(m))
                if importing
                    && m == aikoql_kernel::knowledge::system_columns::IMPORT_TARGET_REFUSED =>
            {
                hold(ko.koid)
            }
            Err(e) => Err(e),
        }
    }

    /// Commit a batch of imported KOs using bounded atomic WAL batches (one fsync
    /// per chunk instead of one per row). Returns `(wrote, same_or_held)`.
    ///
    /// Enforces both row (`256`) and encoded-byte (`2 MiB`) limits, preserves per-row
    /// `idempotency_key` records in the same atomic batch, and never replays on
    /// storage/WAL errors (`KError::Store` propagates immediately).
    pub(crate) fn put_batch(
        &self,
        items: Vec<KnowledgeObject>,
        source: &str,
        note: &str,
    ) -> KResult<(u64, u64)> {
        const IMPORT_BATCH_MAX_ROWS: usize = 256;
        const IMPORT_BATCH_MAX_BYTES: usize = 2 * 1024 * 1024;
        let is_deterministic_err = |e: &KError| {
            matches!(
                e,
                KError::InvalidObject(_)
                    | KError::InvalidSchema(_)
                    | KError::IdempotencyConflict(_)
                    | KError::VersionConflict { .. }
                    | KError::StaleVersion { .. }
                    | KError::InvalidState { .. }
                    | KError::NotFound(_)
                    | KError::AccessDenied { .. }
                    | KError::PropertyDenied { .. }
            )
        };
        fn value_bytes(v: &aikoql_kernel::Value) -> usize {
            match v {
                aikoql_kernel::Value::Text(s) => s.len(),
                aikoql_kernel::Value::Bytes(b) => b.len(),
                aikoql_kernel::Value::List(xs) => xs.iter().map(value_bytes).sum::<usize>() + 8,
                aikoql_kernel::Value::Map(m) => {
                    m.iter()
                        .map(|(k, v)| k.len() + value_bytes(v))
                        .sum::<usize>()
                        + 8
                }
                _ => 16,
            }
        }
        let estimate_bytes = |ko: &KnowledgeObject| -> usize {
            ko.metadata.type_name.len()
                + ko.properties
                    .iter()
                    .map(|(k, v)| k.len() + value_bytes(v) + 16)
                    .sum::<usize>()
                + ko.relationships.len() * 64
                + 128
        };

        let Some(grant) = &self.grant else {
            let (mut wrote, mut same) = (0u64, 0u64);
            for ko in items {
                if self.put(ko, source, note)? {
                    wrote += 1;
                } else {
                    same += 1;
                }
            }
            return Ok((wrote, same));
        };

        let (mut wrote, mut same) = (0u64, 0u64);
        let mut pending_kos: Vec<KnowledgeObject> = Vec::with_capacity(IMPORT_BATCH_MAX_ROWS);
        let mut pending_reqs: Vec<RememberRequest> = Vec::with_capacity(IMPORT_BATCH_MAX_ROWS);
        let mut seen_koids: HashSet<KOID> = HashSet::with_capacity(IMPORT_BATCH_MAX_ROWS);
        let mut pending_bytes: usize = 0;

        let flush = |pending_kos: &mut Vec<KnowledgeObject>,
                     pending_reqs: &mut Vec<RememberRequest>,
                     seen_koids: &mut HashSet<KOID>,
                     pending_bytes: &mut usize,
                     wrote: &mut u64,
                     same: &mut u64|
         -> KResult<()> {
            if pending_reqs.is_empty() {
                return Ok(());
            }
            let batch_reqs = std::mem::take(pending_reqs);
            let batch_kos = std::mem::take(pending_kos);
            seen_koids.clear();
            *pending_bytes = 0;
            let count = batch_reqs.len() as u64;
            match self.kernel.remember_imported_batch(batch_reqs, grant) {
                Ok(_) => {
                    *wrote += count;
                    Ok(())
                }
                Err(e) if is_deterministic_err(&e) => {
                    tracing::warn!(error = %e, chunk = count, "deterministic error in import batch; isolating row-by-row");
                    // Only deterministic validation/conflict errors isolate row-by-row;
                    // storage/WAL failures propagate immediately above.
                    for ko in batch_kos {
                        if self.put(ko, source, note)? {
                            *wrote += 1;
                        } else {
                            *same += 1;
                        }
                    }
                    Ok(())
                }
                Err(e) => Err(e),
            }
        };

        for ko in items {
            let ctx = KnowledgeContext::from(self.subject.clone());
            let head = self.kernel.get(ctx, &ko.koid).ok();
            let provenance = ko
                .metadata
                .tags
                .iter()
                .any(|t| aikoql_kernel::knowledge::system_columns::is_provenance_tag(t));
            if !provenance {
                flush(
                    &mut pending_kos,
                    &mut pending_reqs,
                    &mut seen_koids,
                    &mut pending_bytes,
                    &mut wrote,
                    &mut same,
                )?;
                if self.put(ko, source, note)? {
                    wrote += 1;
                } else {
                    same += 1;
                }
                continue;
            }
            if head
                .as_ref()
                .is_some_and(|h| !h.metadata.tags.iter().any(|t| t == "imported"))
            {
                eprintln!(
                    "  Warning: row {} not imported: {}",
                    ko.koid,
                    aikoql_kernel::knowledge::system_columns::IMPORT_TARGET_REFUSED
                );
                self.held.lock().unwrap().push(ko.koid);
                same += 1;
                continue;
            }
            if let Some(h) = &head {
                if h.properties == ko.properties
                    && h.relationships == ko.relationships
                    && h.security.acl == ko.security.acl
                    && h.security.classification == ko.security.classification
                {
                    same += 1;
                    continue;
                }
            }
            let row_bytes = estimate_bytes(&ko);
            if (!pending_reqs.is_empty() && pending_bytes + row_bytes > IMPORT_BATCH_MAX_BYTES)
                || !seen_koids.insert(ko.koid)
            {
                flush(
                    &mut pending_kos,
                    &mut pending_reqs,
                    &mut seen_koids,
                    &mut pending_bytes,
                    &mut wrote,
                    &mut same,
                )?;
                seen_koids.insert(ko.koid);
            }
            let expected_version = Some(head.map(|h| h.version).unwrap_or(0));
            let idem = format!(
                "{source}-{}-{}-{}",
                self.run_id,
                ko.metadata.type_name,
                ko.koid.to_hex()
            );
            let req = RememberRequest {
                context: self.subject.clone().into(),
                koid: Some(ko.koid),
                expected_version,
                idempotency_key: Some(idem),
                metadata: ko.metadata.clone(),
                properties: ko.properties.clone(),
                semantic: None,
                relationships: ko.relationships.clone(),
                security: Some(ko.security.clone()),
                extensions: ko.extensions.clone(),
                origin: Origin::Human,
                note: Some(note.into()),
                referential_policy: ReferentialPolicy::Permissive,
            };
            pending_bytes += row_bytes;
            pending_kos.push(ko);
            pending_reqs.push(req);
            if pending_reqs.len() >= IMPORT_BATCH_MAX_ROWS {
                flush(
                    &mut pending_kos,
                    &mut pending_reqs,
                    &mut seen_koids,
                    &mut pending_bytes,
                    &mut wrote,
                    &mut same,
                )?;
            }
        }
        flush(
            &mut pending_kos,
            &mut pending_reqs,
            &mut seen_koids,
            &mut pending_bytes,
            &mut wrote,
            &mut same,
        )?;
        Ok((wrote, same))
    }

    /// The rows this sink refused because their id holds an object it did not import.
    pub(crate) fn held(&self) -> Vec<KOID> {
        self.held.lock().unwrap().clone()
    }

    /// Tombstone head KOs of `type_name` whose KOIDs the source no longer
    /// contains (CON-001 delete reconcile). Callers must invoke this only on
    /// the all-success path — a partial run must not be mistaken for a full
    /// picture of the source (CON-007).
    pub(crate) fn prune_missing(&self, type_name: &str, present: &HashSet<KOID>) -> KResult<usize> {
        self.prune_missing_where(type_name, present, |_| true)
    }

    /// `prune_missing`, restricted to the objects `mine` accepts (a tenant, a class).
    pub(crate) fn prune_missing_where(
        &self,
        type_name: &str,
        present: &HashSet<KOID>,
        mine: impl Fn(&KnowledgeObject) -> bool,
    ) -> KResult<usize> {
        let mut pruned = 0;
        for ko in self.kernel.scan_by_type(&self.subject, type_name)? {
            if !present.contains(&ko.koid) && mine(&ko) {
                self.kernel.forget(
                    KnowledgeContext::from(self.subject.clone()),
                    &ko.koid,
                    ForgetMode::Tombstone,
                    None,
                    Some("row deleted at source".into()),
                )?;
                pruned += 1;
            }
        }
        Ok(pruned)
    }

    /// CON-005: a failed run is "explicitly marked", not silently rolled
    /// back — an `aikoql:connector_run` marker KO with status "incomplete".
    /// Deterministic KOID per (source, run_id): retried failures land on
    /// the same KO and put()'s skip-if-identical means no version churn.
    /// ponytail: markers are audit records and are NOT removed by a later
    /// successful run of the same run-id.
    fn mark_incomplete(&self, source: &str, error: &str) {
        let mut koid = [0u8; 16];
        koid[..8].copy_from_slice(
            &fnv1a64(format!("connector_run:{source}:{}", self.run_id).as_bytes()).to_be_bytes(),
        );
        let mut props: std::collections::BTreeMap<String, Value> =
            std::collections::BTreeMap::new();
        props.insert("source".to_string(), Value::Text(source.to_string()));
        props.insert("status".to_string(), Value::Text("incomplete".to_string()));
        props.insert("error".to_string(), Value::Text(error.to_string()));
        let ko = KnowledgeObject {
            koid: KOID(koid),
            version: 0,
            commit_ts: 0,
            metadata: Metadata {
                // a system type: the reserved namespace keeps it out of discovery (AIKOQL-005)
                type_name: "aikoql:connector_run".to_string(),
                tenant: None,
                schema_version: 1,
                tags: vec!["connector".to_string(), "incomplete".to_string()],
            },
            properties: props,
            semantic: None,
            relationships: vec![],
            event_refs: vec![],
            security: SecurityDescriptor {
                owner: self.subject.name.clone(),
                acl: vec![],
                classification: None,
            },
            lifecycle: Lifecycle {
                state: LifecycleState::Draft,
                origin: Origin::Human,
            },
            extensions: ExtensionMap::new(),
        };
        // Best-effort audit write on an already-failing path — the original
        // error is the loud one and a marker failure must not mask it.
        let _ = self.put(ko, "connector-run-marker", "incomplete connector run");
    }

    /// CON-005: print the failure, record the incomplete marker, exit
    /// non-zero. Every runner error path after kernel open funnels here.
    /// The message is scrubbed (CON-006) before print or store — provider
    /// error text can echo the connection string.
    fn abort(&self, source: &str, msg: &str) -> ! {
        let msg = redact_secrets(msg, &self.secrets);
        eprintln!("{msg}");
        self.mark_incomplete(source, &msg);
        std::process::exit(1);
    }
}

pub(crate) fn run_pg_import(
    conn_str: &str,
    target_db: &str,
    tenant: Option<&str>,
    table_filter: Option<&str>,
    run_id: &str,
    timeout_ms: Option<u64>,
) {
    use aikoql_postgres::PostgresConnector;

    // Kernel first: every failure path below marks the run incomplete
    // (CON-005), so the sink must exist before any source I/O.
    let (kernel, _admin) = match engine::open_kernel_auto(target_db) {
        Ok((k, admin)) => (k, admin),
        Err(e) => {
            eprintln!("open kernel: {}", e);
            std::process::exit(1);
        }
    };
    let sink = ImportSink::importer(
        &kernel,
        run_id.to_string(),
        Subject::new("pg-importer"),
        vec![conn_str.to_string()],
    );

    println!("Connecting to PostgreSQL...");
    let mut connector = match PostgresConnector::connect_with_timeout(conn_str, timeout_ms) {
        Ok(c) => c,
        Err(e) => sink.abort("postgres", &format!("Connection failed: {e}")),
    };

    println!("Discovering schema...");
    let schemas = match connector.introspect_all() {
        Ok(s) => s,
        Err(e) => sink.abort("postgres", &format!("Schema discovery failed: {e}")),
    };

    if schemas.is_empty() {
        println!("No user tables found in the database.");
        return;
    }

    println!("Found {} table(s):", schemas.len());
    for s in &schemas {
        println!(
            "  {} ({} cols, ~{} rows)",
            s.name,
            s.columns.len(),
            s.row_count_estimate
        );
    }
    println!();

    let filtered: Vec<&aikoql_postgres::TableSchema> = schemas
        .iter()
        .filter(|s| table_filter.is_none_or(|tf| s.name == tf))
        .collect();

    // Phase A: read every filtered table. No commits yet — FK linking
    // (Phase B) resolves parent KOIDs across this run's objects.
    let mut all_objects: Vec<KnowledgeObject> = Vec::new();
    for schema in &filtered {
        println!("Importing {}...", schema.name);
        let objects = match connector.import_table(schema, tenant) {
            Ok(o) => o,
            Err(e) => {
                sink.abort(
                    "postgres",
                    &format!("  Error importing {}: {e}", schema.name),
                );
            }
        };
        println!("  {} rows read", objects.len());
        all_objects.extend(objects);
    }

    // Phase B: foreign keys → RelationshipRef on the child rows (links only
    // tables imported in this run).
    if !all_objects.is_empty() {
        match connector.link_relationships(&filtered, &mut all_objects) {
            Ok(0) => {}
            Ok(n) => println!("  {n} foreign-key relationship(s) linked"),
            Err(e) => sink.abort("postgres", &format!("  FK linking failed: {e}")),
        }
    }

    // Phase C: commit. Any failure exits before the prune pass (CON-007).
    let mut present_by_table: HashMap<String, HashSet<KOID>> = HashMap::new();
    let mut committed_by_table: HashMap<String, usize> = HashMap::new();
    let mut total_imported = 0usize;
    for ko in all_objects {
        let table = ko.metadata.type_name.clone();
        present_by_table
            .entry(table.clone())
            .or_default()
            .insert(ko.koid);
        match sink.put(ko, "pg-import", "imported from PostgreSQL") {
            Ok(true) => {
                *committed_by_table.entry(table).or_default() += 1;
                total_imported += 1;
            }
            Ok(false) => {}
            Err(e) => {
                // A failed put = failed run: partial imports must not
                // look successful (CON-007 prune gate keys off this).
                sink.abort(
                    "postgres",
                    &format!("  Failed to commit row from {table}: {e}"),
                );
            }
        }
    }
    for schema in &filtered {
        println!(
            "  {} rows committed in {}",
            committed_by_table.get(&schema.name).copied().unwrap_or(0),
            schema.name
        );
    }

    // All tables committed without a failure — only now reconcile deletions
    // (any failure above exited instead of reaching this point).
    for (table, present) in &present_by_table {
        match sink.prune_missing(table, present) {
            Ok(0) => {}
            Ok(n) => println!("  {n} stale row(s) tombstoned in {table}"),
            Err(e) => sink.abort("postgres", &format!("  prune {table}: {e}")),
        }
    }

    println!();
    println!(
        "Import complete. {} total objects imported into {}",
        total_imported, target_db
    );
}
pub(crate) fn run_sqlite_import(
    source_file: &str,
    target_db: &str,
    tenant: Option<&str>,
    table_filter: Option<&str>,
) {
    use aikoql_sqlite::SqliteConnector;

    println!("Opening SQLite: {}", source_file);
    let connector = match SqliteConnector::open(source_file) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("Open failed: {}", e);
            std::process::exit(1);
        }
    };

    println!("Discovering schema...");
    let schemas = match connector.introspect_all() {
        Ok(s) => s,
        Err(e) => {
            eprintln!("Schema discovery failed: {}", e);
            std::process::exit(1);
        }
    };

    if schemas.is_empty() {
        println!("No user tables found.");
        return;
    }

    println!("Found {} table(s):", schemas.len());
    for s in &schemas {
        println!(
            "  {} ({} cols, {} rows)",
            s.name,
            s.columns.len(),
            s.row_count
        );
    }
    println!();

    let (kernel, _admin) = match engine::open_kernel_auto(target_db) {
        Ok((k, admin)) => (k, admin),
        Err(e) => {
            eprintln!("open kernel: {}", e);
            std::process::exit(1);
        }
    };
    let mut total_imported = 0usize;
    // the rows carry provenance tags: only the importer's path may write them
    let grant = aikoql_kernel::ImportGrant::for_importer();

    for schema in &schemas {
        if let Some(tf) = table_filter {
            if schema.name != tf {
                continue;
            }
        }
        println!("Importing {}...", schema.name);
        match connector.import_table(schema, tenant) {
            Ok(objects) => {
                let count = objects.len();
                for ko in objects {
                    let idem_key = format!("sqlite-import-{}-{}", schema.name, ko.koid.to_hex());
                    let req = RememberRequest {
                        context: Subject::new("sqlite-importer").into(),
                        koid: Some(ko.koid),
                        expected_version: Some(0),
                        idempotency_key: Some(idem_key),
                        metadata: ko.metadata,
                        properties: ko.properties,
                        semantic: None,
                        relationships: vec![],
                        security: Some(ko.security),
                        extensions: ko.extensions,
                        origin: Origin::Human,
                        note: Some("imported from SQLite".into()),
                        referential_policy: ReferentialPolicy::Permissive,
                    };
                    match kernel.remember_imported(req, &grant) {
                        Ok(_) => {}
                        Err(e) => eprintln!("  Warning: failed to commit row: {}", e),
                    }
                }
                total_imported += count;
                println!("  {} rows imported", count);
            }
            Err(e) => {
                eprintln!("  Error importing {}: {}", schema.name, e);
            }
        }
    }

    println!();
    println!(
        "Import complete. {} total objects imported into {}",
        total_imported, target_db
    );
}
pub(crate) fn run_mongo_import(
    uri: &str,
    database: &str,
    target_db: &str,
    tenant: Option<&str>,
    coll_filter: Option<&str>,
    run_id: &str,
    timeout_ms: Option<u64>,
) {
    use aikoql_mongodb::MongoConnector;

    // Kernel first: every failure path below marks the run incomplete
    // (CON-005), so the sink must exist before any source I/O.
    let (kernel, _admin) = match engine::open_kernel_auto(target_db) {
        Ok((k, admin)) => (k, admin),
        Err(e) => {
            eprintln!("open kernel: {}", e);
            std::process::exit(1);
        }
    };
    let sink = ImportSink::importer(
        &kernel,
        run_id.to_string(),
        Subject::new("mongo-importer"),
        vec![uri.to_string()],
    );

    println!("Connecting to MongoDB: {}", redact_uri(uri));
    let connector = match MongoConnector::connect_with_timeout(uri, database, timeout_ms) {
        Ok(c) => c,
        Err(e) => sink.abort("mongodb", &format!("Connection failed: {e}")),
    };

    println!("Discovering collections in '{}'...", database);
    let schemas = match connector.introspect_all() {
        Ok(s) => s,
        Err(e) => sink.abort("mongodb", &format!("Discovery failed: {e}")),
    };

    if schemas.is_empty() {
        println!("No collections found.");
        return;
    }

    println!("Found {} collection(s):", schemas.len());
    for s in &schemas {
        println!(
            "  {} ({} docs, {} properties)",
            s.name,
            s.document_count,
            s.properties.len()
        );
        if s.properties.len() <= 15 {
            println!("    props: {}", s.properties.join(", "));
        }
    }
    println!();

    let filtered: Vec<&aikoql_mongodb::CollectionSchema> = schemas
        .iter()
        .filter(|s| coll_filter.is_none_or(|cf| s.name == cf))
        .collect();

    // Phase A: read every filtered collection (no commits yet).
    let mut all_objects: Vec<KnowledgeObject> = Vec::new();
    for schema in &filtered {
        println!("Importing {}...", schema.name);
        let objects = match connector.import_collection(schema, tenant) {
            Ok(o) => o,
            Err(e) => {
                sink.abort(
                    "mongodb",
                    &format!("  Error importing {}: {e}", schema.name),
                );
            }
        };
        println!("  {} documents read", objects.len());
        all_objects.extend(objects);
    }

    // Phase B: commit. Any failure exits before the prune pass (CON-007).
    let mut present_by_table: HashMap<String, HashSet<KOID>> = HashMap::new();
    let mut total_imported = 0usize;
    for ko in all_objects {
        let coll = ko.metadata.type_name.clone();
        present_by_table
            .entry(coll.clone())
            .or_default()
            .insert(ko.koid);
        match sink.put(ko, "mongo-import", "imported from MongoDB") {
            Ok(true) => total_imported += 1,
            Ok(false) => {}
            Err(e) => {
                sink.abort(
                    "mongodb",
                    &format!("  Failed to commit doc from {coll}: {e}"),
                );
            }
        }
    }

    // Phase C: reconcile deletions on the all-success path only.
    for (coll, present) in &present_by_table {
        match sink.prune_missing(coll, present) {
            Ok(0) => {}
            Ok(n) => println!("  {n} stale doc(s) tombstoned in {coll}"),
            Err(e) => sink.abort("mongodb", &format!("  prune {coll}: {e}")),
        }
    }

    println!();
    println!(
        "Import complete. {} total documents imported into {}",
        total_imported, target_db
    );
}
pub(crate) fn run_neo4j_import(
    uri: &str,
    user: &str,
    password: &str,
    target_db: &str,
    tenant: Option<&str>,
    label_filter: Option<&str>,
    run_id: &str,
    timeout_ms: Option<u64>,
) {
    use aikoql_neo4j::Neo4jConnector;

    // Kernel first: every failure path below marks the run incomplete
    // (CON-005), so the sink must exist before any source I/O.
    let (kernel, _admin) = match engine::open_kernel_auto(target_db) {
        Ok((k, admin)) => (k, admin),
        Err(e) => {
            eprintln!("open kernel: {}", e);
            std::process::exit(1);
        }
    };
    let sink = ImportSink::importer(
        &kernel,
        run_id.to_string(),
        Subject::new("neo4j-importer"),
        vec![uri.to_string(), user.to_string(), password.to_string()],
    );

    println!("Connecting to Neo4j: {}", redact_uri(uri));
    let connector = match Neo4jConnector::connect_with_timeout(uri, user, password, timeout_ms) {
        Ok(c) => c,
        Err(e) => sink.abort("neo4j", &format!("Connection failed: {e}")),
    };

    println!("Discovering graph schema...");
    let mut labels = match connector.list_labels() {
        Ok(l) => l,
        Err(e) => sink.abort("neo4j", &format!("Failed to list labels: {e}")),
    };
    let mut rel_types = match connector.list_rel_types() {
        Ok(l) => l,
        Err(e) => sink.abort("neo4j", &format!("Failed to list relationship types: {e}")),
    };
    println!(
        "Labels: {} ({}), Relationship types: {} ({})",
        labels.len(),
        labels.join(", "),
        rel_types.len(),
        rel_types.join(", ")
    );
    println!();

    // Deterministic iteration order: the first sorted label becomes the
    // type_name of multi-label nodes; the KOID is label-independent, so the
    // later label passes see the same KO and skip it.
    labels.sort();
    let filtered: Vec<&str> = labels
        .iter()
        .filter(|l| label_filter.is_none_or(|lf| l.as_str() == lf))
        .map(String::as_str)
        .collect();

    // Phase A: nodes — one KO per elementId (multi-label dedupe by KOID).
    let mut global_id_map: HashMap<String, KOID> = HashMap::new();
    let mut all_objects: Vec<KnowledgeObject> = Vec::new();
    let mut seen: HashSet<KOID> = HashSet::new();
    for label in &filtered {
        println!("Importing nodes with label '{}'...", label);
        let (objects, id_map) = match connector.import_nodes(label, tenant) {
            Ok(o) => o,
            Err(e) => {
                sink.abort("neo4j", &format!("  Error importing label {label}: {e}"));
            }
        };
        for (elem_id, koid) in id_map {
            global_id_map.entry(elem_id).or_insert(koid);
        }
        let count = objects.len();
        for ko in objects {
            if seen.insert(ko.koid) {
                all_objects.push(ko);
            }
        }
        println!("  {count} nodes read");
    }

    // Phase B: relationships — append per type. Rel properties fold into the
    // source node's properties["rel:<TYPE>"] list (RelationshipRef has no
    // props field), each map tagged with the target KOID. Rel types sorted so
    // the result is deterministic across re-imports.
    rel_types.sort();
    let mut node_rels: HashMap<KOID, Vec<RelationshipRef>> = HashMap::new();
    let mut node_rel_props: HashMap<KOID, HashMap<String, Vec<Value>>> = HashMap::new();
    for rt in &rel_types {
        println!("Importing relationships [{}]...", rt);
        let rels = match connector.import_relationships(rt, &global_id_map) {
            Ok(r) => r,
            Err(e) => {
                sink.abort(
                    "neo4j",
                    &format!("  Error importing relationships {rt}: {e}"),
                );
            }
        };
        println!("  {} relationships read", rels.len());
        for (rel, src_koid, tgt_koid, rprops) in &rels {
            node_rels.entry(*src_koid).or_default().push(rel.clone());
            let mut m = rprops.clone();
            m.insert("target".to_string(), Value::Text(tgt_koid.to_hex()));
            node_rel_props
                .entry(*src_koid)
                .or_default()
                .entry(format!("rel:{rt}"))
                .or_default()
                .push(Value::Map(m));
        }
    }

    // Phase C: commit. Any failure exits before the prune pass (CON-007).
    let mut present_by_label: HashMap<String, HashSet<KOID>> = HashMap::new();
    let mut total_nodes = 0usize;
    for mut ko in all_objects {
        let label = ko.metadata.type_name.clone();
        let koid = ko.koid;
        ko.relationships = node_rels.remove(&koid).unwrap_or_default();
        if let Some(rel_props) = node_rel_props.remove(&koid) {
            for (key, list) in rel_props {
                ko.properties.insert(key, Value::List(list));
            }
        }
        present_by_label
            .entry(label.clone())
            .or_default()
            .insert(koid);
        match sink.put(ko, "neo4j-import", "imported from Neo4j") {
            Ok(true) => total_nodes += 1,
            Ok(false) => {}
            Err(e) => {
                sink.abort(
                    "neo4j",
                    &format!("  Failed to commit node from {label}: {e}"),
                );
            }
        }
    }

    // Phase D: reconcile deletions on the all-success path only.
    // ponytail: a node that loses its PRIMARY label while keeping another is
    // tombstoned here even though the source still has the node — the KO's
    // identity is its primary label; upgrade to label-set tracking if real
    // graphs hit this.
    for (label, present) in &present_by_label {
        match sink.prune_missing(label, present) {
            Ok(0) => {}
            Ok(n) => println!("  {n} stale node(s) tombstoned in {label}"),
            Err(e) => sink.abort("neo4j", &format!("  prune {label}: {e}")),
        }
    }

    println!();
    println!(
        "Import complete. {} nodes imported into {}",
        total_nodes, target_db
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A refused write at a free id is a failure, never a held row: a held row is only one whose
    /// id another object holds.
    #[test]
    fn a005_a_refused_import_write_at_a_free_id_fails_the_put() {
        let k = crate::sources::testkit::kernel();
        let sink = ImportSink::importer(&k, "run-1".into(), Subject::new("importer"), vec![]);
        let ko = KnowledgeObject::new(
            KOID([0xB6, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]),
            Metadata {
                type_name: "crm:customers".into(),
                tenant: None,
                schema_version: 1,
                tags: vec!["imported".into(), "source:sqlite".into()],
            },
            // owned by someone else: a non-admin importer may not create it
            SecurityDescriptor {
                owner: "alice".into(),
                acl: vec![],
                classification: None,
            },
        );
        assert!(sink.put(ko, "t", "t").is_err());
        assert!(sink.held().is_empty());
    }

    /// Import ids are computed from the source, so a writer may create one first. The importer
    /// never takes such an object over: the row is held (refused alone, listed), the native object
    /// is unchanged and the other rows import. Whether the importer may see the squatter or not.
    #[test]
    fn a005_a_squatted_import_id_is_held_not_taken_over() {
        use aikoql_kernel::{AclEntry, Action, Effect};
        let k = crate::sources::testkit::kernel();
        let at = |n: u8| KOID([0xB5, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, n]);
        let meta = |tags: &[&str]| Metadata {
            type_name: "crm:customers".into(),
            tenant: None,
            schema_version: 1,
            tags: tags.iter().map(|t| t.to_string()).collect(),
        };
        let squat = |n: u8, acl: Vec<AclEntry>| {
            let mut r = RememberRequest::create(Subject::new("alice"), meta(&["mine"]));
            r.koid = Some(at(n));
            r.expected_version = Some(0);
            r.security = Some(SecurityDescriptor {
                owner: "alice".into(),
                acl,
                classification: None,
            });
            // the row's own values: a squatter that looks unchanged is still not the import's
            r.properties
                .insert("name".into(), Value::Text("Ada".into()));
            k.remember(r).unwrap();
        };
        let grant = |action| AclEntry {
            principal: "importer".into(),
            action,
            effect: Effect::Allow,
        };
        squat(1, vec![]); // the importer can neither see nor write it
        squat(2, vec![grant(Action::Read), grant(Action::Write)]);
        squat(3, vec![grant(Action::Write)]);
        let sink = ImportSink::importer(&k, "run-1".into(), Subject::new("importer"), vec![]);
        let row = |n: u8| {
            let mut ko = KnowledgeObject::new(
                at(n),
                meta(&["imported", "source:sqlite", "src:crm"]),
                SecurityDescriptor {
                    owner: "importer".into(),
                    acl: vec![],
                    classification: None,
                },
            );
            ko.properties
                .insert("name".into(), Value::Text("Ada".into()));
            ko
        };
        for n in 1..=3 {
            assert!(!sink.put(row(n), "t", "t").unwrap(), "row {n} is held");
        }
        assert!(sink.put(row(4), "t", "t").unwrap(), "a free id imports");
        assert_eq!(sink.held(), vec![at(1), at(2), at(3)]);
        let alice = Subject::new("alice");
        for n in 1..=3 {
            let ko = k.get(alice.clone(), &at(n)).unwrap();
            assert_eq!(
                (ko.version, ko.metadata.tags),
                (1, vec!["mine".to_string()])
            );
        }
    }

    /// AIKOQL-005: a failed run's marker is the importer's own record, a system type in the
    /// reserved `aikoql:` namespace the compiler, kernel and discovery already treat as built-in;
    /// discovery never proposes it as a class.
    #[test]
    fn connector_run_marker_is_a_system_type_never_discovered_as_a_class() {
        let k = crate::sources::testkit::kernel();
        let admin = Subject::with_roles("importer", &["admin"]);
        ImportSink::new(&k, "run-1".into(), admin.clone(), vec![])
            .mark_incomplete("pg", "timed out");
        let r = crate::tools::tool_discover_ontology(
            &k,
            &crate::json!({"subject": "admin", "roles": ["admin"], "preview": true}),
        )
        .unwrap();
        assert_eq!(r["types_discovered"], crate::json!([]), "{r}");
        let markers = k.scan_by_type(&admin, "aikoql:connector_run").unwrap();
        assert_eq!(
            markers.len(),
            1,
            "the marker is written under the reserved namespace"
        );
    }

    #[test]
    fn redact_uri_masks_credentials() {
        assert_eq!(
            redact_uri("mongodb://ancku:SECRET@127.0.0.1:1"),
            "mongodb://***@127.0.0.1:1"
        );
        // No credentials → unchanged.
        assert_eq!(redact_uri("http://localhost:7474"), "http://localhost:7474");
    }

    #[test]
    fn redact_secrets_scrubs_error_text() {
        let secrets = vec![
            "mongodb://ancku:SECRET@127.0.0.1:1".to_string(),
            "SECRET".to_string(),
        ];
        let out = redact_secrets(
            "failed: SECRET in mongodb://ancku:SECRET@127.0.0.1:1",
            &secrets,
        );
        assert!(!out.contains("SECRET"), "secret survived: {out}");
        assert!(out.contains("[REDACTED]"), "no redaction marker: {out}");
    }
}
